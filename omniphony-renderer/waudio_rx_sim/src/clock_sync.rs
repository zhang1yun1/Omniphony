//! RX-side TX Master Clock tracker supporting both:
//!
//! 1. **Mode B (Min-RTT two-way ping/pong filter)** — works on any standard
//!    5 GHz Wi-Fi AP without AP firmware changes, filtering out asymmetric
//!    queueing spikes by tracking the minimum RTT in a sliding window.
//! 2. **Mode A (Wi-Fi hardware TSF mapping)** — used automatically when
//!    `ClockBeacon` carries a non-zero `wifi_tsf_us` and the RX supplies its
//!    own local hardware TSF timestamp.

use std::collections::VecDeque;

use waudio_proto::sync::{ClockBeacon, ClockPong};

/// Sliding window size for Min-RTT filtering (20 probes @ 100 ms = 2 s).
const RTT_WINDOW_LEN: usize = 20;

#[derive(Debug, Clone, Copy)]
struct RttSample {
    /// Local RX midpoint time `t_rx_mid = (t1 + t4) / 2` (ns).
    rx_ns: f64,
    /// Estimated TX master sample position at `rx_ns`.
    tx_sample_pos: f64,
    /// Measured network round-trip time `(t4 - t1) - (t3 - t2)` (ns).
    rtt_ns: f64,
    /// Sample rate reported by TX (Hz).
    sample_rate_hz: u32,
}

/// Tracks the mapping `rx_mono_ns -> tx_master_sample_pos`.
#[derive(Debug, Clone)]
pub struct ClockTracker {
    window: VecDeque<RttSample>,
    /// Anchored linear model: `S_tx(t) = anchor_sample + (t - anchor_rx_ns) * slope_samples_per_ns`.
    locked: bool,
    anchor_rx_ns: f64,
    anchor_sample: f64,
    sample_rate_hz: u32,
    /// Filtered residual sample offset at `anchor_rx_ns`.
    smooth_alpha: f64,
    /// Optional TSF anchor (Mode A).
    tsf_anchor: Option<(u64, u64, u32)>, // (wifi_tsf_us, master_sample_pos, sample_rate)
}

impl Default for ClockTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ClockTracker {
    pub fn new() -> Self {
        Self {
            window: VecDeque::with_capacity(RTT_WINDOW_LEN + 1),
            locked: false,
            anchor_rx_ns: 0.0,
            anchor_sample: 0.0,
            sample_rate_hz: 48_000,
            smooth_alpha: 0.15,
            tsf_anchor: None,
        }
    }

    pub fn reset(&mut self) {
        self.window.clear();
        self.locked = false;
        self.tsf_anchor = None;
    }

    pub fn is_locked(&self) -> bool {
        self.locked
    }

    pub fn sample_rate_hz(&self) -> u32 {
        self.sample_rate_hz
    }

    /// Feed a `ClockBeacon` (updates TSF anchor if `wifi_tsf_us > 0`).
    pub fn on_beacon(&mut self, beacon: &ClockBeacon) {
        if beacon.sample_rate > 0 {
            self.sample_rate_hz = beacon.sample_rate;
        }
        if beacon.wifi_tsf_us > 0 {
            self.tsf_anchor = Some((
                beacon.wifi_tsf_us,
                beacon.master_sample_pos,
                beacon.sample_rate,
            ));
        }
    }

    /// Feed a `ClockPong` received at local monotonic timestamp `rx_rx_time_ns` (`t4`).
    pub fn on_pong(&mut self, pong: &ClockPong, rx_rx_time_ns: u64) {
        if pong.sample_rate == 0 || rx_rx_time_ns < pong.rx_tx_time_ns {
            return;
        }
        let t1 = pong.rx_tx_time_ns as f64;
        let t2 = pong.tx_rx_time_ns as f64;
        let t3 = pong.tx_tx_time_ns as f64;
        let t4 = rx_rx_time_ns as f64;

        let total = t4 - t1;
        let tx_proc = (t3 - t2).max(0.0);
        let rtt_ns = (total - tx_proc).max(0.0);

        // Estimate the local RX time corresponding to TX receive instant `t2`:
        // Assuming symmetric min-RTT propagation delay `d = rtt / 2`, `t2` occurs
        // at `t1 + rtt / 2` on the RX clock.
        let rx_at_t2 = t1 + 0.5 * rtt_ns;
        let sample = RttSample {
            rx_ns: rx_at_t2,
            tx_sample_pos: pong.tx_master_sample_pos_at_t2 as f64,
            rtt_ns,
            sample_rate_hz: pong.sample_rate,
        };

        if self.window.len() >= RTT_WINDOW_LEN {
            self.window.pop_front();
        }
        self.window.push_back(sample);
        self.sample_rate_hz = pong.sample_rate;

        // Pick the minimum-RTT observation in the sliding window to reject
        // asymmetric Wi-Fi queueing bursts; break ties (within 5 us) in favour
        // of the newest sample so clean networks incur zero window lag.
        let mut min_rtt = f64::INFINITY;
        for s in &self.window {
            min_rtt = min_rtt.min(s.rtt_ns);
        }
        let best = *self
            .window
            .iter()
            .rev()
            .find(|s| s.rtt_ns <= min_rtt + 5_000.0)
            .unwrap();

        let rate_per_ns = f64::from(best.sample_rate_hz) * 1e-9;
        if !self.locked {
            self.anchor_rx_ns = best.rx_ns;
            self.anchor_sample = best.tx_sample_pos;
            self.locked = true;
        } else {
            // Project our current model to `best.rx_ns` and gently nudge toward `best`.
            let predicted = self.anchor_sample + (best.rx_ns - self.anchor_rx_ns) * rate_per_ns;
            let err = best.tx_sample_pos - predicted;
            // If step jump is large (> 20 ms, e.g. TX stream restart), snap immediately.
            if err.abs() > f64::from(best.sample_rate_hz) * 0.020 {
                self.anchor_rx_ns = best.rx_ns;
                self.anchor_sample = best.tx_sample_pos;
            } else {
                let updated = predicted + self.smooth_alpha * err;
                self.anchor_rx_ns = best.rx_ns;
                self.anchor_sample = updated;
            }
        }
    }

    /// Predict the TX master audio sample position at local monotonic time `rx_mono_ns`.
    pub fn expected_master_sample(&self, rx_mono_ns: u64) -> Option<f64> {
        if !self.locked || self.sample_rate_hz == 0 {
            return None;
        }
        let dt_ns = rx_mono_ns as f64 - self.anchor_rx_ns;
        Some(self.anchor_sample + dt_ns * f64::from(self.sample_rate_hz) * 1e-9)
    }

    /// Predict TX master sample position directly from a shared Wi-Fi hardware TSF.
    pub fn expected_master_sample_from_tsf(&self, local_tsf_us: u64) -> Option<f64> {
        let (tsf_ref, pos_ref, sr) = self.tsf_anchor?;
        if sr == 0 {
            return None;
        }
        let dt_us = local_tsf_us as i128 - tsf_ref as i128;
        Some(pos_ref as f64 + (dt_us as f64) * f64::from(sr) * 1e-6)
    }

    /// Observed RTT spread (max - min) in microseconds across the current window.
    pub fn jitter_us(&self) -> u16 {
        if self.window.len() < 2 {
            return 0;
        }
        let mut min_rtt = f64::INFINITY;
        let mut max_rtt = 0.0f64;
        for s in &self.window {
            min_rtt = min_rtt.min(s.rtt_ns);
            max_rtt = max_rtt.max(s.rtt_ns);
        }
        ((max_rtt - min_rtt) / 1000.0).round().clamp(0.0, f64::from(u16::MAX)) as u16
    }
}
