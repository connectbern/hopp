//! Fork feature 13: microphone diagnostics (and one fix) for "the other side can't hear me".
//!
//! Watches the raw samples the microphone delivers and logs, a few times in the first seconds
//! and then every 30 s: per-channel level and peak, the level after mixing to mono, and how
//! much of it is exact digital zero. Levels only — never the audio itself.
//!
//! Two verdicts:
//! * **Pure digital silence** for the first 3 s (every sample exactly 0): Windows gives a
//!   desktop app silence when "Let desktop apps access your microphone" is off (or the mic
//!   is switched off in hardware / by a privacy key). Logged as an error and reported once so
//!   the app can tell the user.
//! * **Channels cancel out when mixed**: some laptop microphone arrays deliver two channels
//!   where one is phase-inverted; averaging them to mono leaves almost nothing. When the
//!   loudest channel is clearly audible but the mix is ≥ 20 dB quieter, only that channel is
//!   used from then on.

use std::time::{Duration, Instant};

pub enum Verdict {
    PureSilence,
}

pub struct MicDiag {
    channels: usize,
    rate: u32,
    started: Instant,
    next_report: usize,
    // window accumulators
    sum_sq: Vec<f64>,
    peak: Vec<i32>,
    mix_sum_sq: f64,
    frames: u64,
    zero_frames: u64,
    // since start
    total_frames: u64,
    total_nonzero: u64,
    silence_reported: bool,
    use_channel: Option<usize>,
    decided_mix: bool,
}

/// Seconds after start at which a report is logged; afterwards every 30 s.
const SCHEDULE: [u64; 6] = [1, 2, 3, 5, 10, 20];

pub fn dbfs(rms: f64) -> f64 {
    if rms <= 0.0 {
        -120.0
    } else {
        (20.0 * (rms / 32768.0).log10()).max(-120.0)
    }
}

impl MicDiag {
    pub fn new(channels: usize, rate: u32) -> Self {
        let channels = channels.max(1);
        Self {
            channels,
            rate,
            started: Instant::now(),
            next_report: 0,
            sum_sq: vec![0.0; channels],
            peak: vec![0; channels],
            mix_sum_sq: 0.0,
            frames: 0,
            zero_frames: 0,
            total_frames: 0,
            total_nonzero: 0,
            silence_reported: false,
            use_channel: None,
            decided_mix: false,
        }
    }

    /// The channel to use alone instead of mixing all channels (phase-cancelling arrays).
    pub fn single_channel(&self) -> Option<usize> {
        self.use_channel
    }

    fn due(&self, elapsed: Duration) -> bool {
        let at = if self.next_report < SCHEDULE.len() {
            SCHEDULE[self.next_report]
        } else {
            SCHEDULE[SCHEDULE.len() - 1] + 30 * (self.next_report - SCHEDULE.len() + 1) as u64
        };
        elapsed.as_secs() >= at
    }

    /// Feed one block of interleaved samples. Returns a verdict once, when it is first known.
    pub fn observe(&mut self, interleaved: &[i16]) -> Option<Verdict> {
        self.observe_at(interleaved, self.started.elapsed())
    }

    pub fn observe_at(&mut self, interleaved: &[i16], elapsed: Duration) -> Option<Verdict> {
        let ch = self.channels;
        for frame in interleaved.chunks_exact(ch) {
            let mut mix = 0i64;
            let mut all_zero = true;
            for (c, &s) in frame.iter().enumerate() {
                let v = s as i32;
                self.sum_sq[c] += (v as f64) * (v as f64);
                self.peak[c] = self.peak[c].max(v.abs());
                mix += v as i64;
                if v != 0 {
                    all_zero = false;
                }
            }
            let m = mix as f64 / ch as f64;
            self.mix_sum_sq += m * m;
            self.frames += 1;
            self.total_frames += 1;
            if all_zero {
                self.zero_frames += 1;
            } else {
                self.total_nonzero += 1;
            }
        }
        if !self.due(elapsed) || self.frames == 0 {
            return None;
        }
        self.next_report += 1;
        self.report(elapsed)
    }

    fn report(&mut self, elapsed: Duration) -> Option<Verdict> {
        let n = self.frames as f64;
        let ch_rms: Vec<f64> = self.sum_sq.iter().map(|s| (s / n).sqrt()).collect();
        let mix_rms = (self.mix_sum_sq / n).sqrt();
        let mut per = String::new();
        for (c, r) in ch_rms.iter().enumerate() {
            per.push_str(&format!(
                "ch{} rms {:.1} dBFS peak {:.1} dBFS, ",
                c + 1,
                dbfs(*r),
                dbfs(self.peak[c] as f64)
            ));
        }
        log::info!(
            "mic_diag: {:.0}s raw {}ch@{}Hz: {}mix rms {:.1} dBFS, exact-zero {:.0}%{}",
            elapsed.as_secs_f32(),
            self.channels,
            self.rate,
            per,
            dbfs(mix_rms),
            100.0 * self.zero_frames as f64 / n,
            match self.use_channel {
                Some(c) => format!(" (sending ch{} only)", c + 1),
                None => String::new(),
            }
        );

        let mut verdict = None;
        if !self.silence_reported && elapsed.as_secs() >= 3 && self.total_nonzero == 0 {
            self.silence_reported = true;
            log::error!(
                "mic_diag: the microphone delivers PURE DIGITAL SILENCE (every sample is 0 since the \
                 call started). On Windows this is what a desktop app gets when Settings > Privacy & \
                 security > Microphone > 'Let desktop apps access your microphone' is off, or when the \
                 microphone is switched off (mute key / hardware switch / disabled in Sound settings)."
            );
            verdict = Some(Verdict::PureSilence);
        }

        let loudest = ch_rms
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(i, r)| (i, *r));
        if let Some((idx, rms)) = loudest {
            let loud_db = dbfs(rms);
            if self.channels >= 2 && !self.decided_mix && loud_db > -70.0 {
                self.decided_mix = true;
                if dbfs(mix_rms) < loud_db - 20.0 {
                    self.use_channel = Some(idx);
                    log::warn!(
                        "mic_diag: the {} microphone channels cancel each other out when mixed to mono \
                         (ch{} {:.1} dBFS, mix {:.1} dBFS) - a phase-inverted mic array; sending ch{} \
                         only from now on",
                        self.channels,
                        idx + 1,
                        loud_db,
                        dbfs(mix_rms),
                        idx + 1
                    );
                }
            }
            if self.total_nonzero > 0 && loud_db < -80.0 && elapsed.as_secs() >= 3 {
                log::warn!(
                    "mic_diag: microphone level is extremely low ({loud_db:.1} dBFS): check its \
                     volume in Windows Sound settings"
                );
            }
        }

        for v in self.sum_sq.iter_mut() {
            *v = 0.0;
        }
        for v in self.peak.iter_mut() {
            *v = 0;
        }
        self.mix_sum_sq = 0.0;
        self.frames = 0;
        self.zero_frames = 0;
        verdict
    }
}

/// Takes one channel out of an interleaved block.
pub fn pick_channel(interleaved: &[i16], channels: usize, channel: usize, out: &mut Vec<i16>) {
    out.clear();
    out.extend(interleaved.chunks_exact(channels).map(|f| f[channel]));
}

/// Level of what is actually sent into the call (after echo cancellation and noise filter).
pub struct SentLevel {
    started: Instant,
    next_report: usize,
    before_sq: f64,
    after_sq: f64,
    n: u64,
}

impl Default for SentLevel {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            next_report: 0,
            before_sq: 0.0,
            after_sq: 0.0,
            n: 0,
        }
    }
}

impl SentLevel {
    pub fn before(&mut self, chunk: &[i16]) {
        self.before_sq += chunk.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>();
        self.n += chunk.len() as u64;
    }

    pub fn after(&mut self, chunk: &[i16], muted: bool) {
        self.after_sq += chunk.iter().map(|&s| (s as f64) * (s as f64)).sum::<f64>();
        let elapsed = self.started.elapsed();
        let at = if self.next_report < SCHEDULE.len() {
            SCHEDULE[self.next_report]
        } else {
            SCHEDULE[SCHEDULE.len() - 1] + 30 * (self.next_report - SCHEDULE.len() + 1) as u64
        };
        if elapsed.as_secs() < at || self.n == 0 {
            return;
        }
        self.next_report += 1;
        let n = self.n as f64;
        log::info!(
            "mic_diag: {:.0}s into the call: {:.1} dBFS from the mic, {:.1} dBFS sent after echo \
             cancellation + noise filter{}",
            elapsed.as_secs_f32(),
            dbfs((self.before_sq / n).sqrt()),
            dbfs((self.after_sq / n).sqrt()),
            if muted { " (track MUTED)" } else { "" }
        );
        self.before_sq = 0.0;
        self.after_sq = 0.0;
        self.n = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_pure_silence_once() {
        let mut d = MicDiag::new(2, 48000);
        let block = vec![0i16; 960];
        let mut hits = 0;
        for ms in (0..6000).step_by(10) {
            if d.observe_at(&block, Duration::from_millis(ms)).is_some() {
                hits += 1;
            }
        }
        assert_eq!(hits, 1);
    }

    #[test]
    fn detects_phase_cancel_and_picks_channel() {
        let mut d = MicDiag::new(2, 48000);
        let mut block = Vec::new();
        for i in 0..480 {
            let v = ((i as f64 * 0.3).sin() * 8000.0) as i16;
            block.push(v);
            block.push(-v);
        }
        for ms in (0..1500).step_by(10) {
            d.observe_at(&block, Duration::from_millis(ms));
        }
        assert!(d.single_channel().is_some());
        let mut out = Vec::new();
        pick_channel(&block, 2, 0, &mut out);
        assert_eq!(out.len(), 480);
    }

    #[test]
    fn normal_stereo_keeps_mixing() {
        let mut d = MicDiag::new(2, 48000);
        let mut block = Vec::new();
        for i in 0..480 {
            let v = ((i as f64 * 0.3).sin() * 8000.0) as i16;
            block.push(v);
            block.push(v / 2);
        }
        for ms in (0..1500).step_by(10) {
            assert!(d.observe_at(&block, Duration::from_millis(ms)).is_none());
        }
        assert!(d.single_channel().is_none());
    }
}
