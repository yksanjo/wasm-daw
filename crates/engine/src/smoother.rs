/// A linearly ramped parameter, used to de-click gain changes.
///
/// When the target changes, the value moves to it in a straight line over
/// `ramp_len` samples. Allocation-free and `Copy`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Smoothed {
    current: f32,
    target: f32,
    step: f32,
    remaining: u32,
    ramp_len: u32,
}

impl Smoothed {
    pub fn new(value: f32, ramp_len: u32) -> Self {
        Self {
            current: value,
            target: value,
            step: 0.0,
            remaining: 0,
            ramp_len,
        }
    }

    /// Change the ramp length used for future target changes.
    pub fn set_ramp_len(&mut self, ramp_len: u32) {
        self.ramp_len = ramp_len;
        if ramp_len == 0 {
            self.snap();
        }
    }

    /// Start ramping towards `target` from the current value.
    pub fn set_target(&mut self, target: f32) {
        self.target = target;
        if self.ramp_len == 0 || target == self.current {
            self.snap();
            return;
        }
        self.remaining = self.ramp_len;
        self.step = (target - self.current) / self.ramp_len as f32;
    }

    /// Jump immediately to `value` (no ramp).
    pub fn reset(&mut self, value: f32) {
        self.target = value;
        self.snap();
    }

    /// Advance one sample and return the new value.
    #[inline]
    pub fn next_value(&mut self) -> f32 {
        if self.remaining > 0 {
            self.remaining -= 1;
            if self.remaining == 0 {
                self.current = self.target; // land exactly, no float drift
            } else {
                self.current += self.step;
            }
        }
        self.current
    }

    /// Advance `n` samples without producing output.
    #[inline]
    pub fn advance(&mut self, n: u32) {
        if n >= self.remaining {
            self.snap();
        } else {
            self.current += self.step * n as f32;
            self.remaining -= n;
        }
    }

    #[inline]
    pub fn is_ramping(&self) -> bool {
        self.remaining > 0
    }

    #[inline]
    pub fn value(&self) -> f32 {
        self.current
    }

    #[inline]
    pub fn target(&self) -> f32 {
        self.target
    }

    fn snap(&mut self) {
        self.current = self.target;
        self.remaining = 0;
        self.step = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reaches_target_exactly_after_ramp_len_samples() {
        let mut s = Smoothed::new(0.0, 4);
        s.set_target(1.0);
        let v: Vec<f32> = (0..4).map(|_| s.next_value()).collect();
        assert_eq!(v, vec![0.25, 0.5, 0.75, 1.0]);
        assert!(!s.is_ramping());
        assert_eq!(s.next_value(), 1.0);
    }

    #[test]
    fn zero_ramp_jumps_immediately() {
        let mut s = Smoothed::new(0.0, 0);
        s.set_target(0.7);
        assert_eq!(s.value(), 0.7);
        assert!(!s.is_ramping());
    }

    #[test]
    fn retarget_mid_ramp_starts_from_current_value() {
        let mut s = Smoothed::new(0.0, 4);
        s.set_target(1.0);
        s.next_value();
        s.next_value(); // 0.5
        s.set_target(0.0);
        assert_eq!(s.next_value(), 0.375);
    }

    #[test]
    fn advance_matches_stepping() {
        let mut a = Smoothed::new(0.0, 100);
        let mut b = a;
        a.set_target(1.0);
        b.set_target(1.0);
        for _ in 0..37 {
            a.next_value();
        }
        b.advance(37);
        assert!((a.value() - b.value()).abs() < 1e-6);
        b.advance(1000);
        assert_eq!(b.value(), 1.0);
        assert!(!b.is_ramping());
    }
}
