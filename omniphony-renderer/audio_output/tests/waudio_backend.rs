use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use audio_output::sync_output::waudio::clock::{MasterClockAnchor, mono_now_ns};
use audio_output::sync_output::waudio::config::{
    RouteConfig, RouteTargetConfig, RxModeConfig, SampleFormatConfig, WaudioConfig,
};
use audio_output::sync_output::waudio::router::{
    MAX_RX_NODES, MAX_WIRED_CHANNELS, RoutingSnapshot, WiredAlignDelayBank, WiredSlot,
    triple_buffer,
};
use audio_output::sync_output::{
    OutputCore, OutputCoreConfig, SourceTap, SyncTelemetry, WaudioSyncOutput,
};
use audio_rt::frame_ring;
use waudio_proto::audio::{decode_audio_fec_packet, decode_audio_packet};
use waudio_proto::control::{ControlCommand, ControlPacket};
use waudio_proto::sync::{CLOCK_PING_PACKET_LEN, ClockPing, ClockPong};
use waudio_proto::{
    CommonHeader, LOGICAL_CHANNELS, LogicalChannel, PacketType, RxOutputMode, SampleFormat,
    decode_samples,
};

#[test]
fn wired_align_delay_places_impulse_at_exact_sample_offset() {
    let sr = 48_000u32;
    let mut bank = WiredAlignDelayBank::new(sr);

    let mut wired_sources = [None; MAX_WIRED_CHANNELS];
    wired_sources[0] = Some(WiredSlot {
        logical_ch: LogicalChannel::FL as u8,
        gain: 1.0,
        extra_delay_samples: 0,
        muted: false,
    });
    wired_sources[1] = Some(WiredSlot {
        logical_ch: LogicalChannel::FR as u8,
        gain: 0.5,
        extra_delay_samples: 10,
        muted: false,
    });

    let routing = RoutingSnapshot {
        generation: 1,
        wired_sources,
        wireless_sources: [None; MAX_RX_NODES],
        wired_align_delay_samples: 100,
        wireless_lead_samples: 100,
        master_mute: false,
    };

    let zero_logical = [0.0f32; LOGICAL_CHANNELS];
    let mut out = [0.0f32; 2];

    // Warm up past the 5 ms (240-sample) unmute ramp so ramp_gain == 1.0.
    for _ in 0..300 {
        bank.process_frame(&routing, &zero_logical, &mut out);
    }

    // Inject unit impulse on FL and FR at sample index 0.
    let mut impulse_logical = [0.0f32; LOGICAL_CHANNELS];
    impulse_logical[LogicalChannel::FL as usize] = 1.0;
    impulse_logical[LogicalChannel::FR as usize] = 1.0;

    let mut fl_peak_idx = None;
    let mut fr_peak_idx = None;
    for i in 0..200 {
        let input = if i == 0 {
            &impulse_logical
        } else {
            &zero_logical
        };
        bank.process_frame(&routing, input, &mut out);
        if (out[0] - 1.0).abs() < 1e-5 {
            fl_peak_idx = Some(i);
        }
        if (out[1] - 0.5).abs() < 1e-5 {
            fr_peak_idx = Some(i);
        }
    }

    assert_eq!(fl_peak_idx, Some(100));
    assert_eq!(fr_peak_idx, Some(110));
}

#[test]
fn master_clock_anchor_extrapolates_accurately() {
    let anchor = MasterClockAnchor::new();
    assert!(anchor.snapshot().is_none());

    let t0 = 1_000_000_000u64;
    anchor.publish(48_000, t0, 48_000);

    // 10 ms later at 48 kHz = +480 samples.
    let (pos_plus, rate) = anchor.extrapolate_sample_pos(t0 + 10_000_000).unwrap();
    assert_eq!(rate, 48_000);
    assert_eq!(pos_plus, 48_480);

    // 5 ms earlier = -240 samples.
    let (pos_minus, _) = anchor.extrapolate_sample_pos(t0 - 5_000_000).unwrap();
    assert_eq!(pos_minus, 47_760);
}

#[test]
fn triple_buffer_concurrent_handoff_is_monotonic_and_tear_free() {
    let mask = 0xA5A5_5A5A_1234_5678u64;
    let (mut writer, mut reader) = triple_buffer((0u64, mask));
    let handle = thread::spawn(move || {
        for i in 1..=50_000u64 {
            writer.publish((i, i ^ mask));
        }
    });

    let mut last = 0u64;
    loop {
        let &(val, check) = reader.read();
        assert_eq!(check, val ^ mask, "torn read detected!");
        assert!(val >= last, "monotonicity violated: {val} < {last}");
        last = val;
        if val == 50_000 {
            break;
        }
    }
    handle.join().unwrap();
}

#[test]
fn waudio_sync_output_end_to_end_udp_registration_audio_fec_and_clock_pong() {
    let sr = 48_000u32;
    let dev_id = 0x0000_0000_0000_00A1u64;

    // Bind simulated RX audio and control/clock sockets on loopback ephemeral ports.
    let rx_audio_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx_audio_sock
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let rx_audio_port = rx_audio_sock.local_addr().unwrap().port();

    let rx_ctrl_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    rx_ctrl_sock
        .set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();

    let cfg = WaudioConfig {
        bind_addr: "127.0.0.1".to_string(),
        audio_port: 0,
        clock_port: 0,
        control_port: 0,
        packet_ms: 4,
        fec_k: 4,
        sample_format: SampleFormatConfig::Pcm24,
        wireless_jitter_ms: 40,
        network_lead_ms: 6,
        wired_align_offset_ms: 0.0,
        wired_device: None,
        wired_channels: 0, // Pure-wireless TimerDriver mode (no PipeWire device needed)
        beacon_broadcast_addr: None,
        routes: vec![RouteConfig {
            logical: "SL".to_string(),
            target: RouteTargetConfig::Wireless {
                device_id: format!("0x{dev_id:016x}"),
                mode: RxModeConfig::Power,
                static_addr: None,
                gain_db: 0.0,
                muted: false,
            },
        }],
    };

    let (mut producer, consumer) = frame_ring::<f32>(LOGICAL_CHANNELS, sr as usize);
    let tap = Arc::new(SourceTap::new());
    let telemetry = Arc::new(SyncTelemetry::new());
    let mut core_cfg = OutputCoreConfig::new(LOGICAL_CHANNELS, sr, sr, 4096);
    core_cfg.servo.pacing = audio_sync::Pacing::Device;
    let core = OutputCore::new(core_cfg, consumer, Arc::clone(&tap), Arc::clone(&telemetry));

    // Pre-fill 200 ms of 1 kHz sine wave on SL channel (logical index 6).
    let prefill_frames = 9_600usize;
    let mut pcm_block = vec![0.0f32; prefill_frames * LOGICAL_CHANNELS];
    for f in 0..prefill_frames {
        let s = ((f as f32 / sr as f32) * 1000.0 * std::f32::consts::TAU).sin() * 0.5;
        pcm_block[f * LOGICAL_CHANNELS + LogicalChannel::SL as usize] = s;
    }
    assert_eq!(producer.push(&pcm_block), prefill_frames);

    let output = WaudioSyncOutput::start(&cfg, sr, 192, core).unwrap();
    let ports = output.control().bound_ports;

    // Wait briefly for TimerDriver to publish at least one master clock anchor.
    let deadline = Instant::now() + Duration::from_secs(1);
    while output.control().clock_anchor.snapshot().is_none() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(output.is_streaming());

    // 1. RX registers with TX -> expects AssignChannel(SL, Power).
    let reg = ControlPacket {
        device_id: dev_id,
        command: ControlCommand::Register {
            fw_ver: 1,
            caps_flags: 1,
            max_rate: sr,
            supported_modes: 0b11,
            audio_udp_port: rx_audio_port,
        },
    };
    let mut buf = [0u8; 256];
    let n = reg.encode(0, 0, &mut buf).unwrap();
    rx_ctrl_sock.send_to(&buf[..n], ports.control_addr).unwrap();

    let (len, _) = rx_ctrl_sock.recv_from(&mut buf).unwrap();
    let (_, assign_pkt) = ControlPacket::decode(&buf[..len]).unwrap();
    assert_eq!(assign_pkt.device_id, dev_id);
    match assign_pkt.command {
        ControlCommand::AssignChannel {
            logical_ch,
            output_mode,
            target_jitter_ms,
            ..
        } => {
            assert_eq!(logical_ch, LogicalChannel::SL);
            assert_eq!(output_mode, RxOutputMode::Power);
            assert_eq!(target_jitter_ms, 40);
        }
        other => panic!("expected AssignChannel, got {other:?}"),
    }

    // 2. RX replies Ready -> TX starts sending unmuted audio + FEC packets.
    let ready = ControlPacket {
        device_id: dev_id,
        command: ControlCommand::Ready {
            assigned_ch: LogicalChannel::SL,
            buffered_samples: 0,
        },
    };
    let n = ready.encode(output.control().session_id, 0, &mut buf).unwrap();
    rx_ctrl_sock.send_to(&buf[..n], ports.control_addr).unwrap();

    // 3. Collect at least 4 AudioPackets and 1 AudioFecPacket on rx_audio_sock.
    let mut audio_seen = 0usize;
    let mut fec_seen = 0usize;
    let mut non_zero_sample_seen = false;
    let mut last_pts = None;
    let mut pkt_buf = [0u8; 2048];
    let collect_deadline = Instant::now() + Duration::from_secs(2);
    let mut decoded_f32 = [0.0f32; 192];

    while (audio_seen < 4 || fec_seen < 1) && Instant::now() < collect_deadline {
        let Ok((len, _)) = rx_audio_sock.recv_from(&mut pkt_buf) else {
            continue;
        };
        let common = CommonHeader::decode(&pkt_buf[..len]).unwrap();
        match common.packet_type {
            PacketType::Audio => {
                let pkt = decode_audio_packet(&pkt_buf[..len]).unwrap();
                assert_eq!(pkt.header.logical_ch, LogicalChannel::SL);
                assert_eq!(pkt.header.sample_count, 192);
                assert_eq!(pkt.header.sample_fmt, SampleFormat::Pcm24LePacked);
                assert_eq!(pkt.header.fec_k, 4);
                if let Some(prev) = last_pts {
                    assert_eq!(pkt.header.pts_samples, prev + 192);
                }
                last_pts = Some(pkt.header.pts_samples);

                decode_samples(pkt.payload, SampleFormat::Pcm24LePacked, &mut decoded_f32).unwrap();
                if decoded_f32.iter().any(|&s| s.abs() > 0.05) {
                    non_zero_sample_seen = true;
                }
                audio_seen += 1;
            }
            PacketType::AudioFec => {
                let fec = decode_audio_fec_packet(&pkt_buf[..len]).unwrap();
                assert_eq!(fec.header.logical_ch, LogicalChannel::SL);
                assert_eq!(fec.header.fec_k, 4);
                fec_seen += 1;
            }
            _ => {}
        }
    }

    assert!(audio_seen >= 4, "expected >=4 audio packets, got {audio_seen}");
    assert!(fec_seen >= 1, "expected >=1 FEC packet, got {fec_seen}");
    assert!(
        non_zero_sample_seen,
        "expected non-zero sine samples on SL channel"
    );

    // 4. Verify ClockPing -> ClockPong round-trip against TX MasterClockAnchor.
    let t1 = mono_now_ns();
    let ping = ClockPing {
        ping_seq: 17,
        rx_tx_time_ns: t1,
    };
    let n = ping
        .encode(output.control().session_id, 0, &mut buf[..CLOCK_PING_PACKET_LEN])
        .unwrap();
    rx_ctrl_sock.send_to(&buf[..n], ports.clock_addr).unwrap();

    let mut pong_received = false;
    let pong_deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < pong_deadline {
        let Ok((len, _)) = rx_ctrl_sock.recv_from(&mut buf) else {
            break;
        };
        if let Ok((_, pong)) = ClockPong::decode(&buf[..len]) {
            assert_eq!(pong.ping_seq, 17);
            assert_eq!(pong.rx_tx_time_ns, t1);
            assert_eq!(pong.sample_rate, sr);
            assert!(pong.tx_tx_time_ns >= pong.tx_rx_time_ns);
            assert!(pong.tx_master_sample_pos_at_t2 > 0);
            pong_received = true;
            break;
        }
    }
    assert!(pong_received, "expected ClockPong reply from TX");
    assert_eq!(output.control().wireless_overruns.load(Ordering::Relaxed), 0);

    drop(output);
}
