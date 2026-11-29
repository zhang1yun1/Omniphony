//! Lock-free TX Audio Master Clock anchor shared between the RT callback
//! thread and the non-RT clock beacon / ping-pong responder thread.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Monotonic clock reading in nanoseconds (`CLOCK_MONOTONIC` on Unix).
pub fn mono_now_ns() -> u64 {
    #[cfg(unix)]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid stack struct; CLOCK_MONOTONIC never fails on Linux/macOS.
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        }
        (ts.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec as u64)
    }
    #[cfg(not(unix))]
    {
        (crate::sync_output::clock::reference_now_s() * 1e9) as u64
    }
}

/// Consistent point-in-time snapshot of the TX master audio clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockAnchorSnapshot {
    pub master_sample_pos: u64,
    pub mono_time_ns: u64,
    pub sample_rate_hz: u32,
}

/// Seqlock-protected master clock anchor.
///
/// The RT audio callback is the sole writer (`publish`), performing only atomic
/// stores and fences with zero locks or allocations. Non-RT readers (`snapshot`,
/// `extrapolate_sample_pos`) spin briefly only if they race with a 2-ns write.
pub struct MasterClockAnchor {
    seq: AtomicU64,
    master_sample_pos: AtomicU64,
    mono_time_ns: AtomicU64,
    sample_rate_hz: AtomicU32,
}

impl Default for MasterClockAnchor {
    fn default() -> Self {
        Self::new()
    }
}

impl MasterClockAnchor {
    pub const fn new() -> Self {
        Self {
            seq: AtomicU64::new(0),
            master_sample_pos: AtomicU64::new(0),
            mono_time_ns: AtomicU64::new(0),
            sample_rate_hz: AtomicU32::new(0),
        }
    }

    /// Publish a new `(master_sample_pos, mono_time_ns, sample_rate_hz)` anchor
    /// from the single RT writer thread.
    #[inline]
    pub fn publish(&self, master_sample_pos: u64, mono_time_ns: u64, sample_rate_hz: u32) {
        let s = self.seq.load(Ordering::Relaxed);
        // Mark odd = write in progress.
        self.seq.store(s.wrapping_add(1), Ordering::Release);
        std::sync::atomic::fence(Ordering::Release);
        self.master_sample_pos
            .store(master_sample_pos, Ordering::Relaxed);
        self.mono_time_ns.store(mono_time_ns, Ordering::Relaxed);
        self.sample_rate_hz.store(sample_rate_hz, Ordering::Relaxed);
        // Mark even = stable snapshot visible.
        self.seq.store(s.wrapping_add(2), Ordering::Release);
    }

    /// Read a tear-free snapshot, or `None` before the first RT cycle publishes.
    pub fn snapshot(&self) -> Option<ClockAnchorSnapshot> {
        loop {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 == 0 {
                return None;
            }
            if (s1 & 1) != 0 {
                std::hint::spin_loop();
                continue;
            }
            let pos = self.master_sample_pos.load(Ordering::Relaxed);
            let mono = self.mono_time_ns.load(Ordering::Relaxed);
            let rate = self.sample_rate_hz.load(Ordering::Relaxed);
            std::sync::atomic::fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Acquire);
            if s1 == s2 {
                if rate == 0 {
                    return None;
                }
                return Some(ClockAnchorSnapshot {
                    master_sample_pos: pos,
                    mono_time_ns: mono,
                    sample_rate_hz: rate,
                });
            }
        }
    }

    /// Extrapolate the master audio sample position to an arbitrary monotonic
    /// timestamp `at_mono_ns` (e.g., exact `ClockPing` arrival time `t2`).
    pub fn extrapolate_sample_pos(&self, at_mono_ns: u64) -> Option<(u64, u32)> {
        let snap = self.snapshot()?;
        let delta_ns = at_mono_ns as i128 - snap.mono_time_ns as i128;
        let delta_samples = (delta_ns * i128::from(snap.sample_rate_hz)) / 1_000_000_000;
        let pos = (snap.master_sample_pos as i128 + delta_samples).max(0) as u64;
        Some((pos, snap.sample_rate_hz))
    }
}
