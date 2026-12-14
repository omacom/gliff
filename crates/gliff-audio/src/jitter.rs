//! Pure-Rust adaptive audio jitter buffer with smooth fade in/out, burst
//! trimming, and gentle PipeWire playback-rate drift control.

use std::collections::VecDeque;

use crate::{CHANNELS, FRAME_SAMPLES};

/// Minimum target buffered depth: 20 ms (2 x 10 ms Opus frames). Keeps lip-sync
/// tight on LAN / clean Wi-Fi without delaying video or desktop input.
pub const MIN_TARGET_FRAMES: usize = (FRAME_SAMPLES as usize) * 2;
/// Maximum adaptive target depth on jittery links: 40 ms (4 x 10 ms frames).
pub const MAX_TARGET_FRAMES: usize = (FRAME_SAMPLES as usize) * 4;
/// Default lag ceiling: 80 ms (8 x 10 ms frames). Bursts past the active
/// ceiling trim back to the active target with a short crossfade so lag never
/// accumulates. Scales up automatically if PipeWire forces a larger quantum.
pub const MAX_FRAMES: usize = (FRAME_SAMPLES as usize) * 8;
/// Cap on how large a PipeWire pull request can grow the buffer ceiling (170 ms
/// quantum) so an aberrant request cannot allocate unbounded memory.
const MAX_PULL_FRAMES: usize = 8192;
/// 5 ms fade ramp (240 frames at 48 kHz) to prevent clicks on start/underrun/trim.
const FADE_FRAMES: usize = 240;
/// Maximum consecutive missing packets to conceal with Opus PLC (30 ms).
pub const MAX_PLC_FRAMES: u32 = 3;
/// Pause the local PipeWire stream after 500 ms (24 000 frames) of idle silence.
const IDLE_PAUSE_FRAMES: usize = 24_000;
/// Relax adaptive target back down by one frame after 10 s of clean playback.
const RELAX_CLEAN_FRAMES: usize = 480_000;
/// Shrink remembered large PipeWire pull block size once smaller blocks remain
/// stable for 2 s (96 000 frames at 48 kHz).
const PULL_SHRINK_WINDOW_FRAMES: usize = 96_000;
/// Smoothed fill error threshold (±5 ms) before nudging `SPA_PROP_rate`.
const DRIFT_DEADBAND_FRAMES: f32 = 240.0;
/// Hysteresis return threshold (±2 ms) to return rate to 1.0 without flapping.
const DRIFT_RELEASE_FRAMES: f32 = 96.0;
/// ±0.2% rate adjustment (inaudible, absorbs up to 2000 ppm crystal skew).
const RATE_STEP: f32 = 0.002;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    Prebuffering,
    Playing,
    Draining,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PullOutcome {
    /// Whether the PipeWire playback stream should remain active.
    pub keep_active: bool,
    /// When `Some(r)`, update PipeWire `SPA_PROP_rate` to `r`.
    pub rate: Option<f32>,
}

pub struct JitterBuffer {
    /// Interleaved stereo `f32` samples (`CHANNELS` floats per frame).
    samples: VecDeque<f32>,
    state: State,
    /// Largest playback pull block seen from PipeWire (at least one Opus frame),
    /// so forced large graph quanta (e.g. 4096 samples) never starve or trim.
    /// Shrinks back once smaller requests remain stable for `PULL_SHRINK_WINDOW_FRAMES`.
    pull_frames: usize,
    shrink_max_pull: usize,
    shrink_frames: usize,
    target_frames: usize,
    clean_frames: usize,
    fade_in_pos: usize,
    idle_frames: usize,
    fill_ewma: f32,
    current_rate: f32,
    last_seq: Option<u32>,
}

impl Default for JitterBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl JitterBuffer {
    pub fn new() -> Self {
        Self {
            samples: VecDeque::with_capacity(MAX_FRAMES * CHANNELS as usize),
            state: State::Idle,
            pull_frames: FRAME_SAMPLES as usize,
            shrink_max_pull: 0,
            shrink_frames: 0,
            target_frames: MIN_TARGET_FRAMES,
            clean_frames: 0,
            fade_in_pos: 0,
            idle_frames: 0,
            fill_ewma: MIN_TARGET_FRAMES as f32,
            current_rate: 1.0,
            last_seq: None,
        }
    }

    fn min_target_frames(&self) -> usize {
        MIN_TARGET_FRAMES.max(self.pull_frames + FRAME_SAMPLES as usize)
    }

    fn max_target_frames(&self) -> usize {
        MAX_TARGET_FRAMES.max(self.min_target_frames() + (FRAME_SAMPLES as usize) * 2)
    }

    pub fn max_frames(&self) -> usize {
        MAX_FRAMES.max(self.max_target_frames() + self.pull_frames + (FRAME_SAMPLES as usize) * 2)
    }

    pub fn buffered_frames(&self) -> usize {
        self.samples.len() / CHANNELS as usize
    }

    pub fn target_frames(&self) -> usize {
        self.target_frames
    }

    pub fn is_idle(&self) -> bool {
        self.state == State::Idle
    }

    /// How many missing frames precede `seq` (capped at `MAX_PLC_FRAMES`), or
    /// `None` if this packet is out-of-order / duplicate and should be ignored.
    pub fn missing_before(&self, seq: u32) -> Option<u32> {
        let Some(prev) = self.last_seq else {
            return Some(0);
        };
        let diff = seq.wrapping_sub(prev);
        if diff == 0 || diff > 0x8000_0000 {
            return None;
        }
        Some((diff - 1).min(MAX_PLC_FRAMES))
    }

    /// Push decoded interleaved stereo PCM for packet `seq`. Returns `true` if
    /// the caller should activate the PipeWire playback stream.
    pub fn push_pcm(&mut self, seq: u32, pcm: &[f32]) -> bool {
        self.last_seq = Some(seq);
        self.idle_frames = 0;
        self.samples.extend(pcm.iter().copied());

        if self.buffered_frames() > self.max_frames() {
            self.trim_to_target();
        }

        let activate = match self.state {
            State::Idle => {
                self.state = State::Prebuffering;
                self.fade_in_pos = 0;
                self.fill_ewma = self.target_frames as f32;
                true
            }
            State::Draining => {
                self.state = State::Playing;
                false
            }
            State::Prebuffering | State::Playing => false,
        };
        if self.state == State::Prebuffering && self.buffered_frames() >= self.target_frames {
            self.state = State::Playing;
        }
        activate
    }

    /// Push PLC samples synthesized for a missing packet (does not advance `last_seq`).
    pub fn push_plc(&mut self, pcm: &[f32]) {
        if self.state == State::Playing || self.state == State::Prebuffering {
            self.samples.extend(pcm.iter().copied());
            if self.buffered_frames() > self.max_frames() {
                self.trim_to_target();
            }
        }
    }

    /// Explicit end-of-activity (`data_len == 0`): drain remaining audio cleanly
    /// instead of treating the gap as packet loss.
    pub fn push_silence(&mut self, seq: u32) {
        self.last_seq = Some(seq);
        if self.state != State::Idle {
            self.state = State::Draining;
        }
    }

    /// Clear all buffered audio (e.g. on stream reconfigure or mute).
    pub fn clear(&mut self) {
        self.samples.clear();
        self.state = State::Idle;
        self.pull_frames = FRAME_SAMPLES as usize;
        self.shrink_max_pull = 0;
        self.shrink_frames = 0;
        self.target_frames = MIN_TARGET_FRAMES;
        self.clean_frames = 0;
        self.fade_in_pos = 0;
        self.idle_frames = 0;
        self.fill_ewma = MIN_TARGET_FRAMES as f32;
        self.last_seq = None;
    }

    fn observe_pull_size(&mut self, n_frames: usize) {
        if n_frames == 0 {
            return;
        }
        let observed = n_frames.clamp(FRAME_SAMPLES as usize, MAX_PULL_FRAMES);
        if observed >= self.pull_frames {
            if observed > self.pull_frames {
                self.pull_frames = observed;
                let floor = self.min_target_frames();
                if self.target_frames < floor {
                    self.target_frames = floor;
                    self.fill_ewma = floor as f32;
                }
            }
            self.shrink_max_pull = 0;
            self.shrink_frames = 0;
            return;
        }
        self.shrink_max_pull = self.shrink_max_pull.max(observed);
        self.shrink_frames = self.shrink_frames.saturating_add(n_frames);
        if self.shrink_frames >= PULL_SHRINK_WINDOW_FRAMES {
            let old_min = self.min_target_frames();
            self.pull_frames = self.shrink_max_pull;
            self.shrink_max_pull = 0;
            self.shrink_frames = 0;
            let new_min = self.min_target_frames();
            let drop = old_min.saturating_sub(new_min);
            self.target_frames = self.target_frames.saturating_sub(drop).max(new_min);
            if self.buffered_frames() > self.max_frames() {
                self.trim_to_target();
            }
            self.fill_ewma = self
                .fill_ewma
                .min(self.buffered_frames().max(self.target_frames) as f32);
        }
    }

    /// Pull `n_frames` stereo frames into `out` (`out.len() == n_frames * CHANNELS`).
    pub fn pull(&mut self, out: &mut [f32]) -> PullOutcome {
        let ch = CHANNELS as usize;
        let n_frames = out.len() / ch;
        out.fill(0.0);

        self.observe_pull_size(n_frames);

        match self.state {
            State::Idle => {
                return PullOutcome {
                    keep_active: false,
                    rate: self.reset_rate(),
                };
            }
            State::Prebuffering => {
                if self.buffered_frames() < self.target_frames {
                    self.idle_frames += n_frames;
                    if self.idle_frames >= IDLE_PAUSE_FRAMES {
                        self.state = State::Idle;
                        return PullOutcome {
                            keep_active: false,
                            rate: self.reset_rate(),
                        };
                    }
                    return PullOutcome {
                        keep_active: true,
                        rate: None,
                    };
                }
                self.state = State::Playing;
                self.fade_in_pos = 0;
            }
            State::Playing | State::Draining => {}
        }

        let avail = self.buffered_frames();
        let take = avail.min(n_frames);
        for sample in out.iter_mut().take(take * ch) {
            *sample = self.samples.pop_front().unwrap_or(0.0);
        }

        // Smooth fade-in on stream start or recovery from underrun.
        if self.fade_in_pos < FADE_FRAMES && take > 0 {
            for f in 0..take {
                if self.fade_in_pos >= FADE_FRAMES {
                    break;
                }
                let gain = self.fade_in_pos as f32 / FADE_FRAMES as f32;
                for c in 0..ch {
                    out[f * ch + c] *= gain;
                }
                self.fade_in_pos += 1;
            }
        }

        // Smooth fade-out if we ran dry mid-pull to avoid a hard step/click.
        if take < n_frames {
            if take > 0 {
                let ramp = take.min(FADE_FRAMES);
                let start = take - ramp;
                for i in 0..ramp {
                    let gain = 1.0 - (i + 1) as f32 / ramp as f32;
                    for c in 0..ch {
                        out[(start + i) * ch + c] *= gain;
                    }
                }
            }
            if self.state == State::Draining {
                self.idle_frames += n_frames - take;
                if self.idle_frames >= IDLE_PAUSE_FRAMES {
                    self.state = State::Idle;
                    self.last_seq = None;
                    return PullOutcome {
                        keep_active: false,
                        rate: self.reset_rate(),
                    };
                }
                return PullOutcome {
                    keep_active: true,
                    rate: self.reset_rate(),
                };
            }
            // Underrun while active: adapt target up by 10 ms (capped at
            // `max_target_frames`) so jittery links stabilize without staying
            // permanently high.
            self.target_frames =
                (self.target_frames + FRAME_SAMPLES as usize).min(self.max_target_frames());
            self.clean_frames = 0;
            self.state = State::Prebuffering;
            self.fade_in_pos = 0;
            self.idle_frames = n_frames - take;
            return PullOutcome {
                keep_active: true,
                rate: self.reset_rate(),
            };
        }

        if self.state == State::Draining && self.buffered_frames() == 0 {
            self.idle_frames = 0;
            return PullOutcome {
                keep_active: true,
                rate: self.reset_rate(),
            };
        }

        // Relax adaptive target back toward `min_target_frames` once playback stays clean.
        let min_target = self.min_target_frames();
        if self.target_frames > min_target {
            self.clean_frames += n_frames;
            if self.clean_frames >= RELAX_CLEAN_FRAMES {
                self.target_frames = self
                    .target_frames
                    .saturating_sub(FRAME_SAMPLES as usize)
                    .max(min_target);
                self.clean_frames = 0;
            }
        }

        // Update EWMA fill depth and compute gentle clock-drift correction.
        let fill = self.buffered_frames() as f32;
        self.fill_ewma = 0.96 * self.fill_ewma + 0.04 * fill;
        let rate = self.update_rate();
        PullOutcome {
            keep_active: true,
            rate,
        }
    }

    fn trim_to_target(&mut self) {
        let ch = CHANNELS as usize;
        let drop_frames = self.buffered_frames().saturating_sub(self.target_frames);
        if drop_frames == 0 {
            return;
        }
        // Keep a short tail of the dropped region to crossfade into the target
        // splice point, avoiding an audible discontinuity.
        let xfade = FADE_FRAMES.min(drop_frames).min(self.target_frames);
        let skip = (drop_frames - xfade) * ch;
        self.samples.drain(..skip);
        let mut tail = [0.0f32; FADE_FRAMES * CHANNELS as usize];
        for slot in tail.iter_mut().take(xfade * ch) {
            *slot = self.samples.pop_front().unwrap_or(0.0);
        }
        for f in 0..xfade {
            let t = f as f32 / xfade as f32;
            for c in 0..ch {
                let idx = f * ch + c;
                if let Some(dst) = self.samples.get_mut(idx) {
                    *dst = tail[idx] * (1.0 - t) + *dst * t;
                }
            }
        }
    }

    fn update_rate(&mut self) -> Option<f32> {
        let err = self.fill_ewma - self.target_frames as f32;
        let next = if err > DRIFT_DEADBAND_FRAMES {
            1.0 + RATE_STEP
        } else if err < -DRIFT_DEADBAND_FRAMES {
            1.0 - RATE_STEP
        } else if err.abs() < DRIFT_RELEASE_FRAMES {
            1.0
        } else {
            self.current_rate
        };
        if (next - self.current_rate).abs() > f32::EPSILON {
            self.current_rate = next;
            Some(next)
        } else {
            None
        }
    }

    fn reset_rate(&mut self) -> Option<f32> {
        if (self.current_rate - 1.0).abs() > f32::EPSILON {
            self.current_rate = 1.0;
            Some(1.0)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(val: f32) -> Vec<f32> {
        vec![val; FRAME_SAMPLES as usize * CHANNELS as usize]
    }

    #[test]
    fn prebuffers_then_plays_with_smooth_fade_in() {
        let mut jb = JitterBuffer::new();
        let mut out = frame(0.0);

        assert!(!jb.pull(&mut out).keep_active);

        assert!(jb.push_pcm(1, &frame(1.0)));
        assert!(jb.pull(&mut out).keep_active);
        assert!(out.iter().all(|&s| s == 0.0));

        assert!(!jb.push_pcm(2, &frame(1.0)));
        assert!(jb.pull(&mut out).keep_active);
        assert_eq!(out[0], 0.0);
        assert!((out[out.len() - 1] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn explicit_silence_drains_cleanly_then_pauses() {
        let mut jb = JitterBuffer::new();
        jb.push_pcm(1, &frame(0.5));
        jb.push_pcm(2, &frame(0.5));
        jb.push_silence(3);

        let mut out = frame(0.0);
        assert!(jb.pull(&mut out).keep_active);
        assert!(jb.pull(&mut out).keep_active);

        let mut paused = false;
        for _ in 0..80 {
            if !jb.pull(&mut out).keep_active {
                paused = true;
                break;
            }
        }
        assert!(paused);
        assert!(jb.is_idle());
    }

    #[test]
    fn burst_overflow_trims_to_target_depth() {
        let mut jb = JitterBuffer::new();
        for seq in 1..=9 {
            jb.push_pcm(seq, &frame(0.25));
        }
        assert_eq!(jb.buffered_frames(), MIN_TARGET_FRAMES);
        for seq in 10..=15 {
            jb.push_pcm(seq, &frame(0.25));
            assert!(jb.buffered_frames() <= MAX_FRAMES);
        }
    }

    #[test]
    fn underrun_adapts_target_up_within_ceiling() {
        let mut jb = JitterBuffer::new();
        let mut out = frame(0.0);
        assert_eq!(jb.target_frames(), MIN_TARGET_FRAMES);
        jb.push_pcm(1, &frame(0.5));
        jb.push_pcm(2, &frame(0.5));
        jb.pull(&mut out);
        jb.pull(&mut out);
        // Pulling with an empty buffer triggers an underrun and raises target.
        jb.pull(&mut out);
        assert_eq!(
            jb.target_frames(),
            MIN_TARGET_FRAMES + FRAME_SAMPLES as usize
        );
    }

    #[test]
    fn detects_seq_gaps_and_caps_plc() {
        let mut jb = JitterBuffer::new();
        assert_eq!(jb.missing_before(10), Some(0));
        jb.push_pcm(10, &frame(0.1));
        assert_eq!(jb.missing_before(10), None);
        assert_eq!(jb.missing_before(9), None);
        assert_eq!(jb.missing_before(11), Some(0));
        assert_eq!(jb.missing_before(13), Some(2));
        assert_eq!(jb.missing_before(50), Some(MAX_PLC_FRAMES));
    }

    #[test]
    fn sustained_high_fill_nudges_playback_rate_up() {
        let mut jb = JitterBuffer::new();
        for seq in 1..=5 {
            jb.push_pcm(seq, &frame(0.1));
        }
        let mut out = frame(0.0);
        let mut saw_speedup = false;
        for seq in 6..=80 {
            jb.push_pcm(seq, &frame(0.1));
            let res = jb.pull(&mut out);
            if let Some(r) = res.rate {
                if r > 1.0 {
                    saw_speedup = true;
                    break;
                }
            }
        }
        assert!(saw_speedup);
    }

    #[test]
    fn large_pipewire_quantum_expands_ceiling_without_gaps() {
        let mut jb = JitterBuffer::new();
        let mut big = vec![0.0f32; 4096 * CHANNELS as usize];

        // First packet activates, first pull reveals PipeWire's 4096-sample quantum.
        jb.push_pcm(1, &frame(0.5));
        jb.pull(&mut big);
        assert!(jb.target_frames() >= 4096);
        assert!(jb.max_frames() > 4096 * 2);

        // Fill enough 10 ms frames to satisfy a full 4096-sample pull cleanly.
        for seq in 2..=11u32 {
            jb.push_pcm(seq, &frame(0.5));
        }
        assert!(jb.buffered_frames() >= 4096);
        jb.pull(&mut big);
        // After the 5 ms fade-in, the rest of the 4096-sample block is full signal (no silence gap).
        assert!((big[big.len() - 1] - 0.5).abs() < 1e-6);

        // Once PipeWire switches back to 480-sample pulls and stays stable for
        // PULL_SHRINK_WINDOW_FRAMES, the remembered block size and target return to 20 ms.
        let mut small = frame(0.0);
        let pulls = (PULL_SHRINK_WINDOW_FRAMES / FRAME_SAMPLES as usize) as u32;
        for seq in 12..(12 + pulls) {
            jb.push_pcm(seq, &frame(0.5));
            jb.pull(&mut small);
            if seq == 12 + pulls / 2 {
                assert!(jb.target_frames() >= 4096);
            }
        }
        assert_eq!(jb.target_frames(), MIN_TARGET_FRAMES);
        assert_eq!(jb.max_frames(), MAX_FRAMES);
        assert!((small[small.len() - 1] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn clear_resets_remembered_large_pull_size() {
        let mut jb = JitterBuffer::new();
        let mut big = vec![0.0f32; 4096 * CHANNELS as usize];
        jb.push_pcm(1, &frame(0.5));
        jb.pull(&mut big);
        assert!(jb.target_frames() > MIN_TARGET_FRAMES);

        jb.clear();
        assert_eq!(jb.target_frames(), MIN_TARGET_FRAMES);
        assert_eq!(jb.max_frames(), MAX_FRAMES);
    }
}
