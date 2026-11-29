use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use audio_output::sync_output::waudio::config::{
    RouteConfig, RouteTargetConfig, RxModeConfig, SampleFormatConfig, WaudioConfig,
};
use audio_output::sync_output::{
    OutputCore, OutputCoreConfig, SourceTap, SyncTelemetry, WaudioSyncOutput,
};
use audio_rt::frame_ring;
use waudio_proto::audio::{AudioHeader, XorFecDecoder, XorFecEncoder};
use waudio_proto::sync::ClockPong;
use waudio_proto::{
    LOGICAL_CHANNELS, LogicalChannel, SampleFormat, decode_samples, encode_samples,
};
use waudio_rx_sim::clock_sync::ClockTracker;
use waudio_rx_sim::jitter_buf::{DEFAULT_JITTER_CAPACITY, PtsJitterBuffer};
use waudio_rx_sim::net::{RxNetConfig, RxNetThread, RxSharedState};
use waudio_rx_sim::playback::NullTimerPlayback;
use waudio_rx_sim::pll::{RxSyncConfig, RxSyncEngine, RxSyncState};

#[test]
fn clock_tracker_min_rtt_rejects_wifi_queue_spikes() {
    let sr = 48_000u32;
    let mut tracker = ClockTracker::new();

    // True mapping: TX clock is ahead of RX clock by +500_000_000 ns;
    // TX master_sample_pos = 0 at t_tx = 1_000_000_000 ns.
    let tx_offset_ns = 500_000_000u64;
    let tx_epoch_ns = 1_000_000_000u64;

    // 30 probes at 100 ms intervals; inject severe asymmetric Wi-Fi queue spikes
    // (5 ms and 12 ms one-way bursts) on half of the probes.
    for i in 0..30u64 {
        let t1_rx = 1_000_000_000 + i * 100_000_000;
        let up_delay_ns = match i % 5 {
            1 => 5_000_000,  // 5 ms upstream Wi-Fi spike
            3 => 12_000_000, // 12 ms upstream Wi-Fi spike
            _ => 200_000,    // 200 us clean baseline
        };
        let down_delay_ns = if i % 4 == 2 { 6_000_000 } else { 200_000 };
        let tx_proc_ns = 20_000u64;

        let t2_tx = t1_rx + tx_offset_ns + up_delay_ns;
        let t3_tx = t2_tx + tx_proc_ns;
        let t4_rx = t1_rx + up_delay_ns + tx_proc_ns + down_delay_ns;

        let s_tx_at_t2 = ((t2_tx - tx_epoch_ns) as u128 * u128::from(sr) / 1_000_000_000) as u64;
        let pong = ClockPong {
            ping_seq: i as u32,
            sample_rate: sr,
            rx_tx_time_ns: t1_rx,
            tx_rx_time_ns: t2_tx,
            tx_tx_time_ns: t3_tx,
            tx_master_sample_pos_at_t2: s_tx_at_t2,
        };
        tracker.on_pong(&pong, t4_rx);
    }

    assert!(tracker.is_locked());
    assert!(tracker.jitter_us() > 1000, "jitter should reflect injected spikes");

    // Check accuracy at an arbitrary query time.
    let probe_rx_ns = 4_200_000_000u64;
    let true_tx_ns = probe_rx_ns + tx_offset_ns;
    let true_sample = (true_tx_ns - tx_epoch_ns) as f64 * f64::from(sr) * 1e-9;
    let est_sample = tracker.expected_master_sample(probe_rx_ns).unwrap();
    let err_us = ((est_sample - true_sample).abs() / f64::from(sr)) * 1e6;

    assert!(
        err_us < 50.0,
        "Min-RTT tracker error must be < 50 us despite 12 ms spikes (got {err_us:.2} us)"
    );
}

#[test]
fn pi_servo_locks_two_drifting_rx_nodes_within_100us_steady_state() {
    let sr = 48_000u32;
    let cycle_frames = 192usize; // 4 ms

    // Two RX nodes with opposite crystal errors: +50 ppm and -50 ppm (100 ppm apart!).
    let drift_a_ppm = 50.0f64;
    let drift_b_ppm = -50.0f64;

    let mut clk_a = ClockTracker::new();
    let mut clk_b = ClockTracker::new();
    let mut jit_a = PtsJitterBuffer::new(DEFAULT_JITTER_CAPACITY);
    let mut jit_b = PtsJitterBuffer::new(DEFAULT_JITTER_CAPACITY);

    let cfg = RxSyncConfig {
        sample_rate_hz: sr,
        max_cycle_frames: cycle_frames,
        loop_bandwidth_hz: 0.4,
        min_start_buffer_ms: 20.0,
    };
    let mut eng_a = RxSyncEngine::new(cfg);
    let mut eng_b = RxSyncEngine::new(cfg);

    // Simulate 30 seconds of physical wall time with two independent RX DAC crystals:
    // - RX-A crystal runs +50 ppm fast (its 192-frame callback fires every 3.9998 ms of wall time)
    // - RX-B crystal runs -50 ppm slow (its 192-frame callback fires every 4.0002 ms of wall time)
    // Both nodes query the same TX master clock (`S_tx(wall_ns) = wall_ns * 48000 / 1e9`).
    let sim_duration_s = 30.0f64;
    let lead_samples = 1920u64; // 40 ms jitter buffer lead
    let mut pkt_pcm = vec![0.0f32; cycle_frames];
    let mut out_a = vec![0.0f32; cycle_frames];
    let mut out_b = vec![0.0f32; cycle_frames];

    // Pre-populate packets covering the full 30.2 s horizon into each RX's jitter buffer
    // incrementally as wall time advances.
    let mut next_tx_pkt = 0u64;
    let feed_tx_up_to = |wall_ns: f64,
                         next_pkt: &mut u64,
                         jit_a: &mut PtsJitterBuffer,
                         jit_b: &mut PtsJitterBuffer,
                         pkt_pcm: &mut [f32]| {
        let tx_now_samples = (wall_ns * f64::from(sr) * 1e-9) as u64;
        let horizon = tx_now_samples + lead_samples;
        while *next_pkt * cycle_frames as u64 <= horizon {
            let pts = *next_pkt * cycle_frames as u64;
            for (i, s) in pkt_pcm.iter_mut().enumerate() {
                let phase = (pts + i as u64) as f32 / sr as f32 * 440.0 * std::f32::consts::TAU;
                *s = phase.sin() * 0.5;
            }
            jit_a.write_packet(pts, pkt_pcm);
            jit_b.write_packet(pts, pkt_pcm);
            *next_pkt += 1;
        }
    };

    let period_a_ns = (cycle_frames as f64 / (f64::from(sr) * (1.0 + drift_a_ppm * 1e-6))) * 1e9;
    let period_b_ns = (cycle_frames as f64 / (f64::from(sr) * (1.0 + drift_b_ppm * 1e-6))) * 1e9;

    // Start at wall_ns = 1_000_000_000 (1 s) to avoid unsigned underflow near 0.
    let wall_start_ns = 1_000_000_000.0f64;
    let mut next_a_ns = wall_start_ns;
    let mut next_b_ns = wall_start_ns;
    let mut next_pong_ns = wall_start_ns;
    let mut pong_seq = 0u32;

    let mut max_steady_err_a_us = 0.0f64;
    let mut max_steady_err_b_us = 0.0f64;
    let mut max_inter_rx_diff_us = 0.0f64;

    let wall_end_ns = wall_start_ns + sim_duration_s * 1e9;
    let steady_start_ns = wall_start_ns + 10.0 * 1e9; // measure steady state over final 20 s

    while next_a_ns < wall_end_ns || next_b_ns < wall_end_ns {
        let wall_ns = next_a_ns.min(next_b_ns);
        let rel_ns = wall_ns - wall_start_ns;

        feed_tx_up_to(rel_ns, &mut next_tx_pkt, &mut jit_a, &mut jit_b, &mut pkt_pcm);

        if wall_ns >= next_pong_ns {
            pong_seq += 1;
            let rel_u64 = rel_ns as u64;
            let s_tx = (rel_u64 as u128 * u128::from(sr) / 1_000_000_000) as u64;
            let rtt_half = 150_000u64;
            let wall_u64 = wall_ns as u64;
            let pong = ClockPong {
                ping_seq: pong_seq,
                sample_rate: sr,
                rx_tx_time_ns: wall_u64 - rtt_half,
                tx_rx_time_ns: wall_u64,
                tx_tx_time_ns: wall_u64 + 10_000,
                tx_master_sample_pos_at_t2: s_tx,
            };
            clk_a.on_pong(&pong, wall_u64 + rtt_half + 10_000);
            clk_b.on_pong(&pong, wall_u64 + rtt_half + 10_000);
            next_pong_ns += 100_000_000.0; // every 100 ms
        }

        if next_a_ns <= next_b_ns {
            eng_a.process_cycle(next_a_ns as u64, &clk_a, &mut jit_a, &mut out_a);
            if next_a_ns >= steady_start_ns {
                assert_eq!(eng_a.state(), RxSyncState::Locked);
                max_steady_err_a_us = max_steady_err_a_us.max(eng_a.metrics.phase_err_us.abs());
                let inter_diff = (eng_a.metrics.phase_err_us - eng_b.metrics.phase_err_us).abs();
                max_inter_rx_diff_us = max_inter_rx_diff_us.max(inter_diff);
            }
            next_a_ns += period_a_ns;
        } else {
            eng_b.process_cycle(next_b_ns as u64, &clk_b, &mut jit_b, &mut out_b);
            if next_b_ns >= steady_start_ns {
                assert_eq!(eng_b.state(), RxSyncState::Locked);
                max_steady_err_b_us = max_steady_err_b_us.max(eng_b.metrics.phase_err_us.abs());
                let inter_diff = (eng_a.metrics.phase_err_us - eng_b.metrics.phase_err_us).abs();
                max_inter_rx_diff_us = max_inter_rx_diff_us.max(inter_diff);
            }
            next_b_ns += period_b_ns;
        }
    }

    assert_eq!(eng_a.metrics.realign_events, 0);
    assert_eq!(eng_b.metrics.realign_events, 0);
    assert_eq!(eng_a.metrics.underrun_events, 0);
    assert_eq!(eng_b.metrics.underrun_events, 0);

    // Steady-state inter-RX sync error must be well under the 0.1 ms (100 us) WAudio target!
    assert!(
        max_steady_err_a_us < 20.0,
        "RX-A steady-state phase error {max_steady_err_a_us:.2} us >= 20 us"
    );
    assert!(
        max_steady_err_b_us < 20.0,
        "RX-B steady-state phase error {max_steady_err_b_us:.2} us >= 20 us"
    );
    assert!(
        max_inter_rx_diff_us < 30.0,
        "Inter-RX sync error {max_inter_rx_diff_us:.2} us >= 30 us (target < 100 us)"
    );
    // Verify PI integrators converged to cancel the opposite ±50 ppm crystal drifts.
    assert!(
        (eng_a.metrics.drift_ppm - (-50.0)).abs() < 3.0,
        "RX-A drift_ppm={:.2}, expected ~-50.0",
        eng_a.metrics.drift_ppm
    );
    assert!(
        (eng_b.metrics.drift_ppm - 50.0).abs() < 3.0,
        "RX-B drift_ppm={:.2}, expected ~+50.0",
        eng_b.metrics.drift_ppm
    );
}

#[test]
fn packet_loss_recovered_via_xor_fec_without_jitter_underrun() {
    let sr = 48_000u32;
    let pkt_samples = 192usize;
    let payload_len = pkt_samples * 3;
    let fec_k = 4u8;

    let mut enc = XorFecEncoder::new(fec_k, payload_len).unwrap();
    let mut dec = XorFecDecoder::new(4, payload_len);
    let mut jitter = PtsJitterBuffer::new(DEFAULT_JITTER_CAPACITY);

    let mut payload = vec![0u8; payload_len];
    let mut pcm_in = vec![0.0f32; pkt_samples];
    let mut pcm_dec = vec![0.0f32; pkt_samples];
    let mut total_recovered = 0usize;

    // 40 packets (10 FEC groups): drop 1 packet in every 2nd group (~12.5% loss!).
    for pkt_idx in 0..40u32 {
        let pts = u64::from(pkt_idx) * pkt_samples as u64;
        for (i, s) in pcm_in.iter_mut().enumerate() {
            let phase = (pts + i as u64) as f32 / sr as f32 * 1000.0 * std::f32::consts::TAU;
            *s = phase.sin() * 0.7;
        }
        encode_samples(&pcm_in, SampleFormat::Pcm24LePacked, &mut payload).unwrap();

        let (gid, fidx, fk) = enc.next_tags();
        let hdr = AudioHeader {
            pts_samples: pts,
            seq: pkt_idx,
            sample_rate: sr,
            logical_ch: LogicalChannel::TFL,
            sample_fmt: SampleFormat::Pcm24LePacked,
            sample_count: pkt_samples as u16,
            fec_group_id: gid,
            fec_index: fidx,
            fec_k: fk,
        };
        let parity = enc
            .push(&hdr, &payload)
            .unwrap()
            .map(|(fh, fp)| (fh, fp.to_vec()));

        let group_num = pkt_idx / u32::from(fec_k);
        let dropped = (group_num % 2 == 1) && (fidx == (group_num % u32::from(fec_k)) as u8);

        if !dropped {
            decode_samples(&payload, SampleFormat::Pcm24LePacked, &mut pcm_dec).unwrap();
            jitter.write_packet(pts, &pcm_dec);
            if let Some(rec) = dec.on_audio(&hdr, &payload).unwrap() {
                decode_samples(&rec.payload, SampleFormat::Pcm24LePacked, &mut pcm_dec).unwrap();
                jitter.write_packet(rec.header.pts_samples, &pcm_dec);
                total_recovered += 1;
            }
        }

        if let Some((fh, fp)) = parity
            && let Some(rec) = dec.on_fec(&fh, &fp).unwrap()
        {
            decode_samples(&rec.payload, SampleFormat::Pcm24LePacked, &mut pcm_dec).unwrap();
            jitter.write_packet(rec.header.pts_samples, &pcm_dec);
            total_recovered += 1;
        }
    }

    assert_eq!(total_recovered, 5, "all 5 dropped packets must be recovered");

    // Read out the entire 40-packet stream contiguously: zero missing samples!
    let total_samples = 40 * pkt_samples;
    let mut rendered = vec![0.0f32; total_samples];
    let stats = jitter.read_contiguous(0, &mut rendered);
    assert_eq!(stats.missing_samples, 0);
    assert_eq!(stats.valid_samples, total_samples);

    for (i, &actual) in rendered.iter().enumerate() {
        let expected = (i as f32 / sr as f32 * 1000.0 * std::f32::consts::TAU).sin() * 0.7;
        assert!(
            (actual - expected).abs() < 1e-5,
            "sample {i} mismatch: actual={actual}, expected={expected}"
        );
    }
}

#[test]
fn live_tx_and_two_rx_sim_nodes_lock_and_report_telemetry_over_real_udp() {
    let sr = 48_000u32;
    let dev_sl = 0x0000_0000_0000_0201u64;
    let dev_sr = 0x0000_0000_0000_0202u64;

    let tx_cfg = WaudioConfig {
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
        wired_channels: 0,
        beacon_broadcast_addr: None,
        routes: vec![
            RouteConfig {
                logical: "SL".to_string(),
                target: RouteTargetConfig::Wireless {
                    device_id: format!("0x{dev_sl:016x}"),
                    mode: RxModeConfig::Power,
                    static_addr: None,
                    gain_db: 0.0,
                    muted: false,
                },
            },
            RouteConfig {
                logical: "SR".to_string(),
                target: RouteTargetConfig::Wireless {
                    device_id: format!("0x{dev_sr:016x}"),
                    mode: RxModeConfig::Power,
                    static_addr: None,
                    gain_db: 0.0,
                    muted: false,
                },
            },
        ],
    };

    // Feed 3 seconds of continuous audio into TX ring.
    let (mut producer, consumer) = frame_ring::<f32>(LOGICAL_CHANNELS, sr as usize * 4);
    let tap = Arc::new(SourceTap::new());
    let telemetry = Arc::new(SyncTelemetry::new());
    let mut core_cfg = OutputCoreConfig::new(LOGICAL_CHANNELS, sr, sr, 4096);
    core_cfg.servo.pacing = audio_sync::Pacing::Device;
    let core = OutputCore::new(core_cfg, consumer, Arc::clone(&tap), Arc::clone(&telemetry));

    let feed_frames = sr as usize * 3;
    let mut pcm = vec![0.0f32; feed_frames * LOGICAL_CHANNELS];
    for f in 0..feed_frames {
        let s = ((f as f32 / sr as f32) * 500.0 * std::f32::consts::TAU).sin() * 0.4;
        pcm[f * LOGICAL_CHANNELS + LogicalChannel::SL as usize] = s;
        pcm[f * LOGICAL_CHANNELS + LogicalChannel::SR as usize] = -s;
    }
    assert_eq!(producer.push(&pcm), feed_frames);

    let tx = WaudioSyncOutput::start(&tx_cfg, sr, 192, core).unwrap();
    let ports = tx.control().bound_ports;

    let shutdown = Arc::new(AtomicBool::new(false));
    let shared_sl = Arc::new(RxSharedState::new(DEFAULT_JITTER_CAPACITY));
    let shared_sr = Arc::new(RxSharedState::new(DEFAULT_JITTER_CAPACITY));

    let mut net_sl = RxNetThread::start(
        RxNetConfig {
            device_id: dev_sl,
            tx_control_addr: ports.control_addr,
            tx_clock_addr: ports.clock_addr,
            bind_addr: "127.0.0.1".into(),
            audio_listen_port: 0,
            max_rate: sr,
        },
        Arc::clone(&shared_sl),
        Arc::clone(&shutdown),
    )
    .unwrap();
    let mut net_sr = RxNetThread::start(
        RxNetConfig {
            device_id: dev_sr,
            tx_control_addr: ports.control_addr,
            tx_clock_addr: ports.clock_addr,
            bind_addr: "127.0.0.1".into(),
            audio_listen_port: 0,
            max_rate: sr,
        },
        Arc::clone(&shared_sr),
        Arc::clone(&shutdown),
    )
    .unwrap();

    let sync_cfg = RxSyncConfig {
        sample_rate_hz: sr,
        ..RxSyncConfig::default()
    };
    let mut play_sl = NullTimerPlayback::start(
        sync_cfg,
        192,
        25.0, // +25 ppm crystal drift
        Arc::clone(&shared_sl),
        Arc::clone(&shutdown),
    )
    .unwrap();
    let mut play_sr = NullTimerPlayback::start(
        sync_cfg,
        192,
        -25.0, // -25 ppm crystal drift
        Arc::clone(&shared_sr),
        Arc::clone(&shutdown),
    )
    .unwrap();

    // Wait up to 2.5 seconds for both nodes to register, lock, and exchange telemetry.
    let deadline = Instant::now() + Duration::from_millis(2500);
    let mut both_locked = false;
    while Instant::now() < deadline {
        let m1 = *shared_sl.sync_metrics.lock();
        let m2 = *shared_sr.sync_metrics.lock();
        if m1.state == 1
            && m2.state == 1
            && shared_sl.audio_packets_rx.load(Ordering::Relaxed) >= 50
            && shared_sr.audio_packets_rx.load(Ordering::Relaxed) >= 50
        {
            both_locked = true;
            break;
        }
        thread::sleep(Duration::from_millis(25));
    }

    // Let locked state settle briefly so telemetry arrives at TX.
    thread::sleep(Duration::from_millis(350));

    let m1 = *shared_sl.sync_metrics.lock();
    let m2 = *shared_sr.sync_metrics.lock();
    let endpoints = tx.control().endpoints();

    shutdown.store(true, Ordering::Relaxed);
    play_sl.join();
    play_sr.join();
    net_sl.join();
    net_sr.join();
    drop(tx);

    assert!(both_locked, "both RX nodes must lock (SL={m1:?}, SR={m2:?})");
    assert_eq!(endpoints.len(), 2);
    for ep in &endpoints {
        assert_eq!(
            ep.state,
            audio_output::sync_output::waudio::rx_manager::RxNodeState::Ready,
            "endpoint 0x{:x} not Ready",
            ep.device_id
        );
        assert!(
            ep.telemetry.buf_level_samples > 0,
            "expected live telemetry buffer level from 0x{:x}",
            ep.device_id
        );
    }
    assert!(
        m1.phase_err_us.abs() < 1500.0 && m2.phase_err_us.abs() < 1500.0,
        "locked phase error too high under WSL timer jitter: SL={:.1}us, SR={:.1}us",
        m1.phase_err_us,
        m2.phase_err_us
    );
}
