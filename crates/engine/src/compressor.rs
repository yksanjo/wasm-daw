//! Stereo-linked feedforward compressor with a soft knee. Zero latency: no
//! look-ahead buffer, the gain is applied to the same samples it measures.
//!
//! Speed rules:
//! - Off (and settled) costs nothing.
//! - The envelope follower runs per sample (an abs, a compare and a
//!   multiply-add), but the expensive log/exp gain computation runs once per
//!   [`GAIN_INTERVAL`] samples; the gain is ramped linearly in between.

pub const GAIN_INTERVAL: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CompressorParams {
    pub enabled: bool,
    /// dBFS, -60..0.
    pub threshold_db: f32,
    /// 1..20 (1 = no compression).
    pub ratio: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
    /// Output gain after compression, 0..24 dB.
    pub makeup_db: f32,
}

impl Default for CompressorParams {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold_db: -18.0,
            ratio: 4.0,
            attack_ms: 5.0,
            release_ms: 120.0,
            makeup_db: 0.0,
        }
    }
}

const KNEE_DB: f32 = 6.0;

#[derive(Clone, Debug)]
pub struct Compressor {
    sample_rate: f32,
    params: CompressorParams,
    attack_coef: f32,
    release_coef: f32,
    /// Peak envelope (linear).
    env: f32,
    /// Gain applied at the end of the last interval (linear).
    gain: f32,
    /// Latest gain reduction in dB (≤ 0), for metering.
    reduction_db: f32,
}

impl Compressor {
    pub fn new(sample_rate: f32) -> Self {
        let mut c = Self {
            sample_rate,
            params: CompressorParams::default(),
            attack_coef: 0.0,
            release_coef: 0.0,
            env: 0.0,
            gain: 1.0,
            reduction_db: 0.0,
        };
        c.update_coefs();
        c
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        self.sample_rate = sample_rate;
        self.update_coefs();
    }

    /// Returns false for non-finite values (values are otherwise clamped).
    pub fn set_params(&mut self, p: CompressorParams) -> bool {
        let finite = [p.threshold_db, p.ratio, p.attack_ms, p.release_ms, p.makeup_db]
            .iter()
            .all(|v| v.is_finite());
        if !finite {
            return false;
        }
        self.params = CompressorParams {
            enabled: p.enabled,
            threshold_db: p.threshold_db.clamp(-60.0, 0.0),
            ratio: p.ratio.clamp(1.0, 20.0),
            attack_ms: p.attack_ms.clamp(0.1, 200.0),
            release_ms: p.release_ms.clamp(5.0, 2000.0),
            makeup_db: p.makeup_db.clamp(0.0, 24.0),
        };
        self.update_coefs();
        true
    }

    pub fn params(&self) -> CompressorParams {
        self.params
    }

    pub fn reduction_db(&self) -> f32 {
        self.reduction_db
    }

    /// Enabled, or still gliding back to unity after being disabled.
    pub fn is_active(&self) -> bool {
        self.params.enabled || self.gain != 1.0
    }

    fn update_coefs(&mut self) {
        let coef = |ms: f32| (-1.0 / (ms * 0.001 * self.sample_rate)).exp();
        self.attack_coef = coef(self.params.attack_ms);
        self.release_coef = coef(self.params.release_ms);
    }

    /// Static curve: output gain in dB for an input level in dB.
    fn gain_db(&self, level_db: f32) -> f32 {
        let p = &self.params;
        let over = level_db - p.threshold_db;
        let slope = 1.0 / p.ratio - 1.0;
        let reduction = if 2.0 * over <= -KNEE_DB {
            0.0
        } else if 2.0 * over < KNEE_DB {
            let x = over + KNEE_DB / 2.0;
            slope * x * x / (2.0 * KNEE_DB)
        } else {
            slope * over
        };
        reduction + p.makeup_db
    }

    /// Compress one block in place.
    pub fn process(&mut self, left: &mut [f32], right: &mut [f32]) {
        if !self.is_active() {
            return;
        }
        let n = left.len().min(right.len());
        let (att, rel) = (self.attack_coef, self.release_coef);
        let mut i = 0;
        while i < n {
            let m = (n - i).min(GAIN_INTERVAL);
            let (l, r) = (&mut left[i..i + m], &mut right[i..i + m]);

            let target = if self.params.enabled {
                let mut env = self.env;
                for (a, b) in l.iter().zip(r.iter()) {
                    let level = a.abs().max(b.abs());
                    let c = if level > env { att } else { rel };
                    env = level + c * (env - level);
                }
                self.env = if env < 1e-20 { 0.0 } else { env };
                let level_db = 20.0 * self.env.max(1e-9).log10();
                let g_db = self.gain_db(level_db);
                self.reduction_db = g_db - self.params.makeup_db;
                10f32.powf(g_db / 20.0)
            } else {
                // Disabled: glide back to unity over one interval, then bypass.
                self.env = 0.0;
                self.reduction_db = 0.0;
                1.0
            };

            let step = (target - self.gain) / m as f32;
            let mut g = self.gain;
            for (a, b) in l.iter_mut().zip(r.iter_mut()) {
                g += step;
                *a *= g;
                *b *= g;
            }
            self.gain = target;
            i += m;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::f32::consts::TAU;

    const SR: f32 = 48_000.0;

    fn sine(amp: f32, n: usize) -> Vec<f32> {
        (0..n).map(|i| (TAU * 200.0 * i as f32 / SR).sin() * amp).collect()
    }

    fn run(c: &mut Compressor, x: &[f32]) -> Vec<f32> {
        let mut l = x.to_vec();
        let mut r = x.to_vec();
        for (a, b) in l.chunks_mut(128).zip(r.chunks_mut(128)) {
            c.process(a, b);
        }
        l
    }

    fn peak_db(x: &[f32]) -> f32 {
        20.0 * x.iter().fold(0.0f32, |m, &s| m.max(s.abs())).log10()
    }

    fn on(threshold_db: f32, ratio: f32, makeup_db: f32) -> CompressorParams {
        CompressorParams { enabled: true, threshold_db, ratio, makeup_db, ..Default::default() }
    }

    #[test]
    fn disabled_is_bit_exact_bypass() {
        let mut c = Compressor::new(SR);
        let x = sine(0.9, 4800);
        assert_eq!(run(&mut c, &x), x);
    }

    #[test]
    fn follows_the_static_curve() {
        // 0 dBFS peak, threshold -20, ratio 4: 20 dB over → 15 dB reduction.
        let mut c = Compressor::new(SR);
        c.set_params(on(-20.0, 4.0, 0.0));
        let y = run(&mut c, &sine(1.0, 48_000));
        let out = peak_db(&y[24_000..]);
        // A 5 ms attack doesn't fully catch each 200 Hz peak: a bit less
        // reduction on the very peaks is expected.
        assert!((out + 15.0).abs() < 1.0, "out {out} dB");
        assert!((c.reduction_db() + 15.0).abs() < 1.0, "{}", c.reduction_db());
    }

    #[test]
    fn below_threshold_only_makeup_applies() {
        let mut c = Compressor::new(SR);
        c.set_params(on(-6.0, 8.0, 3.0));
        let y = run(&mut c, &sine(0.1, 48_000)); // -20 dBFS, well below the knee
        assert!((peak_db(&y[24_000..]) - (-20.0 + 3.0)).abs() < 0.1);
    }

    #[test]
    fn gain_changes_are_ramped_not_stepped() {
        let mut c = Compressor::new(SR);
        c.set_params(CompressorParams { attack_ms: 0.1, ..on(-40.0, 20.0, 0.0) });
        // A loud DC step: the gain must ramp within each interval.
        let y = run(&mut c, &[1.0; 256]);
        let max_step = y.windows(2).fold(0.0f32, |m, w| m.max((w[1] - w[0]).abs()));
        assert!(max_step < 1.0 / GAIN_INTERVAL as f32 + 1e-4, "step {max_step}");
    }

    #[test]
    fn disabling_glides_to_unity_then_bypasses() {
        let mut c = Compressor::new(SR);
        c.set_params(on(-30.0, 10.0, 0.0));
        run(&mut c, &sine(1.0, 4800));
        c.set_params(CompressorParams { enabled: false, ..c.params() });
        assert!(c.is_active(), "still gliding");
        let y = run(&mut c, &sine(1.0, 4800));
        assert!(!c.is_active());
        assert_eq!(&y[128..], &sine(1.0, 4800)[128..]);
    }

    #[test]
    fn rejects_non_finite() {
        let mut c = Compressor::new(SR);
        assert!(!c.set_params(CompressorParams { ratio: f32::NAN, ..Default::default() }));
    }
}
