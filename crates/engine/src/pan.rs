use core::f32::consts::FRAC_PI_4;

/// Equal-power (constant-power, -3 dB centre) pan law.
///
/// `pan` is in `[-1.0, 1.0]` (hard left .. hard right) and is clamped.
/// Returns `(left_gain, right_gain)` with `left² + right² == 1` for every pan
/// position, so perceived loudness stays constant as a source moves.
///
/// For a stereo source the gains are applied per channel (a constant-power
/// balance control), which is how most DAWs treat stereo track panners.
pub fn equal_power_gains(pan: f32) -> (f32, f32) {
    let p = pan.clamp(-1.0, 1.0);
    // Exact endpoints: cos(π/2) is not exactly 0 in f32.
    if p <= -1.0 {
        return (1.0, 0.0);
    }
    if p >= 1.0 {
        return (0.0, 1.0);
    }
    let theta = (p + 1.0) * FRAC_PI_4; // 0 ..= π/2
    (theta.cos(), theta.sin())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EPS: f32 = 1e-6;

    #[test]
    fn hard_left_and_right_are_exact() {
        assert_eq!(equal_power_gains(-1.0), (1.0, 0.0));
        assert_eq!(equal_power_gains(1.0), (0.0, 1.0));
    }

    #[test]
    fn centre_is_minus_3db_on_both_sides() {
        let (l, r) = equal_power_gains(0.0);
        let expected = core::f32::consts::FRAC_1_SQRT_2;
        assert!((l - expected).abs() < EPS);
        assert!((r - expected).abs() < EPS);
    }

    #[test]
    fn power_is_constant_across_the_range() {
        for i in 0..=200 {
            let pan = -1.0 + i as f32 * 0.01;
            let (l, r) = equal_power_gains(pan);
            assert!((l * l + r * r - 1.0).abs() < 1e-5, "pan {pan}: {l} {r}");
        }
    }

    #[test]
    fn out_of_range_is_clamped() {
        assert_eq!(equal_power_gains(-5.0), (1.0, 0.0));
        assert_eq!(equal_power_gains(5.0), (0.0, 1.0));
    }

    #[test]
    fn gains_are_monotonic() {
        let mut prev = equal_power_gains(-1.0);
        for i in 1..=100 {
            let cur = equal_power_gains(-1.0 + i as f32 * 0.02);
            assert!(cur.0 <= prev.0 + EPS && cur.1 >= prev.1 - EPS);
            prev = cur;
        }
    }
}
