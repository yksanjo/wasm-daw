//! 4-band track EQ: low shelf, two bells, high shelf. Zero latency (IIR).
//!
//! Speed rules:
//! - A band at 0 dB is skipped entirely (a flat EQ costs nothing).
//! - Coefficients are recomputed only while a parameter is moving, once per
//!   block, not per sample. Parameters glide to new values over a few blocks
//!   so moving a knob doesn't click ("zipper noise").

use crate::biquad::{Coeffs, State};

pub const EQ_BANDS: usize = 4;
pub const EQ_MAX_GAIN_DB: f32 = 24.0;

/// User settings for one band. `q` is ignored by the shelves.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EqBand {
    pub freq: f32,
    pub gain_db: f32,
    pub q: f32,
}

impl EqBand {
    pub const fn flat(freq: f32, q: f32) -> Self {
        Self { freq, gain_db: 0.0, q }
    }
}

/// Defaults: 100 Hz low shelf, 400 Hz and 2.5 kHz bells, 8 kHz high shelf.
pub const EQ_DEFAULTS: [EqBand; EQ_BANDS] = [
    EqBand::flat(100.0, 0.7),
    EqBand::flat(400.0, 1.0),
    EqBand::flat(2500.0, 1.0),
    EqBand::flat(8000.0, 0.7),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    LowShelf,
    Peak,
    HighShelf,
}

const KINDS: [Kind; EQ_BANDS] = [Kind::LowShelf, Kind::Peak, Kind::Peak, Kind::HighShelf];

/// Fraction of the remaining distance a gliding parameter covers per block.
const GLIDE: f32 = 0.3;

#[derive(Clone, Copy, Debug)]
struct Band {
    kind: Kind,
    target: EqBand,
    /// Current (gliding) values; frequency in log2 so glides are musical.
    gain_db: f32,
    log2_freq: f32,
    q: f32,
    coeffs: Coeffs,
    left: State,
    right: State,
}

impl Band {
    fn new(kind: Kind, b: EqBand) -> Self {
        Self {
            kind,
            target: b,
            gain_db: b.gain_db,
            log2_freq: b.freq.log2(),
            q: b.q,
            coeffs: Coeffs::IDENTITY,
            left: State::default(),
            right: State::default(),
        }
    }

    fn is_active(&self) -> bool {
        self.gain_db != 0.0 || self.target.gain_db != 0.0
    }

    fn is_moving(&self) -> bool {
        self.gain_db != self.target.gain_db
            || self.log2_freq != self.target.freq.log2()
            || self.q != self.target.q
    }

    fn design(&mut self, sample_rate: f32) {
        let f = self.log2_freq.exp2();
        self.coeffs = match self.kind {
            Kind::LowShelf => Coeffs::low_shelf(sample_rate, f, self.gain_db),
            Kind::Peak => Coeffs::peaking(sample_rate, f, self.gain_db, self.q),
            Kind::HighShelf => Coeffs::high_shelf(sample_rate, f, self.gain_db),
        };
    }

    /// Move current values toward the target; returns true if they changed.
    fn glide(&mut self) -> bool {
        if !self.is_moving() {
            return false;
        }
        let glide = |cur: &mut f32, tgt: f32, snap: f32| {
            let d = tgt - *cur;
            *cur = if d.abs() < snap { tgt } else { *cur + d * GLIDE };
        };
        glide(&mut self.gain_db, self.target.gain_db, 0.01);
        glide(&mut self.log2_freq, self.target.freq.log2(), 0.001);
        glide(&mut self.q, self.target.q, 0.001);
        true
    }
}

#[derive(Clone, Debug)]
pub struct Eq {
    sample_rate: f32,
    bands: [Band; EQ_BANDS],
}

impl Eq {
    pub fn new(sample_rate: f32) -> Self {
        let mut eq = Self {
            sample_rate,
            bands: core::array::from_fn(|i| Band::new(KINDS[i], EQ_DEFAULTS[i])),
        };
        eq.set_sample_rate(sample_rate);
        eq
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        self.sample_rate = sample_rate;
        for b in &mut self.bands {
            b.design(sample_rate);
        }
    }

    /// Set a band's target. Values are clamped to sane ranges. Returns false
    /// for a bad band index or non-finite values.
    pub fn set_band(&mut self, band: usize, p: EqBand) -> bool {
        let Some(b) = self.bands.get_mut(band) else { return false };
        if !(p.freq.is_finite() && p.gain_db.is_finite() && p.q.is_finite()) {
            return false;
        }
        b.target = EqBand {
            freq: p.freq.clamp(20.0, 20_000.0),
            gain_db: p.gain_db.clamp(-EQ_MAX_GAIN_DB, EQ_MAX_GAIN_DB),
            q: p.q.clamp(0.1, 18.0),
        };
        true
    }

    pub fn band(&self, band: usize) -> Option<EqBand> {
        self.bands.get(band).map(|b| b.target)
    }

    /// True if any band is (or is gliding to/from) a non-zero gain.
    pub fn is_active(&self) -> bool {
        self.bands.iter().any(Band::is_active)
    }

    /// Jump every band straight to its target (no glide). For offline
    /// rendering, so a bounce starts with the EQ already in place.
    pub fn settle(&mut self) {
        for b in &mut self.bands {
            b.gain_db = b.target.gain_db;
            b.log2_freq = b.target.freq.log2();
            b.q = b.target.q;
            b.design(self.sample_rate);
        }
    }

    /// Filter one block in place.
    pub fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        for b in &mut self.bands {
            if b.glide() {
                b.design(self.sample_rate);
            }
            if !b.is_active() {
                // Settled at 0 dB: skip, and start clean next time.
                b.left.reset();
                b.right.reset();
                continue;
            }
            State::process_stereo(&b.coeffs, &mut b.left, &mut b.right, left, right);
        }
    }

    /// Combined magnitude response of the targets, in dB (for drawing).
    pub fn response_db(&self, freq: f32) -> f32 {
        self.bands
            .iter()
            .map(|b| {
                let mut t = *b;
                t.gain_db = t.target.gain_db;
                t.log2_freq = t.target.freq.log2();
                t.q = t.target.q;
                t.design(self.sample_rate);
                t.coeffs.magnitude_db(self.sample_rate, freq)
            })
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::f32::consts::TAU;

    const SR: f32 = 48_000.0;

    fn sine(freq: f32, n: usize) -> Vec<f32> {
        (0..n).map(|i| (TAU * freq * i as f32 / SR).sin() * 0.25).collect()
    }

    fn run(eq: &mut Eq, input: &[f32]) -> Vec<f32> {
        let mut out = input.to_vec();
        let mut r = input.to_vec();
        for (l, r) in out.chunks_mut(128).zip(r.chunks_mut(128)) {
            eq.process(l, r);
        }
        out
    }

    fn peak_db(x: &[f32]) -> f32 {
        20.0 * (x.iter().fold(0.0f32, |m, &s| m.max(s.abs())) / 0.25).log10()
    }

    #[test]
    fn flat_eq_is_inactive_and_bit_exact() {
        let mut eq = Eq::new(SR);
        assert!(!eq.is_active());
        let x = sine(440.0, 4096);
        assert_eq!(run(&mut eq, &x), x);
    }

    #[test]
    fn bell_boost_reaches_target_after_glide() {
        let mut eq = Eq::new(SR);
        assert!(eq.set_band(1, EqBand { freq: 1000.0, gain_db: 9.0, q: 1.0 }));
        assert!(eq.is_active());
        let y = run(&mut eq, &sine(1000.0, 48_000));
        assert!((peak_db(&y[24_000..]) - 9.0).abs() < 0.05);
        assert!((eq.response_db(1000.0) - 9.0).abs() < 0.05);
    }

    #[test]
    fn glide_has_no_jumps() {
        // Slam a band from 0 to +24 dB mid-signal: the output envelope must
        // rise gradually, never step.
        let mut eq = Eq::new(SR);
        let x = sine(1000.0, 24_000);
        let mut y = run(&mut eq, &x[..12_000]);
        eq.set_band(1, EqBand { freq: 1000.0, gain_db: 24.0, q: 1.0 });
        y.extend(run(&mut eq, &x[12_000..]));
        let max_step = y.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
        // Final level 0.25·15.85 ≈ 3.96 at 1 kHz: max slope ≈ 0.52/sample.
        assert!(max_step < 0.6, "step {max_step}");
    }

    #[test]
    fn returning_to_zero_deactivates() {
        let mut eq = Eq::new(SR);
        eq.set_band(3, EqBand { freq: 8000.0, gain_db: -6.0, q: 0.7 });
        run(&mut eq, &sine(100.0, 4096));
        eq.set_band(3, EqBand { freq: 8000.0, gain_db: 0.0, q: 0.7 });
        run(&mut eq, &sine(100.0, 48_000));
        assert!(!eq.is_active());
    }

    #[test]
    fn rejects_bad_input() {
        let mut eq = Eq::new(SR);
        assert!(!eq.set_band(4, EQ_DEFAULTS[0]));
        assert!(!eq.set_band(0, EqBand { freq: f32::NAN, gain_db: 0.0, q: 1.0 }));
        eq.set_band(0, EqBand { freq: 1.0, gain_db: 100.0, q: 0.0 });
        let b = eq.band(0).unwrap();
        assert_eq!((b.freq, b.gain_db, b.q), (20.0, EQ_MAX_GAIN_DB, 0.1));
    }
}
