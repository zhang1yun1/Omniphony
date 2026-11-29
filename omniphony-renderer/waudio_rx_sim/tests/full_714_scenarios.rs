//! M4 full 7.1.4 scenario integration tests:
//! 1. Bundled TV & Projector YAML profile validation (all 12 logical channels covered).
//! 2. 8 concurrent wireless RX nodes (full surround + height tier) locking simultaneously.
//! 3. Live safe channel reassignment (`SL -> TFL`) and `amp_fault` failsafe mute closed loop.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use audio_output::sync_output::waudio::config::{
    RouteConfig, RouteTargetConfig, RxModeConfig, SampleFormatConfig, WaudioConfig,
};
use audio_output::sync_output::waudio::rx_manager::RxNodeState;
use audio_output::sync_output::{
    OutputCore, OutputCoreConfig, SourceTap, SyncTelemetry, WaudioSyncOutput,
};
use audio_rt::frame_ring;
use waudio_proto::{LOGICAL_CHANNELS, LogicalChannel, RxOutputMode};
use waudio_rx_sim::jitter_buf::DEFAULT_JITTER_CAPACITY;
use waudio_rx_sim::net::{RxNetConfig, RxNetThread, RxSharedState};
use waudio_rx_sim::playback::NullTimerPlayback;
use waudio_rx_sim::pll::RxSyncConfig;

#[test]
fn bundled_tv_and_projector_714_profiles_cover_all_12_channels() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for file in [
        "layouts/waudio-7.1.4-tv.yaml",
        "layouts/waudio-7.1.4-projector.yaml",
    ] {
        let path = repo_root.join(file);
        let cfg = WaudioConfig::load_from_file(&path)
            .unwrap_or_else(|e| panic!("failed to load {}: {e:#}", path.display()));
        assert_eq!(cfg.effective_wired_channels(), 4, "{file} wired count");
        let (snap, _) = cfg.build_initial_routing(48_000).unwrap();

        let mut covered = [false; LOGICAL_CHANNELS];
        for slot in snap.wired_sources.iter().flatten() {
            covered[usize::from(slot.logical_ch)] = true;
        }
        for slot in snap.wireless_sources.iter().flatten() {
            covered[usize::from(slot.logical_ch)] = true;
        }
        assert!(
            covered.iter().all(|&c| c),
            "{file} must cover all 12 logical 7.1.4 channels (got {covered:?})"
        );
    }
}

#[test]
fn eight_concurrent_wireless_rx_nodes_lock_with_zero_tx_overruns() {
    let sr = 48_000u32;
    let channels = [
        ("SL", 0x1001u64, -35.0f64),
        ("SR", 0x1002u64, -25.0f64),
        ("SBL", 0x1003u64, -15.0f64),
        ("SBR", 0x1004u64, -5.0f64),
        ("TFL", 0x1005u64, 5.0f64),
        ("TFR", 0x1006u64, 15.0f64),
        ("TBL", 0x1007u64, 25.0f64),
        ("TBR", 0x1008u64, 35.0f64),
    ];

    let routes: Vec<RouteConfig> = channels
        .iter()
        .map(|&(name, id, _)| RouteConfig {
            logical: name.to_string(),
            target: RouteTargetConfig::Wireless {
                device_id: format!("0x{id:016x}"),
                mode: RxModeConfig::Power,
                static_addr: None,
                gain_db: 0.0,
                muted: false,
            },
        })
        .collect();

    let tx_cfg = WaudioConfig {
        bind_addr: "127.0.0.1".into(),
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
        routes,
    };

    let (mut producer, consumer) = frame_ring::<f32>(LOGICAL_CHANNELS, sr as usize * 4);
    let tap = Arc::new(SourceTap::new());
    let telemetry = Arc::new(SyncTelemetry::new());
    let mut core_cfg = OutputCoreConfig::new(LOGICAL_CHANNELS, sr, sr, 4096);
    core_cfg.servo.pacing = audio_sync::Pacing::Device;
    let core = OutputCore::new(core_cfg, consumer, Arc::clone(&tap), Arc::clone(&telemetry));

    // Pre-fill 3 seconds of distinct tones per logical channel.
    let total_frames = sr as usize * 3;
    let mut pcm = vec![0.0f32; total_frames * LOGICAL_CHANNELS];
    for f in 0..total_frames {
        let t = f as f32 / sr as f32;
        for ch in 0..LOGICAL_CHANNELS {
            let freq = 220.0 + (ch as f32) * 55.0;
            pcm[f * LOGICAL_CHANNELS + ch] = (t * freq * std::f32::consts::TAU).sin() * 0.25;
        }
    }
    assert_eq!(producer.push(&pcm), total_frames);

    let tx = WaudioSyncOutput::start(&tx_cfg, sr, 192, core).unwrap();
    let ports = tx.control().bound_ports;
    let shutdown = Arc::new(AtomicBool::new(false));
    let sync_cfg = RxSyncConfig {
        sample_rate_hz: sr,
        ..RxSyncConfig::default()
    };

    let mut nodes = Vec::new();
    for &(_, dev_id, drift_ppm) in &channels {
        let shared = Arc::new(RxSharedState::new(DEFAULT_JITTER_CAPACITY));
        let net = RxNetThread::start(
            RxNetConfig {
                device_id: dev_id,
                tx_control_addr: ports.control_addr,
                tx_clock_addr: ports.clock_addr,
                bind_addr: "127.0.0.1".into(),
                audio_listen_port: 0,
                max_rate: sr,
            },
            Arc::clone(&shared),
            Arc::clone(&shutdown),
        )
        .unwrap();
        let play = NullTimerPlayback::start(
            sync_cfg,
            192,
            drift_ppm,
            Arc::clone(&shared),
            Arc::clone(&shutdown),
        )
        .unwrap();
        nodes.push((dev_id, shared, net, play));
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut all_locked = false;
    while Instant::now() < deadline {
        if nodes.iter().all(|(_, s, _, _)| {
            s.sync_metrics.lock().state == 1 && s.audio_packets_rx.load(Ordering::Relaxed) >= 40
        }) {
            all_locked = true;
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    thread::sleep(Duration::from_millis(300));

    let endpoints = tx.control().endpoints();
    let overruns = tx.control().wireless_overruns.load(Ordering::Relaxed);
    let audio_sent = tx.control().tx_stats.audio_packets_sent.load(Ordering::Relaxed);
    let fec_sent = tx.control().tx_stats.fec_packets_sent.load(Ordering::Relaxed);

    shutdown.store(true, Ordering::Relaxed);
    for (_, _, mut net, mut play) in nodes {
        play.join();
        net.join();
    }
    drop(tx);

    assert!(all_locked, "all 8 wireless 7.1.4 RX nodes must reach LOCKED");
    assert_eq!(overruns, 0, "RT->wireless ring must have zero overruns");
    assert_eq!(endpoints.len(), 8);
    for ep in &endpoints {
        assert_eq!(ep.state, RxNodeState::Ready, "device 0x{:x} not Ready", ep.device_id);
        assert!(ep.telemetry.buf_level_samples > 0);
    }
    assert!(audio_sent >= 320, "expected >=320 audio pkts across 8 nodes, got {audio_sent}");
    assert!(fec_sent >= 80, "expected >=80 FEC pkts across 8 nodes, got {fec_sent}");
}

#[test]
fn live_channel_reassignment_and_amp_fault_failsafe_mute() {
    let sr = 48_000u32;
    let dev_id = 0x0000_0000_0000_3001u64;

    let tx_cfg = WaudioConfig {
        bind_addr: "127.0.0.1".into(),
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
        routes: vec![RouteConfig {
            logical: "SL".into(),
            target: RouteTargetConfig::Wireless {
                device_id: format!("0x{dev_id:016x}"),
                mode: RxModeConfig::Power,
                static_addr: None,
                gain_db: 0.0,
                muted: false,
            },
        }],
    };

    let (mut producer, consumer) = frame_ring::<f32>(LOGICAL_CHANNELS, sr as usize * 4);
    let tap = Arc::new(SourceTap::new());
    let telemetry = Arc::new(SyncTelemetry::new());
    let mut core_cfg = OutputCoreConfig::new(LOGICAL_CHANNELS, sr, sr, 4096);
    core_cfg.servo.pacing = audio_sync::Pacing::Device;
    let core = OutputCore::new(core_cfg, consumer, Arc::clone(&tap), Arc::clone(&telemetry));

    let feed_frames = sr as usize * 3;
    let pcm = vec![0.1f32; feed_frames * LOGICAL_CHANNELS];
    assert_eq!(producer.push(&pcm), feed_frames);

    let tx = WaudioSyncOutput::start(&tx_cfg, sr, 192, core).unwrap();
    let ports = tx.control().bound_ports;
    let shutdown = Arc::new(AtomicBool::new(false));
    let shared = Arc::new(RxSharedState::new(DEFAULT_JITTER_CAPACITY));

    let mut net = RxNetThread::start(
        RxNetConfig {
            device_id: dev_id,
            tx_control_addr: ports.control_addr,
            tx_clock_addr: ports.clock_addr,
            bind_addr: "127.0.0.1".into(),
            audio_listen_port: 0,
            max_rate: sr,
        },
        Arc::clone(&shared),
        Arc::clone(&shutdown),
    )
    .unwrap();
    let mut play = NullTimerPlayback::start(
        RxSyncConfig {
            sample_rate_hz: sr,
            ..RxSyncConfig::default()
        },
        192,
        0.0,
        Arc::clone(&shared),
        Arc::clone(&shutdown),
    )
    .unwrap();

    // 1. Wait for initial registration on SL.
    let deadline = Instant::now() + Duration::from_secs(2);
    while shared.assigned_channel.load(Ordering::Relaxed) != LogicalChannel::SL as u32
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        shared.assigned_channel.load(Ordering::Relaxed),
        LogicalChannel::SL as u32
    );

    // 2. Live reassign SL -> TFL (Line mode) and verify RX confirms Ready on TFL.
    tx.control()
        .reassign_rx_channel(dev_id, LogicalChannel::TFL, RxOutputMode::Line)
        .unwrap();

    let reassign_deadline = Instant::now() + Duration::from_secs(2);
    let mut confirmed_tfl = false;
    while Instant::now() < reassign_deadline {
        let rx_ch = shared.assigned_channel.load(Ordering::Relaxed);
        let ep_ok = tx.control().endpoints().into_iter().any(|ep| {
            ep.device_id == dev_id
                && ep.logical_ch == LogicalChannel::TFL
                && ep.output_mode == RxOutputMode::Line
                && ep.state == RxNodeState::Ready
                && !ep.muted
        });
        if rx_ch == LogicalChannel::TFL as u32 && ep_ok {
            confirmed_tfl = true;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    assert!(
        confirmed_tfl,
        "TX and RX must converge cleanly to Ready + unmuted on TFL after reassignment"
    );

    // 3. Inject simulated hardware amp fault on RX -> TX must latch Fault + muted
    //    and send failsafe MuteControl back to RX.
    shared.amp_fault_code.store(0x04, Ordering::Relaxed);

    let fault_deadline = Instant::now() + Duration::from_secs(2);
    let mut fault_handled = false;
    while Instant::now() < fault_deadline {
        let tx_fault = tx.control().endpoints().into_iter().any(|ep| {
            ep.device_id == dev_id && ep.state == RxNodeState::Fault && ep.muted
        });
        let rx_muted = shared.muted.load(Ordering::Relaxed);
        if tx_fault && rx_muted {
            fault_handled = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    shutdown.store(true, Ordering::Relaxed);
    play.join();
    net.join();
    drop(tx);

    assert!(
        fault_handled,
        "amp_fault telemetry must trigger TX Fault state + failsafe mute on both TX and RX"
    );
}
