//! RX audio output sinks: headless timer sink (for WSL2/CI/multi-node tests)
//! and Linux PipeWire realtime playback sink (for real hardware speakers/headphones).

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::mono_now_ns;
use crate::net::RxSharedState;
use crate::pll::{RxSyncConfig, RxSyncEngine};

pub enum RxPlaybackHandle {
    NullTimer(NullTimerPlayback),
    StdoutPcm(StdoutPcmPlayback),
    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    Pipewire(PipewireRxPlayback),
}

impl RxPlaybackHandle {
    pub fn join(&mut self) {
        match self {
            Self::NullTimer(n) => n.join(),
            Self::StdoutPcm(s) => s.join(),
            #[cfg(all(target_os = "linux", feature = "pipewire"))]
            Self::Pipewire(p) => p.join(),
        }
    }
}

/// Paced raw S16LE PCM writer to `stdout` (for piping directly into `aplay` on
/// ALSA-only embedded Linux targets such as CoreELEC).
pub struct StdoutPcmPlayback {
    handle: Option<JoinHandle<()>>,
}

impl StdoutPcmPlayback {
    pub fn start(
        cfg: RxSyncConfig,
        cycle_frames: usize,
        stereo_mirror: bool,
        shared: Arc<RxSharedState>,
        shutdown: Arc<AtomicBool>,
    ) -> Result<Self> {
        let cycle_frames = cycle_frames.max(32);
        let channels = if stereo_mirror { 2usize } else { 1usize };
        let period = Duration::from_secs_f64(cycle_frames as f64 / f64::from(cfg.sample_rate_hz));

        let handle = thread::Builder::new()
            .name("waudio-rx-stdout-pcm".into())
            .spawn(move || {
                let mut engine = RxSyncEngine::new(cfg);
                let mut mono = vec![0.0f32; cycle_frames];
                let mut bytes = vec![0u8; cycle_frames * channels * 2];
                let mut stdout = std::io::stdout().lock();
                let start = Instant::now();
                let mut cycle = 0u64;

                while !shutdown.load(Ordering::Relaxed) {
                    let playout_ns = mono_now_ns();
                    engine.set_muted(shared.muted.load(Ordering::Relaxed));
                    {
                        let clock = shared.clock.lock();
                        let mut jitter = shared.jitter.lock();
                        engine.process_cycle(playout_ns, &clock, &mut jitter, &mut mono);
                    }
                    *shared.sync_metrics.lock() = engine.metrics;

                    for (i, &s) in mono.iter().enumerate() {
                        let q = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                        let le = q.to_le_bytes();
                        for c in 0..channels {
                            let off = (i * channels + c) * 2;
                            bytes[off] = le[0];
                            bytes[off + 1] = le[1];
                        }
                    }
                    if stdout.write_all(&bytes).is_err() {
                        shutdown.store(true, Ordering::Relaxed);
                        break;
                    }

                    cycle += 1;
                    let wake = start + period.mul_f64(cycle as f64);
                    let now = Instant::now();
                    if wake > now {
                        thread::sleep(wake - now);
                    }
                }
            })?;

        Ok(Self {
            handle: Some(handle),
        })
    }

    pub fn join(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Headless local-clock playback sink with optional simulated crystal drift (`ppm`).
pub struct NullTimerPlayback {
    handle: Option<JoinHandle<()>>,
}

impl NullTimerPlayback {
    pub fn start(
        cfg: RxSyncConfig,
        cycle_frames: usize,
        crystal_drift_ppm: f64,
        shared: Arc<RxSharedState>,
        shutdown: Arc<AtomicBool>,
    ) -> Result<Self> {
        let cycle_frames = cycle_frames.max(32);
        // Simulate a real RX crystal running slightly fast or slow.
        let actual_rate = f64::from(cfg.sample_rate_hz) * (1.0 + crystal_drift_ppm * 1e-6);
        let period = Duration::from_secs_f64(cycle_frames as f64 / actual_rate);

        let handle = thread::Builder::new()
            .name("waudio-rx-null-play".into())
            .spawn(move || {
                let mut engine = RxSyncEngine::new(cfg);
                let mut out = vec![0.0f32; cycle_frames];
                let start = Instant::now();
                let mut cycle = 0u64;

                while !shutdown.load(Ordering::Relaxed) {
                    let playout_ns = mono_now_ns();
                    engine.set_muted(shared.muted.load(Ordering::Relaxed));
                    {
                        let clock = shared.clock.lock();
                        let mut jitter = shared.jitter.lock();
                        engine.process_cycle(playout_ns, &clock, &mut jitter, &mut out);
                    }
                    *shared.sync_metrics.lock() = engine.metrics;

                    cycle += 1;
                    let wake = start + period.mul_f64(cycle as f64);
                    let now = Instant::now();
                    if wake > now {
                        thread::sleep(wake - now);
                    }
                }
            })?;

        Ok(Self {
            handle: Some(handle),
        })
    }

    pub fn join(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Linux PipeWire realtime playback sink (duplicates mono RX audio to stereo
/// or plays 1ch directly so it can be auditioned on any speaker/headphone).
#[cfg(all(target_os = "linux", feature = "pipewire"))]
pub struct PipewireRxPlayback {
    handle: Option<JoinHandle<()>>,
}

#[cfg(all(target_os = "linux", feature = "pipewire"))]
impl PipewireRxPlayback {
    pub fn start(
        cfg: RxSyncConfig,
        target: Option<String>,
        stereo_mirror: bool,
        shared: Arc<RxSharedState>,
        shutdown: Arc<AtomicBool>,
    ) -> Result<Self> {
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
        let shutdown_t = Arc::clone(&shutdown);
        let handle = thread::Builder::new()
            .name("waudio-rx-pw-play".into())
            .spawn(move || {
                if let Err(e) =
                    run_pw_rx(cfg, target, stereo_mirror, shared, &shutdown_t, &ready_tx)
                {
                    let _ = ready_tx.send(Err(e));
                }
            })?;

        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                handle: Some(handle),
            }),
            Ok(Err(e)) => {
                let _ = handle.join();
                Err(e)
            }
            Err(_) => {
                shutdown.store(true, Ordering::Relaxed);
                let _ = handle.join();
                anyhow::bail!("waudio-rx PipeWire playback did not start within 5 s")
            }
        }
    }

    pub fn join(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(all(target_os = "linux", feature = "pipewire"))]
fn run_pw_rx(
    cfg: RxSyncConfig,
    target: Option<String>,
    stereo_mirror: bool,
    shared: Arc<RxSharedState>,
    shutdown: &Arc<AtomicBool>,
    ready: &std::sync::mpsc::Sender<Result<()>>,
) -> Result<()> {
    use anyhow::anyhow;
    use pipewire as pw;
    use std::mem::MaybeUninit;

    struct Cb {
        engine: RxSyncEngine,
        shared: Arc<RxSharedState>,
        mono_scratch: Vec<f32>,
        channels: usize,
        rate: f64,
    }

    pw::init();
    // SAFETY: thread loop lives on this thread and outlives all objects built from it.
    let main_loop = unsafe { pw::thread_loop::ThreadLoopRc::new(Some("waudio-rx-pw"), None) }
        .map_err(|e| anyhow!("PipeWire thread loop: {e}"))?;
    let context = pw::context::ContextRc::new(&main_loop, None)
        .map_err(|e| anyhow!("PipeWire context: {e}"))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| anyhow!("PipeWire connect: {e}"))?;

    let channels: u32 = if stereo_mirror { 2 } else { 1 };
    let mut props = pw::properties::PropertiesBox::new();
    props.insert(*pw::keys::MEDIA_TYPE, "Audio");
    props.insert(*pw::keys::MEDIA_CATEGORY, "Playback");
    props.insert("node.name", "waudio-rx-sim");
    props.insert("node.latency", format!("192/{}", cfg.sample_rate_hz));
    if let Some(ref t) = target {
        props.insert("target.object", t.as_str());
        props.insert("node.target", t.as_str());
    }

    let stream = pw::stream::StreamBox::new(&core, "waudio-rx-sim", props)
        .map_err(|e| anyhow!("PipeWire stream: {e}"))?;

    let cb = Cb {
        engine: RxSyncEngine::new(cfg),
        shared,
        mono_scratch: vec![0.0; cfg.max_cycle_frames],
        channels: channels as usize,
        rate: f64::from(cfg.sample_rate_hz),
    };

    let _listener = stream
        .add_local_listener_with_user_data(cb)
        .process(move |stream, data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let requested = buffer.requested() as usize;
            let mut time = MaybeUninit::<pw::sys::pw_time>::zeroed();
            // SAFETY: valid stream; libpipewire fills `pw_time`.
            let time = unsafe {
                pw::sys::pw_stream_get_time_n(
                    stream.as_raw_ptr(),
                    time.as_mut_ptr(),
                    std::mem::size_of::<pw::sys::pw_time>(),
                );
                time.assume_init()
            };
            let ch = data.channels;
            let datas = buffer.datas_mut();
            let Some(d) = datas.first_mut() else {
                return;
            };
            let written = match d.data() {
                Some(slice) => {
                    let cap = slice.len() / (4 * ch);
                    let frames = if requested > 0 {
                        requested.min(cap)
                    } else {
                        cap
                    }
                    .min(data.mono_scratch.len());
                    // SAFETY: mapped PipeWire audio buffer holds `frames * ch` f32 samples.
                    let dest = unsafe {
                        std::slice::from_raw_parts_mut(slice.as_mut_ptr() as *mut f32, frames * ch)
                    };
                    let playout_ns = if time.now > 0 && time.rate.denom != 0 {
                        let delay_s = (time.buffered as f64 + frames as f64) / data.rate
                            + time.delay as f64 * (time.rate.num as f64 / time.rate.denom as f64);
                        (time.now as u64).saturating_add((delay_s * 1e9) as u64)
                    } else {
                        let delay_s = frames as f64 / data.rate;
                        mono_now_ns().saturating_add((delay_s * 1e9) as u64)
                    };
                    data.engine
                        .set_muted(data.shared.muted.load(Ordering::Relaxed));
                    {
                        let clock = data.shared.clock.lock();
                        let mut jitter = data.shared.jitter.lock();
                        data.engine.process_cycle(
                            playout_ns,
                            &clock,
                            &mut jitter,
                            &mut data.mono_scratch[..frames],
                        );
                    }
                    *data.shared.sync_metrics.lock() = data.engine.metrics;
                    for i in 0..frames {
                        let s = data.mono_scratch[i];
                        for c in 0..ch {
                            dest[i * ch + c] = s;
                        }
                    }
                    frames
                }
                None => 0,
            };
            let chunk = d.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = (4 * ch) as i32;
            *chunk.size_mut() = (written * 4 * ch) as u32;
        })
        .register()
        .map_err(|e| anyhow!("PipeWire listener: {e}"))?;

    let mut info = pw::spa::param::audio::AudioInfoRaw::new();
    info.set_format(pw::spa::param::audio::AudioFormat::F32LE);
    info.set_rate(cfg.sample_rate_hz);
    info.set_channels(channels);
    let pod_bytes = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(pw::spa::pod::Object {
            type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
            id: pw::spa::param::ParamType::EnumFormat.as_raw(),
            properties: info.into(),
        }),
    )
    .map_err(|e| anyhow!("PipeWire format pod: {e:?}"))?
    .0
    .into_inner();
    let pod = pw::spa::pod::Pod::from_bytes(&pod_bytes)
        .ok_or_else(|| anyhow!("invalid format pod"))?;

    stream
        .connect(
            pw::spa::utils::Direction::Output,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut [pod],
        )
        .map_err(|e| anyhow!("PipeWire connect: {e}"))?;

    main_loop.start();
    let _ = ready.send(Ok(()));

    while !shutdown.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(20));
    }

    let _lock = main_loop.lock();
    let _ = stream.disconnect();
    drop(_lock);
    main_loop.stop();
    Ok(())
}
