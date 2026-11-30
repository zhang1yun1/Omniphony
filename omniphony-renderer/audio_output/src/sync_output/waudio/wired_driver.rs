//! Master-clock drivers for [`WaudioRtProcessor`]:
//!
//! 1. **Hybrid wired+wireless mode (Linux PipeWire)**: opens a `wired_channels`-wide
//!    PipeWire `RT_PROCESS` stream so the local wired DAC clock drives the entire
//!    12-channel logical bus and wireless PTS timeline.
//! 2. **Pure-wireless / headless master clock mode**: uses a monotonic timer loop
//!    (`packet_ms` cadence) so WAudio runs even without a local sound card (e.g.
//!    full-wireless projector deployments or WSL2/CI testing).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;

use super::clock::mono_now_ns;
use super::router::WaudioRtProcessor;
use crate::sync_output::core::DeviceTiming;

pub enum MasterDriverHandle {
    Timer(TimerDriver),
    #[cfg(target_os = "linux")]
    Pipewire(PipewireWiredDriver),
}

impl MasterDriverHandle {
    pub fn join(&mut self) {
        match self {
            Self::Timer(t) => t.join(),
            #[cfg(target_os = "linux")]
            Self::Pipewire(p) => p.join(),
        }
    }
}

/// Synthetic monotonic master clock driver for pure-wireless / headless mode.
pub struct TimerDriver {
    handle: Option<JoinHandle<()>>,
}

impl TimerDriver {
    pub fn start(
        mut processor: WaudioRtProcessor,
        sample_rate_hz: u32,
        cycle_frames: usize,
        streaming: Arc<AtomicBool>,
        shutdown: Arc<AtomicBool>,
    ) -> Result<Self> {
        let cycle_frames = cycle_frames.max(1);
        let period = Duration::from_secs_f64(cycle_frames as f64 / f64::from(sample_rate_hz));

        let handle = thread::Builder::new()
            .name("waudio-timer-master".into())
            .spawn(move || {
                streaming.store(true, Ordering::Relaxed);
                let start = Instant::now();
                let start_mono_ns = mono_now_ns();
                let mut cycle_idx = 0u64;
                let mut pos_frames = 0.0f64;
                let mut dummy_wired = [];

                while !shutdown.load(Ordering::Relaxed) {
                    let ideal_elapsed_ns = ((cycle_idx as u128 * cycle_frames as u128)
                        * 1_000_000_000u128
                        / u128::from(sample_rate_hz)) as u64;
                    let t_s = (start_mono_ns.saturating_add(ideal_elapsed_ns)) as f64 * 1e-9;
                    let timing = DeviceTiming {
                        t_s,
                        position_frames: pos_frames,
                        heard_delay_s: cycle_frames as f64 / f64::from(sample_rate_hz),
                    };
                    let written =
                        processor.process_cycle(timing, &mut dummy_wired, 0, cycle_frames);
                    pos_frames += written as f64;

                    cycle_idx += 1;
                    let next_wake = start + period.mul_f64(cycle_idx as f64);
                    let now = Instant::now();
                    if next_wake > now {
                        thread::sleep(next_wake - now);
                    }
                }
                streaming.store(false, Ordering::Relaxed);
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

/// Linux PipeWire wired DAC driver: PipeWire's `RT_PROCESS` callback directly
/// drives [`WaudioRtProcessor::process_cycle`].
#[cfg(target_os = "linux")]
pub struct PipewireWiredDriver {
    handle: Option<JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl PipewireWiredDriver {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        processor: WaudioRtProcessor,
        target: Option<String>,
        wired_channels: u32,
        sample_rate_hz: u32,
        quantum: u32,
        streaming: Arc<AtomicBool>,
        refusal: Arc<Mutex<Option<String>>>,
        shutdown: Arc<AtomicBool>,
    ) -> Result<Self> {
        use anyhow::anyhow;

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();
        let shutdown_thread = Arc::clone(&shutdown);
        let handle = thread::Builder::new()
            .name("waudio-pw-master".into())
            .spawn(move || {
                if let Err(e) = run_pw_wired(
                    processor,
                    target,
                    wired_channels,
                    sample_rate_hz,
                    quantum,
                    &streaming,
                    &refusal,
                    &shutdown_thread,
                    &ready_tx,
                ) {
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
                Err(anyhow!("WAudio PipeWire wired driver did not start within 5 s"))
            }
        }
    }

    pub fn join(&mut self) {
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[cfg(target_os = "linux")]
#[allow(clippy::too_many_arguments)]
fn run_pw_wired(
    processor: WaudioRtProcessor,
    target: Option<String>,
    wired_channels: u32,
    sample_rate_hz: u32,
    quantum: u32,
    streaming: &Arc<AtomicBool>,
    refusal: &Arc<Mutex<Option<String>>>,
    shutdown: &Arc<AtomicBool>,
    ready: &std::sync::mpsc::Sender<Result<()>>,
) -> Result<()> {
    use anyhow::anyhow;
    use pipewire as pw;
    use std::mem::MaybeUninit;

    use crate::pipewire::output_target_properties;

    struct PwCallback {
        processor: WaudioRtProcessor,
        channels: usize,
        rate: f64,
    }

    pw::init();
    // SAFETY: thread loop lives on this thread and outlives all objects built from it.
    let main_loop = unsafe { pw::thread_loop::ThreadLoopRc::new(Some("waudio-pw-master"), None) }
        .map_err(|e| anyhow!("PipeWire thread loop: {e}"))?;
    let context = pw::context::ContextRc::new(&main_loop, None)
        .map_err(|e| anyhow!("PipeWire context: {e}"))?;
    let core = context
        .connect_rc(None)
        .map_err(|e| anyhow!("PipeWire connect: {e}"))?;

    let mut props = pw::properties::PropertiesBox::new();
    props.insert(*pw::keys::MEDIA_TYPE, "Audio");
    props.insert(*pw::keys::MEDIA_CATEGORY, "Playback");
    props.insert(*pw::keys::MEDIA_ROLE, "Movie");
    props.insert("node.name", "waudio-tx-wired");
    props.insert("node.latency", format!("{quantum}/{sample_rate_hz}"));
    if let Some(ref t) = target {
        for (k, v) in output_target_properties(t) {
            props.insert(k, v);
        }
    }

    let stream = pw::stream::StreamBox::new(&core, "waudio-tx-wired", props)
        .map_err(|e| anyhow!("PipeWire stream: {e}"))?;

    let streaming_cb = Arc::clone(streaming);
    let refusal_cb = Arc::clone(refusal);
    let cb = PwCallback {
        processor,
        channels: wired_channels as usize,
        rate: f64::from(sample_rate_hz),
    };

    let _listener = stream
        .add_local_listener_with_user_data(cb)
        .state_changed(move |_, _, _old, new| {
            let is_streaming = matches!(new, pw::stream::StreamState::Streaming);
            streaming_cb.store(is_streaming, Ordering::Relaxed);
            match new {
                pw::stream::StreamState::Error(msg) => {
                    *refusal_cb.lock() = Some(msg.to_string());
                }
                pw::stream::StreamState::Streaming => {
                    *refusal_cb.lock() = None;
                }
                _ => {}
            }
        })
        .process(move |stream, data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let requested = buffer.requested() as usize;
            let mut time = MaybeUninit::<pw::sys::pw_time>::zeroed();
            // SAFETY: valid stream; libpipewire writes `pw_time`.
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
            let written_frames = match d.data() {
                Some(slice) => {
                    let capacity = slice.len() / (4 * ch);
                    let frames = if requested > 0 {
                        requested.min(capacity)
                    } else {
                        capacity
                    };
                    // SAFETY: mapped buffer holds at least `frames * ch` f32 samples.
                    let dest = unsafe {
                        std::slice::from_raw_parts_mut(
                            slice.as_mut_ptr() as *mut f32,
                            frames * ch,
                        )
                    };
                    if time.now > 0 && time.rate.denom != 0 {
                        let (num, denom) = (time.rate.num as f64, time.rate.denom as f64);
                        let timing = DeviceTiming {
                            t_s: time.now as f64 * 1e-9,
                            position_frames: time.ticks as f64 * (num * data.rate / denom),
                            heard_delay_s: (time.buffered as f64 + frames as f64) / data.rate
                                + time.delay as f64 * (num / denom),
                        };
                        data.processor.process_cycle(timing, dest, ch, frames)
                    } else {
                        dest.fill(0.0);
                        frames
                    }
                }
                None => 0,
            };
            let chunk = d.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = (4 * ch) as i32;
            *chunk.size_mut() = (written_frames * 4 * ch) as u32;
        })
        .register()
        .map_err(|e| anyhow!("PipeWire listener: {e}"))?;

    // Build unpositioned F32LE format pod so channels link 1:1 to Pro Audio AUX ports.
    let mut info = pw::spa::param::audio::AudioInfoRaw::new();
    info.set_format(pw::spa::param::audio::AudioFormat::F32LE);
    info.set_rate(sample_rate_hz);
    info.set_channels(wired_channels);
    info.set_flags(pw::spa::param::audio::AudioInfoRawFlags::UNPOSITIONED);
    let pod_bytes = pw::spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &pw::spa::pod::Value::Object(pw::spa::pod::Object {
            type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
            id: pw::spa::param::ParamType::EnumFormat.as_raw(),
            properties: info.into(),
        }),
    )
    .map_err(|e| anyhow!("WAudio format pod: {e:?}"))?
    .0
    .into_inner();
    let pod = pw::spa::pod::Pod::from_bytes(&pod_bytes)
        .ok_or_else(|| anyhow!("invalid WAudio format pod"))?;

    stream
        .connect(
            pw::spa::utils::Direction::Output,
            None,
            pw::stream::StreamFlags::AUTOCONNECT
                | pw::stream::StreamFlags::MAP_BUFFERS
                | pw::stream::StreamFlags::RT_PROCESS,
            &mut [pod],
        )
        .map_err(|e| anyhow!("WAudio PipeWire connect: {e}"))?;

    main_loop.start();
    let _ = ready.send(Ok(()));

    while !shutdown.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(20));
    }

    let _lock = main_loop.lock();
    let _ = stream.disconnect();
    drop(_lock);
    main_loop.stop();
    streaming.store(false, Ordering::Relaxed);
    Ok(())
}
