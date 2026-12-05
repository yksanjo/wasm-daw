//! Offline sample-rate conversion (windowed sinc), used when loading tracks.
//!
//! **Not real-time code.** It allocates and is meant to run once per file,
//! off the audio thread. The quality target is a mixing DAW: 32-tap
//! Blackman-windowed sinc with a precomputed, oversampled kernel table, and
//! the cutoff lowered automatically when downsampling (anti-aliasing).

use core::f64::consts::PI;

/// Kernel half-width in input samples at unity cutoff (32 taps total).
const HALF_TAPS: usize = 16;
/// Kernel table resolution: entries per input sample.
const OVERSAMPLE: usize = 512;
/// Passband edge relative to the lower Nyquist frequency. Leaves room for the
/// transition band, so content near the new Nyquist doesn't alias.
const ROLLOFF: f64 = 0.94;

/// Resample `input` from `from_rate` to `to_rate` Hz.
///
/// The output has `round(len × to/from)` samples, and sample `j` is centred
/// on input time `j × from/to`, so timing is preserved exactly (tracks stay
/// in sync across rates). Returns a copy when the rates are equal.
pub fn resample(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if from_rate == to_rate || input.is_empty() || from_rate == 0 || to_rate == 0 {
        return input.to_vec();
    }
    let ratio = to_rate as f64 / from_rate as f64;
    let out_len = (input.len() as f64 * ratio).round() as usize;

    // Cutoff in cycles per *input* sample (0.5 = input Nyquist).
    let cutoff = 0.5 * ROLLOFF * ratio.min(1.0);
    // Widen the kernel when downsampling so the filter keeps its shape.
    let half = (HALF_TAPS as f64 * (0.5 / cutoff).max(1.0)).ceil() as usize;
    let kernel = Kernel::new(half, cutoff);

    let n = input.len() as isize;
    let mut out = Vec::with_capacity(out_len);
    for j in 0..out_len {
        let t = j as f64 / ratio; // position in input samples
        let centre = t.floor() as isize;
        let lo = centre - half as isize + 1;
        let hi = centre + half as isize;
        let mut acc = 0.0f64;
        let mut wsum = 0.0f64;
        for i in lo..=hi {
            let w = kernel.at((t - i as f64).abs());
            wsum += w;
            if (0..n).contains(&i) {
                acc += input[i as usize] as f64 * w;
            }
        }
        // Normalising by the full kernel sum gives unity DC gain at every
        // fractional phase. Outside the input counts as silence, so edges taper.
        out.push(if wsum != 0.0 { (acc / wsum) as f32 } else { 0.0 });
    }
    out
}

/// Precomputed `sinc × Blackman` on `[0, half]`, linearly interpolated.
struct Kernel {
    table: Vec<f64>,
    half: f64,
}

impl Kernel {
    fn new(half: usize, cutoff: f64) -> Self {
        let len = half * OVERSAMPLE + 2;
        let table = (0..len)
            .map(|k| {
                let x = k as f64 / OVERSAMPLE as f64;
                if x >= half as f64 {
                    return 0.0;
                }
                let arg = 2.0 * cutoff * x;
                let sinc = if arg == 0.0 { 1.0 } else { (PI * arg).sin() / (PI * arg) };
                let u = x / half as f64; // 0..1
                let blackman = 0.42 + 0.5 * (PI * u).cos() + 0.08 * (2.0 * PI * u).cos();
                2.0 * cutoff * sinc * blackman
            })
            .collect();
        Self { table, half: half as f64 }
    }

    #[inline]
    fn at(&self, x: f64) -> f64 {
        if x >= self.half {
            return 0.0;
        }
        let pos = x * OVERSAMPLE as f64;
        let i = pos as usize;
        let frac = pos - i as f64;
        self.table[i] + (self.table[i + 1] - self.table[i]) * frac
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f64, rate: u32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| (2.0 * PI * freq * i as f64 / rate as f64).sin() as f32)
            .collect()
    }

    /// RMS over the interior (skips filter edges).
    fn rms(x: &[f32]) -> f64 {
        let inner = &x[200..x.len() - 200];
        (inner.iter().map(|&s| (s as f64).powi(2)).sum::<f64>() / inner.len() as f64).sqrt()
    }

    #[test]
    fn equal_rates_copy() {
        let x = vec![0.1, -0.2, 0.3];
        assert_eq!(resample(&x, 48_000, 48_000), x);
        assert!(resample(&[], 44_100, 48_000).is_empty());
    }

    #[test]
    fn output_length_follows_the_rate_ratio() {
        assert_eq!(resample(&vec![0.0; 44_100], 44_100, 48_000).len(), 48_000);
        assert_eq!(resample(&vec![0.0; 96_000], 96_000, 48_000).len(), 48_000);
        assert_eq!(resample(&vec![0.0; 1000], 22_050, 48_000).len(), 2177);
    }

    #[test]
    fn upsampled_sine_matches_the_ideal_signal() {
        let out = resample(&sine(1000.0, 44_100, 44_100), 44_100, 48_000);
        let ideal = sine(1000.0, 48_000, out.len());
        let err: Vec<f32> = out.iter().zip(&ideal).map(|(a, b)| a - b).collect();
        let db = 20.0 * (rms(&err) / rms(&ideal)).log10();
        assert!(db < -70.0, "error {db:.1} dB");
    }

    #[test]
    fn dc_is_preserved() {
        let out = resample(&vec![0.5; 10_000], 44_100, 48_000);
        for &s in &out[100..out.len() - 100] {
            assert!((s - 0.5).abs() < 1e-4, "{s}");
        }
    }

    #[test]
    fn timing_is_preserved_so_tracks_stay_in_sync() {
        // Impulse at exactly 0.5 s must land at exactly 0.5 s after conversion.
        for (from, to) in [(44_100, 48_000), (48_000, 44_100), (96_000, 48_000), (22_050, 48_000)] {
            let mut x = vec![0.0f32; from as usize];
            x[from as usize / 2] = 1.0;
            let out = resample(&x, from, to);
            let peak = (0..out.len())
                .max_by(|&a, &b| out[a].abs().total_cmp(&out[b].abs()))
                .unwrap();
            assert_eq!(peak, to as usize / 2, "{from} → {to}");
        }
    }

    #[test]
    fn downsampling_removes_content_above_the_new_nyquist() {
        let passband = resample(&sine(1000.0, 96_000, 96_000), 96_000, 48_000);
        let alias = resample(&sine(30_000.0, 96_000, 96_000), 96_000, 48_000);
        let atten = 20.0 * (rms(&alias) / rms(&passband)).log10();
        assert!(atten < -60.0, "30 kHz only attenuated by {atten:.1} dB");
        assert!((rms(&passband) - core::f64::consts::FRAC_1_SQRT_2).abs() < 0.01);
    }
}
