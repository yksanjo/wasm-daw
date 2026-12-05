use crate::EngineError;

/// Sample-accurate playhead with play/pause/stop, seek and a loop region.
///
/// Positions are in frames at the engine sample rate. The loop region is
/// half-open: `[loop_start, loop_end)`. The playhead wraps only when it
/// *crosses* `loop_end`, so seeking past the loop end plays on normally.
#[derive(Clone, Debug, Default)]
pub struct Transport {
    playing: bool,
    position: u64,
    loop_enabled: bool,
    loop_start: u64,
    loop_end: u64,
}

impl Transport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn play(&mut self) {
        self.playing = true;
    }

    /// Stop and keep the playhead where it is.
    pub fn pause(&mut self) {
        self.playing = false;
    }

    /// Stop and return the playhead to the start.
    pub fn stop(&mut self) {
        self.playing = false;
        self.position = 0;
    }

    pub fn seek(&mut self, frame: u64) {
        self.position = frame;
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn position(&self) -> u64 {
        self.position
    }

    pub fn set_loop_region(&mut self, start: u64, end: u64) -> Result<(), EngineError> {
        if end <= start {
            return Err(EngineError::InvalidLoopRegion);
        }
        self.loop_start = start;
        self.loop_end = end;
        Ok(())
    }

    pub fn set_loop_enabled(&mut self, enabled: bool) {
        self.loop_enabled = enabled;
    }

    pub fn loop_enabled(&self) -> bool {
        self.loop_enabled
    }

    pub fn loop_region(&self) -> (u64, u64) {
        (self.loop_start, self.loop_end)
    }

    fn loop_active(&self) -> bool {
        self.loop_enabled && self.loop_end > self.loop_start
    }

    /// How many frames (≤ `max`) can be read contiguously from the current
    /// position before the loop wraps. Always ≥ 1 when `max` ≥ 1.
    #[inline]
    pub fn contiguous_run(&self, max: usize) -> usize {
        if self.loop_active() && self.position < self.loop_end {
            let until_end = self.loop_end - self.position;
            (until_end.min(max as u64)) as usize
        } else {
            max
        }
    }

    /// Move the playhead forward, wrapping at the loop end if crossed.
    #[inline]
    pub fn advance(&mut self, frames: u64) {
        let before = self.position;
        self.position = self.position.saturating_add(frames);
        if self.loop_active() && before < self.loop_end && self.position >= self.loop_end {
            let len = self.loop_end - self.loop_start;
            self.position = self.loop_start + (self.position - self.loop_end) % len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advances_linearly_without_loop() {
        let mut t = Transport::new();
        t.advance(128);
        t.advance(128);
        assert_eq!(t.position(), 256);
        assert_eq!(t.contiguous_run(128), 128);
    }

    #[test]
    fn wraps_at_loop_end() {
        let mut t = Transport::new();
        t.set_loop_region(100, 200).unwrap();
        t.set_loop_enabled(true);
        t.seek(150);
        assert_eq!(t.contiguous_run(128), 50);
        t.advance(50);
        assert_eq!(t.position(), 100);
    }

    #[test]
    fn advance_handles_multiple_wraps() {
        let mut t = Transport::new();
        t.set_loop_region(10, 20).unwrap();
        t.set_loop_enabled(true);
        t.seek(15);
        t.advance(27); // 15 -> 20 (wrap to 10) + 22 more -> 10 + 22 % 10 = 12
        assert_eq!(t.position(), 12);
    }

    #[test]
    fn seeking_past_loop_end_plays_through() {
        let mut t = Transport::new();
        t.set_loop_region(0, 100).unwrap();
        t.set_loop_enabled(true);
        t.seek(500);
        assert_eq!(t.contiguous_run(128), 128);
        t.advance(128);
        assert_eq!(t.position(), 628);
    }

    #[test]
    fn disabled_loop_is_ignored() {
        let mut t = Transport::new();
        t.set_loop_region(0, 100).unwrap();
        t.seek(90);
        t.advance(20);
        assert_eq!(t.position(), 110);
    }

    #[test]
    fn stop_resets_and_pause_keeps_position() {
        let mut t = Transport::new();
        t.play();
        t.advance(1000);
        t.pause();
        assert!(!t.is_playing());
        assert_eq!(t.position(), 1000);
        t.stop();
        assert_eq!(t.position(), 0);
    }

    #[test]
    fn rejects_empty_loop() {
        let mut t = Transport::new();
        assert_eq!(t.set_loop_region(5, 5), Err(EngineError::InvalidLoopRegion));
        assert_eq!(t.set_loop_region(6, 5), Err(EngineError::InvalidLoopRegion));
    }
}
