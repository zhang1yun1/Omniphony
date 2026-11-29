use waudio_proto::audio::{
    AUDIO_PACKET_HEADER_LEN, AudioFecHeader, AudioHeader, XorFecDecoder, XorFecEncoder,
    decode_audio_fec_packet, decode_audio_packet, encode_audio_fec_packet, encode_audio_packet,
};
use waudio_proto::control::{ControlCommand, ControlPacket};
use waudio_proto::sync::{
    CLOCK_BEACON_PACKET_LEN, CLOCK_PING_PACKET_LEN, CLOCK_PONG_PACKET_LEN, ClockBeacon, ClockPing,
    ClockPong,
};
use waudio_proto::{
    COMMON_HEADER_LEN, CommonHeader, LogicalChannel, MAGIC, PROTOCOL_VERSION, PacketType,
    ProtoError, RxOutputMode, SampleFormat, decode_samples, encode_samples, flags,
};

#[test]
fn audio_packet_4ms_pcm24_exact_wire_size_and_roundtrip() {
    let sample_count = 192u16; // 4 ms @ 48 kHz
    let pcm: Vec<f32> = (0..sample_count)
        .map(|i| ((i as f32 / 192.0) * std::f32::consts::TAU).sin() * 0.9)
        .collect();
    let mut payload = vec![0u8; usize::from(sample_count) * 3];
    let payload_len = encode_samples(&pcm, SampleFormat::Pcm24LePacked, &mut payload).unwrap();
    assert_eq!(payload_len, 576);

    let header = AudioHeader {
        pts_samples: 0x0001_0002_0003_0004,
        seq: 42,
        sample_rate: 48_000,
        logical_ch: LogicalChannel::TFL,
        sample_fmt: SampleFormat::Pcm24LePacked,
        sample_count,
        fec_group_id: 7,
        fec_index: 2,
        fec_k: 4,
    };

    let mut wire = vec![0u8; 1024];
    let n = encode_audio_packet(
        0xDEAD_BEEF_CAFE_BABE,
        flags::KEY_PTS_ENABLE,
        &header,
        &payload,
        &mut wire,
    )
    .unwrap();
    assert_eq!(n, 616); // 16 + 24 + 576
    assert_eq!(n, AUDIO_PACKET_HEADER_LEN + 576);

    let decoded = decode_audio_packet(&wire[..n]).unwrap();
    assert_eq!(decoded.common.session_id, 0xDEAD_BEEF_CAFE_BABE);
    assert_eq!(decoded.common.flags, flags::KEY_PTS_ENABLE);
    assert_eq!(decoded.header, header);
    assert_eq!(decoded.payload, payload.as_slice());

    let mut out = vec![0.0f32; usize::from(sample_count)];
    let cnt = decode_samples(decoded.payload, SampleFormat::Pcm24LePacked, &mut out).unwrap();
    assert_eq!(cnt, usize::from(sample_count));
    for (orig, rec) in pcm.iter().zip(out.iter()) {
        assert!((orig - rec).abs() < 1e-6, "orig={orig}, rec={rec}");
    }
}

#[test]
fn sample_formats_clamp_and_handle_non_finite() {
    let input = [-1.5f32, -1.0, -0.25, 0.0, 0.5, 1.0, 2.0, f32::NAN, f32::INFINITY];
    for fmt in [
        SampleFormat::Pcm24LePacked,
        SampleFormat::Pcm32Le,
        SampleFormat::F32Le,
    ] {
        let mut bytes = vec![0u8; input.len() * fmt.bytes_per_sample()];
        encode_samples(&input, fmt, &mut bytes).unwrap();
        let mut out = vec![0.0f32; input.len()];
        decode_samples(&bytes, fmt, &mut out).unwrap();

        assert_eq!(out[7], 0.0, "NaN must encode to 0 for {fmt:?}");
        assert_eq!(out[8], 0.0, "Inf must encode to 0 for {fmt:?}");
        if fmt != SampleFormat::F32Le {
            assert!((out[0] - (-1.0)).abs() < 1e-6);
            assert!((out[1] - (-1.0)).abs() < 1e-6);
            assert!((out[5] - 1.0).abs() < 1e-6);
            assert!((out[6] - 1.0).abs() < 1e-6);
        }
        assert!((out[2] - (-0.25)).abs() < 1e-5);
        assert_eq!(out[3], 0.0);
        assert!((out[4] - 0.5).abs() < 1e-5);
    }
}

#[test]
fn clock_packets_roundtrip() {
    let mut buf = [0u8; 128];

    let beacon = ClockBeacon {
        beacon_seq: 99,
        sample_rate: 48_000,
        master_sample_pos: 1_234_567_890,
        tx_mono_ns: 987_654_321_000,
        wifi_tsf_us: 555_666_777,
    };
    let n = beacon.encode(111, 0, &mut buf).unwrap();
    assert_eq!(n, CLOCK_BEACON_PACKET_LEN);
    let (hdr, dec) = ClockBeacon::decode(&buf[..n]).unwrap();
    assert_eq!(hdr.session_id, 111);
    assert_eq!(dec, beacon);

    let ping = ClockPing {
        ping_seq: 7,
        rx_tx_time_ns: 42_000_000,
    };
    let n = ping.encode(222, 0, &mut buf).unwrap();
    assert_eq!(n, CLOCK_PING_PACKET_LEN);
    let (hdr, dec) = ClockPing::decode(&buf[..n]).unwrap();
    assert_eq!(hdr.session_id, 222);
    assert_eq!(dec, ping);

    let pong = ClockPong {
        ping_seq: 7,
        sample_rate: 48_000,
        rx_tx_time_ns: 42_000_000,
        tx_rx_time_ns: 142_000_100,
        tx_tx_time_ns: 142_000_120,
        tx_master_sample_pos_at_t2: 9_600_000,
    };
    let n = pong.encode(222, 0, &mut buf).unwrap();
    assert_eq!(n, CLOCK_PONG_PACKET_LEN);
    let (_, dec) = ClockPong::decode(&buf[..n]).unwrap();
    assert_eq!(dec, pong);
}

#[test]
fn control_packets_all_commands_roundtrip() {
    let commands = [
        ControlCommand::Register {
            fw_ver: 0x0001_0002,
            caps_flags: 0x03,
            max_rate: 48_000,
            supported_modes: 0b11,
            audio_udp_port: 51_000,
        },
        ControlCommand::AssignChannel {
            logical_ch: LogicalChannel::TBR,
            output_mode: RxOutputMode::Power,
            target_jitter_ms: 40,
            enable_at_pts: 480_000,
        },
        ControlCommand::Ready {
            assigned_ch: LogicalChannel::TBR,
            buffered_samples: 1920,
        },
        ControlCommand::MuteControl {
            mute: true,
            at_pts: 500_000,
        },
        ControlCommand::Telemetry {
            seq_lost: 3,
            fec_recovered: 12,
            jitter_us: 840,
            buf_level_samples: 1850,
            phase_err_us: -42,
            drift_ppm_x10: 15,
            temp_c: 47,
            amp_fault: 0,
        },
    ];

    let mut buf = [0u8; 128];
    for command in commands {
        let pkt = ControlPacket {
            device_id: 0x1122_3344_5566_7788,
            command,
        };
        let n = pkt.encode(999, flags::ROUTE_CHANGE, &mut buf).unwrap();
        assert_eq!(n, pkt.encoded_len());
        let (common, dec) = ControlPacket::decode(&buf[..n]).unwrap();
        assert_eq!(common.session_id, 999);
        assert_eq!(common.flags, flags::ROUTE_CHANGE);
        assert_eq!(dec, pkt);
    }
}

#[test]
fn xor_fec_recovers_any_single_lost_packet_in_order_and_out_of_order() {
    let sample_count = 192u16;
    let payload_len = usize::from(sample_count) * 3;
    let fec_k = 4u8;

    for dropped_idx in 0..fec_k {
        let mut enc = XorFecEncoder::new(fec_k, payload_len).unwrap();
        let mut dec = XorFecDecoder::new(4, payload_len);

        let mut packets = Vec::new();
        let mut parity: Option<(AudioFecHeader, Vec<u8>)> = None;

        for i in 0..fec_k {
            let (gid, fidx, fk) = enc.next_tags();
            let hdr = AudioHeader {
                pts_samples: 100_000 + u64::from(i) * u64::from(sample_count),
                seq: 1000 + u32::from(i),
                sample_rate: 48_000,
                logical_ch: LogicalChannel::SL,
                sample_fmt: SampleFormat::Pcm24LePacked,
                sample_count,
                fec_group_id: gid,
                fec_index: fidx,
                fec_k: fk,
            };
            let payload: Vec<u8> = (0..payload_len)
                .map(|b| ((b as u32 * 31 + u32::from(i) * 97 + u32::from(dropped_idx)) & 0xFF) as u8)
                .collect();
            if let Some((fh, fp)) = enc.push(&hdr, &payload).unwrap() {
                // Verify FEC packet also round-trips on the wire.
                let mut wire = vec![0u8; AUDIO_PACKET_HEADER_LEN + payload_len];
                let n = encode_audio_fec_packet(77, 0, &fh, fp, &mut wire).unwrap();
                let parsed = decode_audio_fec_packet(&wire[..n]).unwrap();
                assert_eq!(parsed.header, fh);
                assert_eq!(parsed.xor_payload, fp);
                parity = Some((parsed.header, parsed.xor_payload.to_vec()));
            }
            packets.push((hdr, payload));
        }

        let (fec_hdr, fec_payload) = parity.expect("parity emitted on K-th packet");

        // Case A: in-order arrival with `dropped_idx` missing, parity arrives last.
        for (idx, (hdr, payload)) in packets.iter().enumerate() {
            if idx as u8 == dropped_idx {
                continue;
            }
            assert!(dec.on_audio(hdr, payload).unwrap().is_none());
            // Feeding a duplicate must not corrupt XOR state.
            assert!(dec.on_audio(hdr, payload).unwrap().is_none());
        }
        let recovered = dec
            .on_fec(&fec_hdr, &fec_payload)
            .unwrap()
            .expect("single lost packet must be recovered");
        assert_eq!(recovered.header, packets[usize::from(dropped_idx)].0);
        assert_eq!(recovered.payload, packets[usize::from(dropped_idx)].1);

        // Case B: parity arrives FIRST, then K-1 audio packets in reverse order.
        let mut dec2 = XorFecDecoder::new(4, payload_len);
        assert!(dec2.on_fec(&fec_hdr, &fec_payload).unwrap().is_none());
        let mut recovered2 = None;
        for (idx, (hdr, payload)) in packets.iter().enumerate().rev() {
            if idx as u8 == dropped_idx {
                continue;
            }
            if let Some(r) = dec2.on_audio(hdr, payload).unwrap() {
                recovered2 = Some(r);
            }
        }
        let recovered2 = recovered2.expect("out-of-order single loss must recover");
        assert_eq!(recovered2.header, packets[usize::from(dropped_idx)].0);
        assert_eq!(recovered2.payload, packets[usize::from(dropped_idx)].1);
    }
}

#[test]
fn xor_fec_does_not_falsely_recover_two_losses() {
    let payload_len = 24;
    let mut enc = XorFecEncoder::new(4, payload_len).unwrap();
    let mut dec = XorFecDecoder::new(4, payload_len);
    let mut packets = Vec::new();
    let mut parity = None;

    for i in 0..4u8 {
        let (gid, fidx, fk) = enc.next_tags();
        let hdr = AudioHeader {
            pts_samples: u64::from(i) * 8,
            seq: u32::from(i),
            sample_rate: 48_000,
            logical_ch: LogicalChannel::FL,
            sample_fmt: SampleFormat::Pcm24LePacked,
            sample_count: 8,
            fec_group_id: gid,
            fec_index: fidx,
            fec_k: fk,
        };
        let payload = vec![i + 1; payload_len];
        if let Some((fh, fp)) = enc.push(&hdr, &payload).unwrap() {
            parity = Some((fh, fp.to_vec()));
        }
        packets.push((hdr, payload));
    }

    // Only packets 0 and 3 arrive (1 and 2 lost) + parity.
    assert!(dec.on_audio(&packets[0].0, &packets[0].1).unwrap().is_none());
    assert!(dec.on_audio(&packets[3].0, &packets[3].1).unwrap().is_none());
    let (fh, fp) = parity.unwrap();
    assert!(dec.on_fec(&fh, &fp).unwrap().is_none());
}

#[test]
fn rejects_malformed_and_truncated_buffers() {
    assert!(matches!(
        CommonHeader::decode(&[0u8; 4]),
        Err(ProtoError::BufferTooShort {
            expected: COMMON_HEADER_LEN,
            actual: 4
        })
    ));

    let mut bad_magic = [0u8; COMMON_HEADER_LEN];
    bad_magic[0..2].copy_from_slice(&0x1234u16.to_le_bytes());
    assert_eq!(
        CommonHeader::decode(&bad_magic),
        Err(ProtoError::InvalidMagic(0x1234))
    );

    let mut bad_ver = [0u8; COMMON_HEADER_LEN];
    bad_ver[0..2].copy_from_slice(&MAGIC.to_le_bytes());
    bad_ver[2] = PROTOCOL_VERSION + 1;
    assert_eq!(
        CommonHeader::decode(&bad_ver),
        Err(ProtoError::UnsupportedVersion(PROTOCOL_VERSION + 1))
    );

    // PacketType mismatch rejection
    let mut ping_buf = [0u8; CLOCK_PING_PACKET_LEN];
    ClockPing {
        ping_seq: 1,
        rx_tx_time_ns: 100,
    }
    .encode(1, 0, &mut ping_buf)
    .unwrap();
    assert_eq!(
        decode_audio_packet(&ping_buf),
        Err(ProtoError::UnexpectedPacketType {
            expected: PacketType::Audio,
            actual: PacketType::ClockPing,
        })
    );

    // Channel name aliases
    assert_eq!(LogicalChannel::from_name("sbl"), Some(LogicalChannel::BL));
    assert_eq!(LogicalChannel::from_name("SBR"), Some(LogicalChannel::BR));
    assert_eq!(LogicalChannel::from_name("FC"), Some(LogicalChannel::C));
    assert_eq!(LogicalChannel::from_name("unknown"), None);
}
