//! wasm-bindgen wrapper around [`daw_engine::Engine`] for use inside an
//! AudioWorklet.
//!
//! # Zero-copy, allocation-free output
//! Passing `&mut [f32]` through wasm-bindgen would copy the data and call the
//! Wasm allocator on every call. Instead the wrapper owns two preallocated
//! output buffers. JS calls [`WasmEngine::process`], then reads the samples
//! through `Float32Array` views at [`WasmEngine::left_ptr`] /
//! [`WasmEngine::right_ptr`] into Wasm memory.
//!
//! # Real-time methods vs. setup methods
//! `process`, transport and parameter setters never allocate, so they're safe
//! to call at the start of a block. `add_*` methods allocate (they take
//! ownership of sample data) and must be called from the worklet's message
//! handler, outside the render callback.
//!
//! Frame positions are `f64` on the JS side (exact up to 2^53) to avoid BigInt.

use daw_engine::{Command, Engine, Track};
use wasm_bindgen::prelude::*;

/// Largest render block the wrapper accepts. AudioWorklet always uses 128,
/// but the spec allows other sizes in future, so leave headroom.
pub const MAX_BLOCK: usize = 2048;

#[wasm_bindgen]
pub struct WasmEngine {
    engine: Engine,
    left: Vec<f32>,
    right: Vec<f32>,
}

#[wasm_bindgen]
impl WasmEngine {
    #[wasm_bindgen(constructor)]
    pub fn new(sample_rate: f32) -> WasmEngine {
        WasmEngine {
            engine: Engine::new(sample_rate),
            left: vec![0.0; MAX_BLOCK],
            right: vec![0.0; MAX_BLOCK],
        }
    }

    /// Render `frames` (≤ [`MAX_BLOCK`]) into the internal buffers.
    pub fn process(&mut self, frames: usize) {
        let n = frames.min(MAX_BLOCK);
        self.engine.process(&mut self.left[..n], &mut self.right[..n]);
    }

    /// Address of the left output buffer in Wasm memory. Stable for the
    /// engine's lifetime, but JS must re-create its view if memory grows.
    pub fn left_ptr(&self) -> *const f32 {
        self.left.as_ptr()
    }

    pub fn right_ptr(&self) -> *const f32 {
        self.right.as_ptr()
    }

    pub fn max_block(&self) -> usize {
        MAX_BLOCK
    }

    // ---- transport (real-time safe) ------------------------------------

    pub fn play(&mut self) {
        let _ = self.engine.apply(Command::Play);
    }

    pub fn pause(&mut self) {
        let _ = self.engine.apply(Command::Pause);
    }

    pub fn stop(&mut self) {
        let _ = self.engine.apply(Command::Stop);
    }

    pub fn seek(&mut self, frame: f64) {
        let _ = self.engine.apply(Command::Seek(to_frame(frame)));
    }

    /// Returns false if the region is empty or inverted.
    pub fn set_loop(&mut self, start: f64, end: f64) -> bool {
        self.engine
            .apply(Command::SetLoopRegion { start: to_frame(start), end: to_frame(end) })
            .is_ok()
    }

    pub fn set_loop_enabled(&mut self, enabled: bool) {
        let _ = self.engine.apply(Command::SetLoopEnabled(enabled));
    }

    // ---- mixer (real-time safe; false = bad track index or value) -------

    pub fn set_volume(&mut self, track: usize, value: f32) -> bool {
        self.engine.apply(Command::SetVolume { track, value }).is_ok()
    }

    pub fn set_pan(&mut self, track: usize, value: f32) -> bool {
        self.engine.apply(Command::SetPan { track, value }).is_ok()
    }

    pub fn set_mute(&mut self, track: usize, muted: bool) -> bool {
        self.engine.apply(Command::SetMute { track, muted }).is_ok()
    }

    pub fn set_solo(&mut self, track: usize, soloed: bool) -> bool {
        self.engine.apply(Command::SetSolo { track, soloed }).is_ok()
    }

    // ---- state ------------------------------------------------------------

    pub fn position(&self) -> f64 {
        self.engine.position() as f64
    }

    pub fn is_playing(&self) -> bool {
        self.engine.is_playing()
    }

    pub fn track_count(&self) -> usize {
        self.engine.mixer().len()
    }

    pub fn duration_frames(&self) -> f64 {
        self.engine.mixer().duration_frames() as f64
    }

    // ---- setup (allocates: call outside the render callback) -------------

    /// Add a decoded track. Samples must already be at the engine's sample
    /// rate (see [`resample`]). `right = undefined` means mono. wasm-bindgen
    /// copies each `Float32Array` into Wasm memory once and the engine takes
    /// ownership, so there's no second copy.
    ///
    /// `start` is the timeline frame where the first sample plays (0 for
    /// imported files; the record position for recorded takes).
    ///
    /// Returns the track index, `-1` if the track limit is reached, or `-2`
    /// if the channels differ in length.
    pub fn add_track(&mut self, left: Vec<f32>, right: Option<Vec<f32>>, start: f64) -> i32 {
        let track = match right {
            Some(right) => match Track::stereo(left, right) {
                Ok(t) => t,
                Err(_) => return -2,
            },
            None => Track::mono(left),
        };
        self.add(track.with_start(to_frame(start) as usize))
    }

    /// Add a mono sine track: `seconds` long at `freq` Hz, amplitude 0.25.
    /// Returns the track index, or -1 if the track limit is reached.
    pub fn add_test_tone(&mut self, freq: f32, seconds: f32) -> i32 {
        let sr = self.engine.sample_rate();
        let len = (sr * seconds.max(0.0)).round() as usize;
        let w = core::f64::consts::TAU * freq as f64 / sr as f64;
        let samples = (0..len).map(|i| ((w * i as f64).sin() * 0.25) as f32).collect();
        self.add(Track::mono(samples))
    }
}

impl WasmEngine {
    fn add(&mut self, track: Track) -> i32 {
        self.engine.add_track(track).map(|i| i as i32).unwrap_or(-1)
    }

    /// Native-test access to the rendered buffers.
    pub fn output(&self, frames: usize) -> (&[f32], &[f32]) {
        (&self.left[..frames], &self.right[..frames])
    }
}

/// Offline sample-rate conversion (windowed sinc), exposed for the main
/// thread. Heavy: never call it on the audio thread.
#[wasm_bindgen]
pub fn resample(input: Vec<f32>, from_rate: u32, to_rate: u32) -> Vec<f32> {
    daw_engine::resample(&input, from_rate, to_rate)
}

/// Waveform overview (interleaved min/max per `bucket_frames`), for drawing.
/// Main thread only.
#[wasm_bindgen]
pub fn peaks(left: &[f32], right: Option<Vec<f32>>, bucket_frames: usize) -> Vec<f32> {
    daw_engine::peaks(left, right.as_deref(), bucket_frames)
}

fn to_frame(f: f64) -> u64 {
    if f.is_finite() && f > 0.0 {
        f as u64
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tone_renders_and_loops_seamlessly() {
        let sr = 48_000.0;
        let mut e = WasmEngine::new(sr);
        assert_eq!(e.add_test_tone(440.0, 1.0), 0);
        assert!(e.set_loop(0.0, e.duration_frames()));
        e.set_loop_enabled(true);
        e.play();

        // Render 3 seconds: crosses the loop point twice.
        let mut max_step = 0.0f32;
        let mut prev = 0.0f32;
        let mut peak = 0.0f32;
        for _ in 0..(3 * 48_000 / 128) {
            e.process(128);
            let (l, r) = e.output(128);
            assert_eq!(l, r, "centre-panned mono");
            for &s in l {
                max_step = max_step.max((s - prev).abs());
                peak = peak.max(s.abs());
                prev = s;
            }
        }
        // 0.25 amplitude × −3 dB centre pan.
        assert!((peak - 0.25 * core::f32::consts::FRAC_1_SQRT_2).abs() < 1e-3, "peak {peak}");
        // Max slope of a 440 Hz sine at this level ≈ 0.0102/sample: no click at the seam.
        assert!(max_step < 0.011, "discontinuity {max_step}");
        assert!(e.position() < e.duration_frames());
    }

    #[test]
    fn rejects_bad_input_without_panicking() {
        let mut e = WasmEngine::new(48_000.0);
        assert!(!e.set_volume(3, 1.0));
        assert!(!e.set_loop(10.0, 5.0));
        e.seek(f64::NAN);
        assert_eq!(e.position(), 0.0);
        e.process(MAX_BLOCK * 4); // clamped
    }

    #[test]
    fn tracks_mix_sample_aligned_null_test() {
        // A stereo track plus its polarity-inverted mono twin cancel exactly
        // only if both play from the same frame with identical gains.
        let noise: Vec<f32> = (0..48_000u32)
            .map(|i| ((i.wrapping_mul(2_654_435_761) >> 8) as f32 / (1u32 << 24) as f32) - 0.5)
            .collect();
        let inverted: Vec<f32> = noise.iter().map(|s| -s).collect();
        let mut e = WasmEngine::new(48_000.0);
        assert_eq!(e.add_track(noise.clone(), Some(noise.clone()), 0.0), 0);
        assert_eq!(e.add_track(inverted, None, 0.0), 1);
        e.play();
        for _ in 0..300 {
            e.process(128);
            let (l, r) = e.output(128);
            assert!(l.iter().chain(r).all(|&s| s == 0.0), "not sample-aligned");
        }

        // Sanity: one track alone is clearly audible.
        let mut solo = WasmEngine::new(48_000.0);
        solo.add_track(noise.clone(), Some(noise), 0.0);
        solo.play();
        for _ in 0..10 {
            solo.process(128);
        }
        assert!(solo.output(128).0.iter().any(|&s| s.abs() > 0.01));
    }

    #[test]
    fn take_with_start_offset_lines_up_with_backing_track() {
        // A recorded take placed at frame 1000 must cancel a backing track
        // that contains the inverse of the take's audio from frame 1000 on.
        let take: Vec<f32> = (0..4800).map(|i| ((i * 37 % 101) as f32 / 101.0) - 0.5).collect();
        let mut backing = vec![0.0f32; 1000];
        backing.extend(take.iter().map(|s| -s));
        let mut e = WasmEngine::new(48_000.0);
        e.add_track(backing, None, 0.0);
        e.add_track(take, None, 1000.0);
        e.play();
        for _ in 0..60 {
            e.process(128);
            let (l, r) = e.output(128);
            assert!(l.iter().chain(r).all(|&s| s == 0.0), "take misaligned");
        }
        assert_eq!(e.duration_frames(), 5800.0);
    }

    #[test]
    fn add_track_validates_channels_and_limit() {
        let mut e = WasmEngine::new(48_000.0);
        assert_eq!(e.add_track(vec![0.0; 10], Some(vec![0.0; 9]), 0.0), -2);
        for i in 0..daw_engine::MAX_TRACKS as i32 {
            assert_eq!(e.add_track(vec![0.0; 4], None, 0.0), i);
        }
        assert_eq!(e.add_track(vec![0.0; 4], None, 0.0), -1);
    }

    #[test]
    fn output_buffers_never_move() {
        let mut e = WasmEngine::new(48_000.0);
        let (l, r) = (e.left_ptr(), e.right_ptr());
        e.add_test_tone(220.0, 0.5);
        e.play();
        e.process(128);
        assert_eq!((l, r), (e.left_ptr(), e.right_ptr()));
    }
}
