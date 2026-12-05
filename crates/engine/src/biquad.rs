//! Second-order IIR filter (RBJ "Audio EQ Cookbook" designs), transposed
//! direct form II. Zero latency: each output depends only on the current
//! input and two state values.

use core::f32::consts::TAU;

/// Normalised biquad coefficients (`a0 == 1`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Coeffs {
    pub b0: f32,
    pub b1: f32,
    pub b2: f32,
    pub a1: f32,
    pub a2: f32,
}

impl Coeffs {
    /// Pass-through.
    pub const IDENTITY: Coeffs = Coeffs { b0: 1.0, b1: 0.0, b2: 0.0, a1: 0.0, a2: 0.0 };

    fn normalise(b0: f32, b1: f32, b2: f32, a0: f32, a1: f32, a2: f32) -> Self {
        let inv = 1.0 / a0;
        Self { b0: b0 * inv, b1: b1 * inv, b2: b2 * inv, a1: a1 * inv, a2: a2 * inv }
    }

    /// `w0`, cos(w0), sin(w0) for `freq` (clamped below Nyquist).
    fn omega(sample_rate: f32, freq: f32) -> (f32, f32) {
        let f = freq.clamp(1.0, sample_rate * 0.49);
        let w0 = TAU * f / sample_rate;
        (w0.cos(), w0.sin())
    }

    pub fn peaking(sample_rate: f32, freq: f32, gain_db: f32, q: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let (cos, sin) = Self::omega(sample_rate, freq);
        let alpha = sin / (2.0 * q.max(0.05));
        Self::normalise(
            1.0 + alpha * a,
            -2.0 * cos,
            1.0 - alpha * a,
            1.0 + alpha / a,
            -2.0 * cos,
            1.0 - alpha / a,
        )
    }

    /// Shelf slope S = 1 (steepest without overshoot).
    pub fn low_shelf(sample_rate: f32, freq: f32, gain_db: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let (cos, sin) = Self::omega(sample_rate, freq);
        let k = 2.0 * a.sqrt() * sin / core::f32::consts::SQRT_2; // 2·√A·α
        Self::normalise(
            a * ((a + 1.0) - (a - 1.0) * cos + k),
            2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
            a * ((a + 1.0) - (a - 1.0) * cos - k),
            (a + 1.0) + (a - 1.0) * cos + k,
            -2.0 * ((a - 1.0) + (a + 1.0) * cos),
            (a + 1.0) + (a - 1.0) * cos - k,
        )
    }

    pub fn high_shelf(sample_rate: f32, freq: f32, gain_db: f32) -> Self {
        let a = 10f32.powf(gain_db / 40.0);
        let (cos, sin) = Self::omega(sample_rate, freq);
        let k = 2.0 * a.sqrt() * sin / core::f32::consts::SQRT_2;
        Self::normalise(
            a * ((a + 1.0) + (a - 1.0) * cos + k),
            -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
            a * ((a + 1.0) + (a - 1.0) * cos - k),
            (a + 1.0) - (a - 1.0) * cos + k,
            2.0 * ((a - 1.0) - (a + 1.0) * cos),
            (a + 1.0) - (a - 1.0) * cos - k,
        )
    }

    pub fn lowpass(sample_rate: f32, freq: f32, q: f32) -> Self {
        let (cos, sin) = Self::omega(sample_rate, freq);
        let alpha = sin / (2.0 * q.max(0.05));
        let b = (1.0 - cos) / 2.0;
        Self::normalise(b, 1.0 - cos, b, 1.0 + alpha, -2.0 * cos, 1.0 - alpha)
    }

    /// Magnitude response in dB at `freq` (for tests and UI curves).
    pub fn magnitude_db(&self, sample_rate: f32, freq: f32) -> f32 {
        let w = TAU * freq / sample_rate;
        let (c1, s1, c2, s2) = (w.cos(), w.sin(), (2.0 * w).cos(), (2.0 * w).sin());
        let num_re = self.b0 + self.b1 * c1 + self.b2 * c2;
        let num_im = -(self.b1 * s1 + self.b2 * s2);
        let den_re = 1.0 + self.a1 * c1 + self.a2 * c2;
        let den_im = -(self.a1 * s1 + self.a2 * s2);
        10.0 * ((num_re * num_re + num_im * num_im) / (den_re * den_re + den_im * den_im)).log10()
    }
}

/// Filter state for one channel.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct State {
    z1: f32,
    z2: f32,
}

/// Below this, state values are flushed to zero. Wasm can't enable
/// flush-to-zero, and decaying filter tails would otherwise reach denormals,
/// which are very slow on x86.
const DENORMAL_FLOOR: f32 = 1e-20;

impl State {
    /// Filter `buf` in place.
    #[inline]
    pub fn process(&mut self, c: &Coeffs, buf: &mut [f32]) {
        let (mut z1, mut z2) = (self.z1, self.z2);
        for x in buf.iter_mut() {
            let input = *x;
            let y = c.b0 * input + z1;
            z1 = c.b1 * input - c.a1 * y + z2;
            z2 = c.b2 * input - c.a2 * y;
            *x = y;
        }
        // Once per block is enough: a tail can't fall from the floor into
        // the denormal range within one block at audio-rate pole radii.
        self.z1 = if z1.abs() < DENORMAL_FLOOR { 0.0 } else { z1 };
        self.z2 = if z2.abs() < DENORMAL_FLOOR { 0.0 } else { z2 };
    }

    /// Filter two channels with the same coefficients in one pass. The two
    /// recursions are independent, so the CPU overlaps them (about twice
    /// the throughput of two separate passes).
    #[inline]
    pub fn process_stereo(
        c: &Coeffs,
        sl: &mut State,
        sr: &mut State,
        left: &mut [f32],
        right: &mut [f32],
    ) {
        let (mut l1, mut l2, mut r1, mut r2) = (sl.z1, sl.z2, sr.z1, sr.z2);
        for (xl, xr) in left.iter_mut().zip(right.iter_mut()) {
            let (il, ir) = (*xl, *xr);
            let yl = c.b0 * il + l1;
            let yr = c.b0 * ir + r1;
            l1 = c.b1 * il - c.a1 * yl + l2;
            r1 = c.b1 * ir - c.a1 * yr + r2;
            l2 = c.b2 * il - c.a2 * yl;
            r2 = c.b2 * ir - c.a2 * yr;
            *xl = yl;
            *xr = yr;
        }
        let flush = |z: f32| if z.abs() < DENORMAL_FLOOR { 0.0 } else { z };
        (sl.z1, sl.z2, sr.z1, sr.z2) = (flush(l1), flush(l2), flush(r1), flush(r2));
    }

    pub fn reset(&mut self) {
        *self = State::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: f32 = 48_000.0;

    #[test]
    fn zero_gain_designs_are_identity() {
        for c in [
            Coeffs::peaking(SR, 1000.0, 0.0, 1.0),
            Coeffs::low_shelf(SR, 100.0, 0.0),
            Coeffs::high_shelf(SR, 8000.0, 0.0),
        ] {
            for f in [20.0, 200.0, 2000.0, 20_000.0] {
                assert!(c.magnitude_db(SR, f).abs() < 1e-3, "{c:?} at {f} Hz");
            }
        }
    }

    #[test]
    fn designs_hit_their_gain() {
        let peak = Coeffs::peaking(SR, 1000.0, 6.0, 1.0);
        assert!((peak.magnitude_db(SR, 1000.0) - 6.0).abs() < 0.01);
        assert!(peak.magnitude_db(SR, 20.0).abs() < 0.1);

        let low = Coeffs::low_shelf(SR, 200.0, -9.0);
        assert!((low.magnitude_db(SR, 20.0) + 9.0).abs() < 0.1);
        assert!(low.magnitude_db(SR, 10_000.0).abs() < 0.1);

        let high = Coeffs::high_shelf(SR, 5000.0, 4.0);
        assert!((high.magnitude_db(SR, 20_000.0) - 4.0).abs() < 0.2);
        assert!(high.magnitude_db(SR, 50.0).abs() < 0.05);

        let lp = Coeffs::lowpass(SR, 1000.0, core::f32::consts::FRAC_1_SQRT_2);
        assert!(lp.magnitude_db(SR, 50.0).abs() < 0.05);
        assert!((lp.magnitude_db(SR, 1000.0) + 3.01).abs() < 0.05);
        assert!(lp.magnitude_db(SR, 10_000.0) < -35.0);
    }

    #[test]
    fn processing_matches_designed_response() {
        // Steady-state sine through a +6 dB bell at its centre frequency.
        let c = Coeffs::peaking(SR, 1000.0, 6.0, 1.0);
        let mut s = State::default();
        let mut buf: Vec<f32> =
            (0..48_000).map(|i| (TAU * 1000.0 * i as f32 / SR).sin() * 0.25).collect();
        s.process(&c, &mut buf);
        let peak = buf[24_000..].iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!((20.0 * (peak / 0.25).log10() - 6.0).abs() < 0.05, "peak {peak}");
    }

    #[test]
    fn stereo_pass_matches_two_mono_passes() {
        let c = Coeffs::peaking(SR, 700.0, -5.0, 2.0);
        let l: Vec<f32> = (0..1000).map(|i| (i as f32 * 0.07).sin()).collect();
        let r: Vec<f32> = (0..1000).map(|i| (i as f32 * 0.11).cos()).collect();
        let (mut a, mut b) = (l.clone(), r.clone());
        let (mut sa, mut sb) = (State::default(), State::default());
        sa.process(&c, &mut a);
        sb.process(&c, &mut b);
        let (mut c2, mut d2) = (l, r);
        let (mut sc, mut sd) = (State::default(), State::default());
        State::process_stereo(&c, &mut sc, &mut sd, &mut c2, &mut d2);
        assert_eq!((a, b), (c2, d2));
    }

    #[test]
    fn tails_flush_to_exact_zero() {
        let c = Coeffs::peaking(SR, 100.0, 12.0, 4.0);
        let mut s = State::default();
        let mut buf = vec![0.0f32; 128];
        buf[0] = 1.0;
        s.process(&c, &mut buf);
        for _ in 0..20_000 {
            buf.fill(0.0);
            s.process(&c, &mut buf);
        }
        assert_eq!(s, State::default());
    }
}
