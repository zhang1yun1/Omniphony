//! PTS-indexed circular jitter buffer for a single mono RX audio stream.
//!
//! Each sample slot stores both the `f32` value and the exact absolute `u64`
//! PTS tag that wrote it, so out-of-order packets, duplicate packets, and
//! unrecovered packet gaps are handled cleanly with zero allocation.

/// Default jitter buffer capacity (~341 ms at 48 kHz, power of two for bitmasking).
pub const DEFAULT_JITTER_CAPACITY: usize = 16_384;

/// Sentinel tag meaning "slot has never been written".
const EMPTY_TAG: u64 = u64::MAX;

#[derive(Debug, Clone, Copy, Default)]
pub struct ReadStats {
    pub valid_samples: usize,
    pub missing_samples: usize,
}

/// Sample-accurate PTS-indexed jitter buffer.
pub struct PtsJitterBuffer {
    samples: Vec<f32>,
    tags: Vec<u64>,
    mask: usize,
    highest_pts: Option<u64>,
    last_good_sample: f32,
}

impl PtsJitterBuffer {
    /// Allocate a power-of-two capacity buffer (rounded up if needed).
    pub fn new(min_capacity: usize) -> Self {
        let cap = min_capacity.max(1024).next_power_of_two();
        Self {
            samples: vec![0.0; cap],
            tags: vec![EMPTY_TAG; cap],
            mask: cap - 1,
            highest_pts: None,
            last_good_sample: 0.0,
        }
    }

    pub fn capacity(&self) -> usize {
        self.samples.len()
    }

    pub fn clear(&mut self) {
        self.samples.fill(0.0);
        self.tags.fill(EMPTY_TAG);
        self.highest_pts = None;
        self.last_good_sample = 0.0;
    }

    /// Write a decoded packet starting at absolute `pts_samples`.
    pub fn write_packet(&mut self, pts_samples: u64, pcm: &[f32]) {
        if pcm.is_empty() {
            return;
        }
        let end_pts = pts_samples.wrapping_add(pcm.len() as u64);
        // If a massive jump (> capacity) occurs, clear stale tags first.
        if let Some(hi) = self.highest_pts
            && pts_samples > hi + self.capacity() as u64
        {
            self.clear();
        }
        for (i, &s) in pcm.iter().enumerate() {
            let pts = pts_samples.wrapping_add(i as u64);
            let idx = (pts as usize) & self.mask;
            self.samples[idx] = s;
            self.tags[idx] = pts;
        }
        self.highest_pts = Some(match self.highest_pts {
            Some(hi) => hi.max(end_pts),
            None => end_pts,
        });
    }

    /// Highest written exclusive PTS end (`None` when empty).
    pub fn highest_pts_end(&self) -> Option<u64> {
        self.highest_pts
    }

    /// Samples currently buffered ahead of `play_pts`.
    pub fn buffered_ahead(&self, play_pts: f64) -> f64 {
        match self.highest_pts {
            Some(hi) => (hi as f64 - play_pts).max(0.0),
            None => 0.0,
        }
    }

    /// True if the exact sample at `pts` is present in the buffer.
    pub fn has_sample(&self, pts: u64) -> bool {
        let idx = (pts as usize) & self.mask;
        self.tags[idx] == pts
    }

    /// Read `dst.len()` contiguous samples starting at `start_pts`.
    ///
    /// Missing samples (unrecovered packet loss) are concealed by gentle
    /// exponential decay from the last valid sample to avoid hard step clicks.
    pub fn read_contiguous(&mut self, start_pts: i64, dst: &mut [f32]) -> ReadStats {
        let mut stats = ReadStats::default();
        for (i, out) in dst.iter_mut().enumerate() {
            let p = start_pts + i as i64;
            if p < 0 {
                *out = 0.0;
                stats.missing_samples += 1;
                continue;
            }
            let pts = p as u64;
            let idx = (pts as usize) & self.mask;
            if self.tags[idx] == pts {
                let s = self.samples[idx];
                *out = s;
                self.last_good_sample = s;
                stats.valid_samples += 1;
            } else {
                // Simple clickless PLC: smooth decay toward zero.
                self.last_good_sample *= 0.96;
                *out = self.last_good_sample;
                stats.missing_samples += 1;
            }
        }
        stats
    }
}
