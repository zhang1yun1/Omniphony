//! RX playback synchronisation engine:
//! PTS lock-in scheduling + critically-damped PI phase-locked loop + `audio_rt::DriftResampler`.

use audio_rt::{Design, DriftResampler};

use crate::clock_sync::ClockTracker;
use crate::jitter_buf::PtsJitterBuffer;

/// Maximum fractional sample-rate trim applied by the PI loop (±300 ppm).
const MAX_RATIO_DEVIATION: f64 = 300e-6;
/// Phase error beyond which the RX mutes and re-locks (5 ms).
const REALIGN_THRESHOLD_S: f64 = 0.005;
/// Soft mute/unmute ramp length (5 ms).
const MUTE_RAMP_S: f32 = 0.005;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RxSyncState {
    /// Waiting for `ClockTracker` lock and initial buffered packets.
    Buffering,
    /// Locked to TX Master Clock and tracking phase via PI + ASRC.
    Locked,
}

#[derive(Debug, Clone, Copy)]
pub struct RxSyncConfig {
    pub sample_rate_hz: u32,
    pub max_cycle_frames: usize,
    /// PI loop natural bandwidth in Hz (default 0.35 Hz for fast convergence
    /// with sub-0.1 ms steady-state error).
    pub loop_bandwidth_hz: f64,
    /// Minimum buffered headroom (ms) before locking and starting playback.
    pub min_start_buffer_ms: f64,
}

impl Default for RxSyncConfig {
    fn default() -> Self {
        Self {
            sample_rate_hz: 48_000,
            max_cycle_frames: 2048,
            // Low-bandwidth (0.08 Hz) critically-damped PI loop: rejects real
            // Wi-Fi RTT and OS scheduling jitter without rail-hitting ASRC drift.
            loop_bandwidth_hz: 0.08,
            min_start_buffer_ms: 20.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RxSyncMetrics {
    pub state: u8, // 0=Buffering, 1=Locked
    pub phase_err_us: f64,
    pub drift_ppm: f64,
    pub buffered_samples: f64,
    pub underrun_events: u64,
    pub realign_events: u64,
}

/// Core mono RX synchronisation and resampling engine.
pub struct RxSyncEngine {
    cfg: RxSyncConfig,
    resampler: DriftResampler,
    state: RxSyncState,
    /// Next integer PTS sample to feed into `resampler.input_slot()`.
    feed_cursor_pts: i64,
    /// PI integrator state (fractional rate offset, dimensionless).
    integrator: f64,
    /// Current resampling ratio (source samples per output sample).
    current_ratio: f64,
    /// Clickless output gain ramp (`0.0` = muted, `1.0` = full).
    ramp_gain: f32,
    ramp_step: f32,
    /// External mute flag (from TX `flags::MUTE` or `MuteControl`).
    muted: bool,
    /// Last computed metrics.
    pub metrics: RxSyncMetrics,
}

impl RxSyncEngine {
    pub fn new(cfg: RxSyncConfig) -> Self {
        let design = Design::for_rates(cfg.sample_rate_hz, cfg.sample_rate_hz);
        let max_step = 1.0 + MAX_RATIO_DEVIATION + 1e-4;
        let mut resampler = DriftResampler::new(1, &design, cfg.max_cycle_frames.max(64), max_step);
        resampler.reset(0);
        resampler.set_ratio(1.0);
        let ramp_samples = (MUTE_RAMP_S * cfg.sample_rate_hz as f32).max(1.0);
        Self {
            cfg,
            resampler,
            state: RxSyncState::Buffering,
            feed_cursor_pts: 0,
            integrator: 0.0,
            current_ratio: 1.0,
            ramp_gain: 0.0,
            ramp_step: 1.0 / ramp_samples,
            muted: false,
            metrics: RxSyncMetrics::default(),
        }
    }

    pub fn state(&self) -> RxSyncState {
        self.state
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    pub fn reset(&mut self) {
        self.state = RxSyncState::Buffering;
        self.integrator = 0.0;
        self.current_ratio = 1.0;
        self.ramp_gain = 0.0;
        self.resampler.reset(0);
        self.resampler.set_ratio(1.0);
    }

    /// Render `out.len()` mono samples for one local DAC/playback cycle whose
    /// first output sample will be heard at local monotonic time `playout_mono_ns`.
    pub fn process_cycle(
        &mut self,
        playout_mono_ns: u64,
        clock: &ClockTracker,
        jitter: &mut PtsJitterBuffer,
        out: &mut [f32],
    ) {
        let frames = out.len().min(self.cfg.max_cycle_frames);
        if frames == 0 {
            return;
        }
        let out = &mut out[..frames];
        let fs = f64::from(self.cfg.sample_rate_hz);
        let lookahead = self.resampler.lookahead_frames() as f64;

        let Some(target_pts) = clock.expected_master_sample(playout_mono_ns) else {
            self.enter_buffering(out);
            return;
        };

        let buffered = jitter.buffered_ahead(target_pts);
        self.metrics.buffered_samples = buffered;

        if self.state == RxSyncState::Buffering {
            let min_buf = (self.cfg.min_start_buffer_ms * fs / 1000.0).max(lookahead + frames as f64);
            // Wait until the jitter buffer holds both the exact target sample and enough lookahead.
            let target_int = target_pts.round() as i64;
            if target_int >= 0
                && buffered >= min_buf
                && jitter.has_sample(target_int as u64)
            {
                // Anchor the resampler so its played position starts at `target_int`,
                // and prime its history window `[target_int - lookahead .. target_int + lookahead]`
                // cleanly on the first render.
                self.resampler.reset(target_int);
                self.resampler.set_ratio(1.0);
                // DriftResampler expects `input_slot()` on the next call to feed samples
                // starting at `target_int` (its reset origin). We shift our feed cursor
                // accordingly by accounting for its internal lookahead.
                self.feed_cursor_pts = target_int;
                self.integrator = 0.0;
                self.current_ratio = 1.0;
                self.state = RxSyncState::Locked;
                self.metrics.state = 1;
            } else {
                self.enter_buffering(out);
                return;
            }
        }

        // Phase error: positive means local playback is AHEAD of TX master clock.
        let played_pts = self.resampler.position().as_f64();
        let phase_err_samples = played_pts - target_pts;
        let phase_err_s = phase_err_samples / fs;
        self.metrics.phase_err_us = phase_err_s * 1e6;

        // Hard relock if phase error exceeds threshold (e.g. seek / discontinuity / long dropout).
        if phase_err_s.abs() > REALIGN_THRESHOLD_S {
            self.metrics.realign_events += 1;
            self.state = RxSyncState::Buffering;
            self.metrics.state = 0;
            self.enter_buffering(out);
            return;
        }

        // Critically-damped PI loop (`zeta = 0.707`, natural frequency `omega = 2*pi*bw`):
        // If `phase_err > 0` (too fast / ahead), we want `ratio < 1.0` (slow down).
        let dt_s = frames as f64 / fs;
        let omega = std::f64::consts::TAU * self.cfg.loop_bandwidth_hz;
        let zeta = std::f64::consts::FRAC_1_SQRT_2;
        let kp = 2.0 * zeta * omega;
        let ki = omega * omega;

        // Clamp integrator to prevent windup during transient jitter.
        self.integrator = (self.integrator - ki * phase_err_s * dt_s)
            .clamp(-MAX_RATIO_DEVIATION, MAX_RATIO_DEVIATION);
        let correction = (-kp * phase_err_s + self.integrator)
            .clamp(-MAX_RATIO_DEVIATION, MAX_RATIO_DEVIATION);
        self.current_ratio = 1.0 + correction;
        self.metrics.drift_ppm = correction * 1e6;

        // Pull exact required source samples from the PTS jitter buffer into resampler.
        let needed = self.resampler.prepare(frames, self.current_ratio);
        let read_stats = jitter.read_contiguous(self.feed_cursor_pts, self.resampler.input_slot());
        self.feed_cursor_pts += needed as i64;
        if read_stats.missing_samples > 0 {
            self.metrics.underrun_events += 1;
        }
        self.resampler.render(out);

        // Apply clickless mute/unmute ramp.
        for s in out.iter_mut() {
            if self.muted {
                self.ramp_gain = (self.ramp_gain - self.ramp_step).max(0.0);
            } else {
                self.ramp_gain = (self.ramp_gain + self.ramp_step).min(1.0);
            }
            *s *= self.ramp_gain;
        }
    }

    fn enter_buffering(&mut self, out: &mut [f32]) {
        self.state = RxSyncState::Buffering;
        self.metrics.state = 0;
        for s in out.iter_mut() {
            self.ramp_gain = (self.ramp_gain - self.ramp_step).max(0.0);
            *s = 0.0;
        }
    }
}
