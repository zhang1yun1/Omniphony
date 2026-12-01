//! `waudio-rx-sim` — Linux wireless RX simulator CLI.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use waudio_proto::{DEFAULT_CLOCK_PORT, DEFAULT_CONTROL_PORT};
use waudio_rx_sim::jitter_buf::DEFAULT_JITTER_CAPACITY;
use waudio_rx_sim::net::{RxNetConfig, RxNetThread, RxSharedState};
use waudio_rx_sim::playback::{NullTimerPlayback, RxPlaybackHandle, StdoutPcmPlayback};
use waudio_rx_sim::pll::RxSyncConfig;

#[derive(Debug, Parser)]
#[command(name = "waudio-rx-sim", about = "WAudio Linux wireless RX node simulator")]
struct Args {
    /// Stable 64-bit RX device ID (hex `0x...` or decimal).
    #[arg(long, default_value = "0x0000000000000001")]
    device_id: String,

    /// TX host IP address.
    #[arg(long, default_value = "127.0.0.1")]
    tx_host: String,

    /// TX clock UDP port.
    #[arg(long, default_value_t = DEFAULT_CLOCK_PORT)]
    tx_clock_port: u16,

    /// TX control UDP port.
    #[arg(long, default_value_t = DEFAULT_CONTROL_PORT)]
    tx_control_port: u16,

    /// Local IP to bind RX sockets to.
    #[arg(long, default_value = "0.0.0.0")]
    bind_addr: String,

    /// Local UDP port to receive audio packets (0 = ephemeral).
    #[arg(long, default_value_t = 0)]
    audio_port: u16,

    /// Nominal sample rate (Hz).
    #[arg(long, default_value_t = 48_000)]
    sample_rate: u32,

    /// Run headless timer sink instead of opening PipeWire audio output.
    #[arg(long)]
    null_output: bool,

    /// Stream paced raw S16LE PCM to stdout (for piping into `aplay` on ALSA-only hosts).
    #[arg(long)]
    stdout_pcm: bool,

    /// Simulated RX crystal drift in ppm (only applies with `--null-output`).
    #[arg(long, default_value_t = 0.0)]
    crystal_drift_ppm: f64,

    /// Optional PipeWire sink node.name target.
    #[arg(long)]
    pw_target: Option<String>,

    /// Duplicate mono RX channel to stereo L+R on PipeWire output.
    #[arg(long, default_value_t = true)]
    stereo_mirror: bool,

    /// Stop automatically after N seconds (0 = run until killed).
    #[arg(long, default_value_t = 0)]
    seconds: u64,
}

fn parse_device_id(raw: &str) -> Result<u64> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16).with_context(|| format!("invalid hex device_id '{raw}'"))
    } else {
        s.parse::<u64>()
            .with_context(|| format!("invalid decimal device_id '{raw}'"))
    }
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let args = Args::parse();
    let device_id = parse_device_id(&args.device_id)?;

    let tx_clock_addr: SocketAddr = format!("{}:{}", args.tx_host, args.tx_clock_port).parse()?;
    let tx_control_addr: SocketAddr =
        format!("{}:{}", args.tx_host, args.tx_control_port).parse()?;

    let shared = Arc::new(RxSharedState::new(DEFAULT_JITTER_CAPACITY));
    let shutdown = Arc::new(AtomicBool::new(false));

    let mut net = RxNetThread::start(
        RxNetConfig {
            device_id,
            tx_control_addr,
            tx_clock_addr,
            bind_addr: args.bind_addr,
            audio_listen_port: args.audio_port,
            max_rate: args.sample_rate,
        },
        Arc::clone(&shared),
        Arc::clone(&shutdown),
    )?;

    let sync_cfg = RxSyncConfig {
        sample_rate_hz: args.sample_rate,
        ..RxSyncConfig::default()
    };

    let mut playback = if args.stdout_pcm {
        RxPlaybackHandle::StdoutPcm(StdoutPcmPlayback::start(
            sync_cfg,
            192,
            args.stereo_mirror,
            Arc::clone(&shared),
            Arc::clone(&shutdown),
        )?)
    } else if args.null_output {
        RxPlaybackHandle::NullTimer(NullTimerPlayback::start(
            sync_cfg,
            192,
            args.crystal_drift_ppm,
            Arc::clone(&shared),
            Arc::clone(&shutdown),
        )?)
    } else {
        #[cfg(all(target_os = "linux", feature = "pipewire"))]
        {
            RxPlaybackHandle::Pipewire(waudio_rx_sim::playback::PipewireRxPlayback::start(
                sync_cfg,
                args.pw_target,
                args.stereo_mirror,
                Arc::clone(&shared),
                Arc::clone(&shutdown),
            )?)
        }
        #[cfg(not(all(target_os = "linux", feature = "pipewire")))]
        {
            let _ = args.pw_target;
            RxPlaybackHandle::NullTimer(NullTimerPlayback::start(
                sync_cfg,
                192,
                args.crystal_drift_ppm,
                Arc::clone(&shared),
                Arc::clone(&shutdown),
            )?)
        }
    };

    log::info!(
        "waudio-rx-sim started: device=0x{device_id:016x}, audio_listen={}, tx_ctrl={tx_control_addr}, tx_clk={tx_clock_addr}",
        net.audio_local_addr
    );

    let start = std::time::Instant::now();
    loop {
        thread::sleep(Duration::from_secs(1));
        let m = *shared.sync_metrics.lock();
        let rx_pkts = shared.audio_packets_rx.load(Ordering::Relaxed);
        let fec_rec = shared.fec_recovered.load(Ordering::Relaxed);
        let lost = shared.seq_lost.load(Ordering::Relaxed);
        let jitter_us = shared.clock.lock().jitter_us();
        log::info!(
            "state={} rx_pkts={} lost={} fec_rec={} buf={:.0}smp phase_err={:+.1}us drift={:+.2}ppm rtt_jitter={}us realigns={}",
            if m.state == 1 { "LOCKED" } else { "BUFFERING" },
            rx_pkts,
            lost,
            fec_rec,
            m.buffered_samples,
            m.phase_err_us,
            m.drift_ppm,
            jitter_us,
            m.realign_events,
        );
        if args.seconds > 0 && start.elapsed() >= Duration::from_secs(args.seconds) {
            break;
        }
    }

    shutdown.store(true, Ordering::Relaxed);
    playback.join();
    net.join();
    Ok(())
}
