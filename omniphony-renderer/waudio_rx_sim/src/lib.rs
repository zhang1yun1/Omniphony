//! WAudio Linux RX simulator library.
//!
//! Implements the complete RX-side signal & synchronisation chain:
//! - [`clock_sync`]: Min-RTT two-way clock filter (and optional hardware TSF mapping);
//! - [`jitter_buf`]: PTS-indexed ring jitter buffer with simple PLC on unrecovered gaps;
//! - [`pll`]: Lock-in PTS scheduler + critically-damped PI servo + `audio_rt::DriftResampler`;
//! - [`net`]: UDP receiver, XOR FEC single-loss recovery, registration & telemetry loop;
//! - [`playback`]: Linux PipeWire realtime playback and headless timer sink.

pub mod clock_sync;
pub mod jitter_buf;
pub mod net;
pub mod playback;
pub mod pll;

/// Monotonic clock in nanoseconds (`CLOCK_MONOTONIC` on Unix).
pub fn mono_now_ns() -> u64 {
    #[cfg(unix)]
    {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid stack struct.
        unsafe {
            libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts);
        }
        (ts.tv_sec as u64)
            .saturating_mul(1_000_000_000)
            .saturating_add(ts.tv_nsec as u64)
    }
    #[cfg(not(unix))]
    {
        0
    }
}
