//! RT-safe 12-channel logical bus router, lock-free triple-buffer routing
//! snapshot handoff, and wired alignment delay bank with clickless mute ramps.

use std::cell::UnsafeCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use audio_rt::Producer;
use waudio_proto::{LOGICAL_CHANNELS, RxOutputMode};

use super::clock::{MasterClockAnchor, mono_now_ns};
use crate::sync_output::core::{DeviceTiming, OutputCore};

pub const MAX_WIRED_CHANNELS: usize = 8;
pub const MAX_RX_NODES: usize = 16;

/// Maximum wired alignment delay supported per channel (250 ms).
pub const MAX_WIRED_ALIGN_DELAY_MS: f64 = 250.0;

/// Clickless mute/unmute ramp duration (5 ms).
const MUTE_RAMP_MS: f32 = 5.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WiredSlot {
    pub logical_ch: u8,
    pub gain: f32,
    pub extra_delay_samples: u32,
    pub muted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WirelessSlot {
    pub logical_ch: u8,
    pub device_id: u64,
    pub gain: f32,
    pub muted: bool,
    pub output_mode: RxOutputMode,
}

/// Flat, cache-friendly routing snapshot consumed without locks by the RT audio callback.
#[derive(Debug, Clone, PartialEq)]
pub struct RoutingSnapshot {
    pub generation: u64,
    pub wired_sources: [Option<WiredSlot>; MAX_WIRED_CHANNELS],
    pub wireless_sources: [Option<WirelessSlot>; MAX_RX_NODES],
    pub wired_align_delay_samples: u32,
    pub wireless_lead_samples: u32,
    pub master_mute: bool,
}

impl RoutingSnapshot {
    pub fn active_wireless_mask(&self) -> u16 {
        let mut mask = 0u16;
        for (i, slot) in self.wireless_sources.iter().enumerate() {
            if slot.is_some() {
                mask |= 1u16 << i;
            }
        }
        mask
    }
}

/// Lock-free single-writer, single-reader triple buffer for handing off
/// [`RoutingSnapshot`] updates to the RT callback without allocation or locks.
pub struct TripleBuffer<T> {
    slots: [UnsafeCell<T>; 3],
    /// Index of the latest published slot (0, 1, or 2), with bit 2 (`0x4`)
    /// indicating an unread update is waiting.
    middle: AtomicUsize,
}

// SAFETY: At any instant the writer exclusively owns `writer_idx`, the reader
// exclusively owns `reader_idx`, and `middle` owns the third slot. Swapping
// indices atomically transfers exclusive ownership without concurrent aliasing.
unsafe impl<T: Send> Sync for TripleBuffer<T> {}
unsafe impl<T: Send> Send for TripleBuffer<T> {}

pub struct TripleBufferWriter<T> {
    shared: Arc<TripleBuffer<T>>,
    back_idx: usize,
}

pub struct TripleBufferReader<T> {
    shared: Arc<TripleBuffer<T>>,
    front_idx: usize,
}

const DIRTY_BIT: usize = 0b100;
const IDX_MASK: usize = 0b011;

pub fn triple_buffer<T: Clone + Send>(
    initial: T,
) -> (TripleBufferWriter<T>, TripleBufferReader<T>) {
    let shared = Arc::new(TripleBuffer {
        slots: [
            UnsafeCell::new(initial.clone()),
            UnsafeCell::new(initial.clone()),
            UnsafeCell::new(initial),
        ],
        middle: AtomicUsize::new(1), // slot 0 = front (reader), 1 = middle, 2 = back (writer)
    });
    (
        TripleBufferWriter {
            shared: Arc::clone(&shared),
            back_idx: 2,
        },
        TripleBufferReader {
            shared,
            front_idx: 0,
        },
    )
}

impl<T> TripleBufferWriter<T> {
    /// Publish a new snapshot. Only the single control writer may call this.
    pub fn publish(&mut self, value: T) {
        // SAFETY: `self.back_idx` is exclusively owned by this writer.
        unsafe {
            *self.shared.slots[self.back_idx].get() = value;
        }
        let prev = self
            .shared
            .middle
            .swap(self.back_idx | DIRTY_BIT, Ordering::AcqRel);
        self.back_idx = prev & IDX_MASK;
    }
}

impl<T> TripleBufferReader<T> {
    /// Obtain a reference to the newest published snapshot (O(1), lock-free).
    #[inline]
    pub fn read(&mut self) -> &T {
        let mid = self.shared.middle.load(Ordering::Acquire);
        if (mid & DIRTY_BIT) != 0 {
            let prev = self.shared.middle.swap(self.front_idx, Ordering::AcqRel);
            self.front_idx = prev & IDX_MASK;
        }
        // SAFETY: `self.front_idx` is exclusively owned by this reader.
        unsafe { &*self.shared.slots[self.front_idx].get() }
    }
}

/// Fixed-capacity wired alignment delay bank with clickless mute ramps.
pub struct WiredAlignDelayBank {
    buf: Vec<f32>,
    capacity: usize,
    write_idx: usize,
    ramp_gain: [f32; MAX_WIRED_CHANNELS],
    ramp_step: f32,
}

impl WiredAlignDelayBank {
    pub fn new(sample_rate_hz: u32) -> Self {
        let max_delay = ((MAX_WIRED_ALIGN_DELAY_MS * f64::from(sample_rate_hz)) / 1000.0)
            .ceil() as usize;
        let capacity = max_delay.max(1) + 2;
        let ramp_samples = (MUTE_RAMP_MS * sample_rate_hz as f32 / 1000.0).max(1.0);
        Self {
            buf: vec![0.0; MAX_WIRED_CHANNELS * capacity],
            capacity,
            write_idx: 0,
            ramp_gain: [0.0; MAX_WIRED_CHANNELS], // boot muted, ramps in smoothly on first active frames
            ramp_step: 1.0 / ramp_samples,
        }
    }

    pub fn max_delay_samples(&self) -> u32 {
        (self.capacity - 2) as u32
    }

    /// Process one multi-channel frame from the 12ch logical bus into `wired_out`.
    #[inline]
    pub fn process_frame(
        &mut self,
        routing: &RoutingSnapshot,
        logical_frame: &[f32],
        wired_out: &mut [f32],
    ) {
        let cap = self.capacity;
        let w = self.write_idx;
        let out_ch = wired_out.len().min(MAX_WIRED_CHANNELS);
        let max_delay = self.max_delay_samples();

        for ch in 0..out_ch {
            let base = ch * cap;
            let (raw_sample, delay, gain, target_mute) = match routing.wired_sources[ch] {
                Some(slot) => {
                    let s = logical_frame
                        .get(usize::from(slot.logical_ch))
                        .copied()
                        .unwrap_or(0.0);
                    let total_delay = routing
                        .wired_align_delay_samples
                        .saturating_add(slot.extra_delay_samples)
                        .min(max_delay);
                    (s, total_delay as usize, slot.gain, routing.master_mute || slot.muted)
                }
                None => (0.0, 0, 0.0, true),
            };

            self.buf[base + w] = raw_sample;
            let read_idx = if w >= delay { w - delay } else { w + cap - delay };
            let delayed = self.buf[base + read_idx];

            // Advance clickless mute ramp.
            let g = &mut self.ramp_gain[ch];
            if target_mute {
                *g = (*g - self.ramp_step).max(0.0);
            } else {
                *g = (*g + self.ramp_step).min(1.0);
            }
            wired_out[ch] = delayed * gain * (*g);
        }

        // Zero any extra physical channels beyond MAX_WIRED_CHANNELS.
        for extra in wired_out.iter_mut().skip(out_ch) {
            *extra = 0.0;
        }

        self.write_idx += 1;
        if self.write_idx == cap {
            self.write_idx = 0;
        }
    }
}

/// Per-cycle metadata handed lock-free from the RT callback to the wireless TX thread.
#[derive(Debug, Clone, Copy, Default)]
pub struct WirelessBatchMeta {
    pub master_sample_pos: u64,
    pub mono_time_ns: u64,
    pub frame_count: u16,
    pub routing_gen: u64,
    pub wireless_lead_samples: u32,
    pub active_slot_mask: u16,
}

/// Core RT processor executed on every hardware/timer audio cycle.
///
/// Zero heap allocation, zero locks, zero syscalls in [`process_cycle`].
pub struct WaudioRtProcessor {
    core: OutputCore,
    sample_rate_hz: u32,
    logical_channels: usize,
    logical_scratch: Vec<f32>,
    routing_reader: TripleBufferReader<RoutingSnapshot>,
    wired_delay: WiredAlignDelayBank,
    wireless_pcm_tx: Producer<f32>,
    wireless_meta_tx: Producer<WirelessBatchMeta>,
    clock_anchor: Arc<MasterClockAnchor>,
    master_sample_pos: u64,
    wireless_overruns: Arc<AtomicU64>,
}

impl WaudioRtProcessor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        core: OutputCore,
        sample_rate_hz: u32,
        max_frames: usize,
        routing_reader: TripleBufferReader<RoutingSnapshot>,
        wireless_pcm_tx: Producer<f32>,
        wireless_meta_tx: Producer<WirelessBatchMeta>,
        clock_anchor: Arc<MasterClockAnchor>,
        wireless_overruns: Arc<AtomicU64>,
    ) -> Self {
        Self {
            core,
            sample_rate_hz,
            logical_channels: LOGICAL_CHANNELS,
            logical_scratch: vec![0.0; max_frames.max(1) * LOGICAL_CHANNELS],
            routing_reader,
            wired_delay: WiredAlignDelayBank::new(sample_rate_hz),
            wireless_pcm_tx,
            wireless_meta_tx,
            clock_anchor,
            master_sample_pos: 0,
            wireless_overruns,
        }
    }

    /// Execute one RT audio cycle.
    ///
    /// - Pulls 12ch logical frames from `OutputCore` (with alignment delay
    ///   included in `heard_delay_s` so upstream A/V sync compensates automatically).
    /// - Routes & aligns wired channels into `wired_out` (if `wired_channels > 0`).
    /// - Pushes the 12ch logical bus + `WirelessBatchMeta` lock-free to the wireless TX thread.
    /// - Publishes the new `MasterClockAnchor`.
    pub fn process_cycle(
        &mut self,
        mut timing: DeviceTiming,
        wired_out: &mut [f32],
        wired_channels: usize,
        frames: usize,
    ) -> usize {
        let max_frames = self.logical_scratch.len() / self.logical_channels;
        let frames = frames.min(max_frames);
        if frames == 0 {
            return 0;
        }

        // Snapshot routing before calling core so we report accurate total latency.
        let align_delay_samples = self.routing_reader.read().wired_align_delay_samples;
        timing.heard_delay_s += f64::from(align_delay_samples) / f64::from(self.sample_rate_hz);

        let logical_slice = &mut self.logical_scratch[..frames * self.logical_channels];
        let written = self
            .core
            .process(timing, logical_slice, self.logical_channels);

        let routing = self.routing_reader.read();

        // 1. Wired output path (delayed to align with wireless jitter buffer).
        if wired_channels > 0 && wired_out.len() >= written * wired_channels {
            for i in 0..written {
                let src = &logical_slice[i * self.logical_channels..(i + 1) * self.logical_channels];
                let dst = &mut wired_out[i * wired_channels..(i + 1) * wired_channels];
                self.wired_delay.process_frame(routing, src, dst);
            }
        }

        // 2. Wireless output path (push 12ch logical bus + metadata lock-free).
        // Prefer the driver's DLL-smoothed `timing.t_s` (monotonic seconds) over a
        // raw wakeup `mono_now_ns()` so OS thread scheduling jitter does not leak
        // into the TX MasterClockAnchor / ClockPong timestamps.
        let active_mask = routing.active_wireless_mask();
        let now_ns = if timing.t_s > 0.0 {
            (timing.t_s * 1e9).round() as u64
        } else {
            mono_now_ns()
        };
        if active_mask != 0 && written > 0 {
            if self.wireless_pcm_tx.free() >= written && self.wireless_meta_tx.free() >= 1 {
                let pushed = self
                    .wireless_pcm_tx
                    .push(&logical_slice[..written * self.logical_channels]);
                if pushed == written {
                    let meta = WirelessBatchMeta {
                        master_sample_pos: self.master_sample_pos,
                        mono_time_ns: now_ns,
                        frame_count: written as u16,
                        routing_gen: routing.generation,
                        wireless_lead_samples: routing.wireless_lead_samples,
                        active_slot_mask: active_mask,
                    };
                    let _ = self.wireless_meta_tx.push(&[meta]);
                } else {
                    self.wireless_overruns.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                self.wireless_overruns.fetch_add(1, Ordering::Relaxed);
            }
        }

        // 3. Publish master clock anchor and advance sample timeline.
        self.clock_anchor
            .publish(self.master_sample_pos, now_ns, self.sample_rate_hz);
        self.master_sample_pos = self.master_sample_pos.wrapping_add(written as u64);

        written
    }
}
