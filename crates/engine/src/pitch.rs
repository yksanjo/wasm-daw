//! Offline pitch correction ("auto-tune") for recorded takes.
//!
//! This never runs on the audio thread. Live pitch correction can't have
//! zero latency, because detecting a pitch needs a couple of periods of
//! audio (20–40 ms for voice). Correcting the finished take instead costs
//! nothing at playback, and the whole take is visible, so there's less warble.
//!
//! 1. **Detect** ([`detect_pitch`]): YIN on a decimated (~12 kHz) copy, one
//!    estimate per [`HOP`] frames, with an energy gate and short-run cleanup.
//! 2. **Target**: snap each estimate to the nearest note in the scale, scale
//!    by `amount`, smooth over `retune_ms` (0 = hard, robotic snap).
//! 3. **Shift** ([`correct_pitch`]): TD-PSOLA. Hann grains two periods long
//!    are cut at pitch marks and overlap-added at the corrected spacing.
//!    Duration is unchanged and output is normalised by the window sum, so
//!    with no correction the output equals the input.

use crate::biquad::{Coeffs, State};

/// Analysis hop in frames (~5 ms at 48 kHz).
pub const HOP: usize = 256;

/// Rate the detector runs at (decimated from the input).
const DETECT_RATE: f32 = 12_000.0;
/// YIN aperiodicity threshold.
const YIN_THRESHOLD: f32 = 0.15;
/// Frames quieter than this (RMS) are treated as unvoiced.
const GATE_DB: f32 = -50.0;
/// Voiced runs shorter than this many hops are dropped as glitches.
const MIN_VOICED_HOPS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scale {
    Chromatic,
    Major,
    Minor,
}

impl Scale {
    pub fn from_index(i: u8) -> Self {
        match i {
            1 => Scale::Major,
            2 => Scale::Minor,
            _ => Scale::Chromatic,
        }
    }
}

/// 12-bit pitch-class mask (bit 0 = C) for `root` (0 = C … 11 = B).
pub fn scale_mask(root: u8, scale: Scale) -> u16 {
    let steps: &[u8] = match scale {
        Scale::Chromatic => return 0xFFF,
        Scale::Major => &[0, 2, 4, 5, 7, 9, 11],
        Scale::Minor => &[0, 2, 3, 5, 7, 8, 10],
    };
    steps.iter().fold(0, |m, s| m | 1 << ((root % 12 + s) % 12))
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PitchSettings {
    /// Allowed pitch classes (see [`scale_mask`]).
    pub scale_mask: u16,
    /// 0 = no correction, 1 = all the way to the note.
    pub amount: f32,
    /// Time to glide to a new note; 0 = instant (hard tune).
    pub retune_ms: f32,
    pub min_hz: f32,
    pub max_hz: f32,
}

impl Default for PitchSettings {
    fn default() -> Self {
        Self { scale_mask: 0xFFF, amount: 1.0, retune_ms: 20.0, min_hz: 60.0, max_hz: 1000.0 }
    }
}

/// Pitch estimate per hop: `f0[k]` is the frequency around frame `k * hop`,
/// or 0 where unvoiced.
#[derive(Clone, Debug, PartialEq)]
pub struct PitchTrack {
    pub hop: usize,
    pub f0: Vec<f32>,
}

impl PitchTrack {
    fn at(&self, frame: usize) -> f32 {
        let k = (frame + self.hop / 2) / self.hop;
        self.f0.get(k.min(self.f0.len().saturating_sub(1))).copied().unwrap_or(0.0)
    }
}

/// Detect the pitch of a mono signal.
pub fn detect_pitch(x: &[f32], sample_rate: f32, min_hz: f32, max_hz: f32) -> PitchTrack {
    let hops = x.len().div_ceil(HOP);
    let mut f0 = vec![0.0f32; hops];

    // Decimate: two cascaded low-passes, then keep every d-th sample.
    let d = ((sample_rate / DETECT_RATE).round() as usize).max(1);
    let dsr = sample_rate / d as f32;
    let lp = Coeffs::lowpass(sample_rate, 0.4 * dsr, core::f32::consts::FRAC_1_SQRT_2);
    let (mut s1, mut s2) = (State::default(), State::default());
    let mut xd = Vec::with_capacity(x.len() / d + 1);
    let mut buf = [0.0f32; 1024];
    for (c, chunk) in x.chunks(buf.len()).enumerate() {
        let b = &mut buf[..chunk.len()];
        b.copy_from_slice(chunk);
        s1.process(&lp, b);
        s2.process(&lp, b);
        // Keep samples whose absolute index is a multiple of d.
        let offset = c * 1024;
        let mut i = (d - offset % d) % d;
        while i < b.len() {
            xd.push(b[i]);
            i += d;
        }
    }

    let tau_min = ((dsr / max_hz).floor() as usize).max(2);
    let tau_max = (dsr / min_hz).ceil() as usize;
    let w = ((0.025 * dsr) as usize).max(tau_max); // integration window
    let span = w + tau_max;
    let gate = 10f32.powf(GATE_DB / 20.0);
    let mut diff = vec![0.0f32; tau_max + 2];
    let mut raw = vec![0.0f32; tau_max + 2];

    for (k, out) in f0.iter_mut().enumerate() {
        let centre = (k * HOP) / d;
        let Some(start) = centre.checked_sub(span / 2) else { continue };
        let Some(frame) = xd.get(start..start + span) else { continue };

        let energy: f32 = frame[..w].iter().map(|s| s * s).sum();
        if (energy / w as f32).sqrt() < gate {
            continue;
        }

        // Difference function, then cumulative-mean normalisation.
        let a = &frame[..w];
        for (tau, slot) in diff.iter_mut().enumerate().take(tau_max + 1).skip(1) {
            let b = &frame[tau..tau + w];
            *slot = sum_sq_diff(a, b);
        }
        raw.copy_from_slice(&diff);
        diff[0] = 1.0;
        let mut running = 0.0f32;
        for (tau, slot) in diff.iter_mut().enumerate().take(tau_max + 1).skip(1) {
            running += *slot;
            *slot = if running > 0.0 { *slot * tau as f32 / running } else { 1.0 };
        }

        // First dip under the threshold, then down to its local minimum.
        let Some(mut tau) = (tau_min..=tau_max).find(|&t| diff[t] < YIN_THRESHOLD) else {
            continue;
        };
        while tau < tau_max && diff[tau + 1] < diff[tau] {
            tau += 1;
        }
        // Parabolic interpolation for sub-sample accuracy, on the raw
        // difference (the normalised curve is skewed and biases sharp).
        let offset = if tau > 1 && tau < tau_max {
            let (p, q, r) = (raw[tau - 1], raw[tau], raw[tau + 1]);
            let den = p - 2.0 * q + r;
            if den.abs() > 1e-12 { (0.5 * (p - r) / den).clamp(-1.0, 1.0) } else { 0.0 }
        } else {
            0.0
        };
        *out = dsr / (tau as f32 + offset);
    }

    // Drop very short voiced runs (usually consonants or noise).
    let mut k = 0;
    while k < hops {
        if f0[k] == 0.0 {
            k += 1;
            continue;
        }
        let start = k;
        while k < hops && f0[k] > 0.0 {
            k += 1;
        }
        if k - start < MIN_VOICED_HOPS {
            f0[start..k].fill(0.0);
        }
    }
    PitchTrack { hop: HOP, f0 }
}

/// Σ (a−b)². Eight independent accumulators let the compiler vectorise it
/// (a single float accumulator can't be reordered, so it wouldn't).
#[inline]
fn sum_sq_diff(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0.0f32; 8];
    let (ca, cb) = (a.chunks_exact(8), b.chunks_exact(8));
    let tail: f32 = ca.remainder().iter().zip(cb.remainder()).map(|(p, q)| (p - q) * (p - q)).sum();
    for (x, y) in ca.zip(cb) {
        for k in 0..8 {
            let d = x[k] - y[k];
            acc[k] += d * d;
        }
    }
    acc.iter().sum::<f32>() + tail
}

/// Nearest allowed MIDI note to `midi` (fractional) under `mask`.
fn snap(midi: f32, mask: u16) -> f32 {
    let mask = if mask & 0xFFF == 0 { 0xFFF } else { mask };
    let base = midi.round() as i32;
    let mut best = base as f32;
    let mut best_dist = f32::INFINITY;
    for n in base - 6..=base + 6 {
        if mask & (1 << n.rem_euclid(12)) != 0 {
            let dist = (n as f32 - midi).abs();
            if dist < best_dist {
                best_dist = dist;
                best = n as f32;
            }
        }
    }
    best
}

/// Correction in semitones per hop.
fn correction_curve(track: &PitchTrack, sample_rate: f32, s: &PitchSettings) -> Vec<f32> {
    let amount = s.amount.clamp(0.0, 1.0);
    let alpha = if s.retune_ms <= 0.0 {
        1.0
    } else {
        1.0 - (-(track.hop as f32) / (s.retune_ms * 0.001 * sample_rate)).exp()
    };
    let mut smoothed = 0.0f32;
    track
        .f0
        .iter()
        .map(|&f| {
            let target = if f > 0.0 {
                let midi = 69.0 + 12.0 * (f / 440.0).log2();
                amount * (snap(midi, s.scale_mask) - midi)
            } else {
                0.0
            };
            smoothed += alpha * (target - smoothed);
            smoothed
        })
        .collect()
}

/// Pitch-correct one or more equal-length channels (pitch is detected on
/// their average; all channels get identical processing).
pub fn correct_pitch(channels: &[&[f32]], sample_rate: f32, s: &PitchSettings) -> Vec<Vec<f32>> {
    let n = channels.iter().map(|c| c.len()).min().unwrap_or(0);
    if n == 0 || s.amount <= 0.0 {
        return channels.iter().map(|c| c.to_vec()).collect();
    }
    let mono: Vec<f32> = if channels.len() == 1 {
        channels[0][..n].to_vec()
    } else {
        let k = 1.0 / channels.len() as f32;
        (0..n).map(|i| channels.iter().map(|c| c[i]).sum::<f32>() * k).collect()
    };

    let track = detect_pitch(&mono, sample_rate, s.min_hz, s.max_hz);
    let semis = correction_curve(&track, sample_rate, s);
    let ratio_at = |frame: usize| {
        let k = ((frame + HOP / 2) / HOP).min(semis.len() - 1);
        (semis[k] / 12.0).exp2()
    };

    // Analysis marks: one per period where voiced (aligned to waveform
    // peaks so grains line up), every 5 ms where unvoiced.
    let fallback = ((0.005 * sample_rate) as usize).max(16);
    let mut marks: Vec<(usize, usize)> = Vec::with_capacity(n / 64 + 1); // (position, period)
    let mut t = 0usize;
    while t < n {
        let f = track.at(t);
        let p = if f > 0.0 { ((sample_rate / f).round() as usize).max(8) } else { fallback };
        let mut m = t;
        if f > 0.0 {
            let lo = t.saturating_sub(p / 4).max(marks.last().map_or(0, |&(a, _)| a + p / 2));
            let hi = (t + p / 4 + 1).min(n);
            if lo < hi {
                m = (lo..hi)
                    .max_by(|&a, &b| mono[a].total_cmp(&mono[b]))
                    .unwrap_or(t);
            }
        }
        marks.push((m, p));
        t = m + p;
    }

    // Synthesis: walk output time at the corrected period, copying the
    // nearest analysis grain to each synthesis mark.
    let mut out = vec![vec![0.0f32; n]; channels.len()];
    let mut wsum = vec![0.0f32; n];
    let mut ts = marks[0].0 as f64;
    let mut j = 0;
    while (ts as usize) < n {
        let t = ts as usize;
        while j + 1 < marks.len() && marks[j + 1].0.abs_diff(t) <= marks[j].0.abs_diff(t) {
            j += 1;
        }
        let (a, p) = marks[j];
        // Grain: Hann window of 2p+1 samples centred on `a`, placed at `t`.
        let lo = p.saturating_sub(a).max(p.saturating_sub(t));
        let hi = (2 * p).min(n - 1 + p - a).min(n - 1 + p - t);
        let w_step = core::f32::consts::PI / p as f32;
        for i in lo..=hi {
            let w = 0.5 - 0.5 * (w_step * i as f32).cos();
            let (src, dst) = (a + i - p, t + i - p);
            for (o, c) in out.iter_mut().zip(channels) {
                o[dst] += c[src] * w;
            }
            wsum[dst] += w;
        }
        // Step by the actual analysis spacing (not the rounded period), so
        // with ratio 1 synthesis marks stay on the analysis marks.
        let spacing = marks.get(j + 1).map_or(p, |&(next, _)| next - a);
        ts += spacing.max(1) as f64 / ratio_at(t) as f64;
    }

    for (o, c) in out.iter_mut().zip(channels) {
        for i in 0..n {
            o[i] = if wsum[i] > 1e-3 { o[i] / wsum[i] } else { c[i] };
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::f32::consts::TAU;

    const SR: f32 = 48_000.0;

    /// A voice-like tone: fundamental plus decaying harmonics.
    fn tone(freq: f32, seconds: f32) -> Vec<f32> {
        let n = (SR * seconds) as usize;
        (0..n)
            .map(|i| {
                let t = i as f32 / SR;
                (1..=5).map(|h| (TAU * freq * h as f32 * t).sin() * 0.3 / h as f32).sum()
            })
            .collect()
    }

    /// Median voiced pitch over the middle of the signal.
    fn median_pitch(x: &[f32]) -> f32 {
        let t = detect_pitch(x, SR, 60.0, 1000.0);
        let mid = &t.f0[t.f0.len() / 4..3 * t.f0.len() / 4];
        let mut v: Vec<f32> = mid.iter().copied().filter(|&f| f > 0.0).collect();
        assert!(v.len() > mid.len() / 2, "mostly voiced");
        v.sort_by(f32::total_cmp);
        v[v.len() / 2]
    }

    fn cents(a: f32, b: f32) -> f32 {
        1200.0 * (a / b).log2()
    }

    #[test]
    fn detects_pitch_accurately() {
        for f in [82.4, 196.0, 440.0, 880.0] {
            let got = median_pitch(&tone(f, 1.0));
            assert!(cents(got, f).abs() < 5.0, "{f} Hz detected as {got}");
        }
    }

    #[test]
    fn silence_and_noise_are_unvoiced() {
        let t = detect_pitch(&vec![0.0; 48_000], SR, 60.0, 1000.0);
        assert!(t.f0.iter().all(|&f| f == 0.0));
        let mut seed = 0x2545_f491_u32;
        let noise: Vec<f32> = (0..48_000)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                (seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5
            })
            .collect();
        let t = detect_pitch(&noise, SR, 60.0, 1000.0);
        let voiced = t.f0.iter().filter(|&&f| f > 0.0).count();
        assert!(voiced < t.f0.len() / 10, "{voiced} noisy hops voiced");
    }

    #[test]
    fn no_correction_is_identity() {
        let x = tone(430.0, 0.5);
        let zero = PitchSettings { amount: 0.0, ..Default::default() };
        assert_eq!(correct_pitch(&[&x], SR, &zero)[0], x);

        // An in-tune note keeps its pitch through PSOLA.
        let a = tone(440.0, 1.0);
        let y = &correct_pitch(&[&a], SR, &PitchSettings { retune_ms: 0.0, ..Default::default() })[0];
        let got = median_pitch(y);
        assert!(cents(got, 440.0).abs() < 2.0, "got {got} Hz");
    }

    #[test]
    fn corrected_output_has_steady_level() {
        // No clicks or dropouts: 10 ms RMS stays within 1 dB of the input's.
        let x = tone(430.0, 1.0);
        let y = &correct_pitch(&[&x], SR, &PitchSettings::default())[0];
        let rms = |s: &[f32]| (s.iter().map(|v| v * v).sum::<f32>() / s.len() as f32).sqrt();
        let reference = rms(&x[4800..]);
        for (i, w) in y[4800..43_200].chunks(480).enumerate() {
            let db = 20.0 * (rms(w) / reference).log10();
            assert!(db.abs() < 1.0, "window {i}: {db} dB");
        }
    }

    #[test]
    fn snaps_flat_note_to_nearest_semitone() {
        // 430 Hz is 40 cents flat of A4.
        let y = &correct_pitch(&[&tone(430.0, 1.0)], SR, &PitchSettings::default())[0];
        let got = median_pitch(y);
        assert!(cents(got, 440.0).abs() < 8.0, "got {got} Hz");
        assert_eq!(y.len(), 48_000, "duration unchanged");
    }

    #[test]
    fn respects_the_scale() {
        // 285 Hz sits between C#4 and D4. C# isn't in C major → D4 (293.66).
        let s = PitchSettings { scale_mask: scale_mask(0, Scale::Major), ..Default::default() };
        let got = median_pitch(&correct_pitch(&[&tone(285.0, 1.0)], SR, &s)[0]);
        assert!(cents(got, 293.66).abs() < 8.0, "got {got} Hz");
    }

    #[test]
    fn stereo_channels_get_identical_processing() {
        let x = tone(430.0, 0.5);
        let half: Vec<f32> = x.iter().map(|s| s * 0.5).collect();
        let y = correct_pitch(&[&x, &half], SR, &PitchSettings::default());
        assert!(y[0].iter().zip(&y[1]).all(|(a, b)| (a * 0.5 - b).abs() < 1e-5));
    }

    #[test]
    fn scale_masks() {
        assert_eq!(scale_mask(0, Scale::Major), 0b1010_1011_0101);
        assert_eq!(scale_mask(9, Scale::Minor), scale_mask(0, Scale::Major), "A minor = C major");
        assert_eq!(snap(61.4, scale_mask(0, Scale::Major)), 62.0);
        assert_eq!(snap(60.4, 0xFFF), 60.0);
    }
}

