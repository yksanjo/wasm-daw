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

use daw_engine::{Command, CompressorParams, Engine, EqBand, PitchSettings, Scale, Track};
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

    // ---- effects (real-time safe; false = bad track/band or value) -------

    /// Band 0 = low shelf, 1–2 = bells, 3 = high shelf. `q` is ignored by
    /// the shelves. A band at 0 dB costs nothing.
    pub fn set_eq_band(&mut self, track: usize, band: usize, freq: f32, gain_db: f32, q: f32) -> bool {
        let params = EqBand { freq, gain_db, q };
        self.engine.apply(Command::SetEqBand { track, band, params }).is_ok()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn set_compressor(
        &mut self,
        track: usize,
        enabled: bool,
        threshold_db: f32,
        ratio: f32,
        attack_ms: f32,
        release_ms: f32,
        makeup_db: f32,
    ) -> bool {
        let params = CompressorParams { enabled, threshold_db, ratio, attack_ms, release_ms, makeup_db };
        self.engine.apply(Command::SetCompressor { track, params }).is_ok()
    }

    /// Current compressor gain reduction in dB (≤ 0), for metering.
    pub fn gain_reduction_db(&self, track: usize) -> f32 {
        self.engine.mixer().track(track).map_or(0.0, |t| t.compressor().reduction_db())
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

    /// Replace a track's audio (e.g. a pitch-corrected take), keeping its
    /// position, mix settings and effects. Allocates: call it outside the
    /// render callback. Returns 0, `-1` for a bad index, or `-2` if the
    /// channels differ in length.
    pub fn replace_track(&mut self, track: usize, left: Vec<f32>, right: Option<Vec<f32>>) -> i32 {
        let right = right.unwrap_or_else(|| left.clone());
        match self.engine.replace_track_audio(track, left, right) {
            Ok(_old) => 0, // old buffers are freed here, in the message handler
            Err(daw_engine::EngineError::ChannelLengthMismatch) => -2,
            Err(_) => -1,
        }
    }

    /// Render the whole mix offline (see `Engine::bounce`). Returns the
    /// left channel followed by the right. Allocates and takes about as long
    /// as rendering the song: use a separate engine in a worker, never the
    /// one in the AudioWorklet.
    pub fn bounce(&mut self) -> Vec<f32> {
        let (left, right) = self.engine.bounce();
        let mut out = left;
        out.extend_from_slice(&right);
        out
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

/// Offline pitch correction (YIN + PSOLA). Heavy: run it in a worker, never
/// on the audio thread. `root` 0 = C … 11 = B; `scale` 0 = chromatic,
/// 1 = major, 2 = minor; `amount` 0..1; `retune_ms` 0 = hard snap (robotic
/// auto-tune); `note_hold` hysteresis in semitones (0..0.5).
/// Returns the corrected left channel followed by the right (if given).
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pitch_correct(
    left: &[f32],
    right: Option<Vec<f32>>,
    sample_rate: f32,
    root: u8,
    scale: u8,
    amount: f32,
    retune_ms: f32,
    note_hold: f32,
) -> Vec<f32> {
    let settings = PitchSettings {
        scale_mask: daw_engine::scale_mask(root, Scale::from_index(scale)),
        amount,
        retune_ms,
        note_hold,
        ..Default::default()
    };
    let mut channels: Vec<&[f32]> = vec![left];
    if let Some(r) = right.as_deref() {
        channels.push(r);
    }
    daw_engine::correct_pitch(&channels, sample_rate, &settings).concat()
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
    fn effects_and_replace_track() {
        let mut e = WasmEngine::new(48_000.0);
        e.add_test_tone(1000.0, 1.0);
        assert!(e.set_eq_band(0, 2, 1000.0, -12.0, 1.0));
        assert!(!e.set_eq_band(0, 9, 1000.0, 0.0, 1.0));
        assert!(e.set_compressor(0, true, -20.0, 4.0, 5.0, 100.0, 0.0));
        assert!(!e.set_compressor(3, true, -20.0, 4.0, 5.0, 100.0, 0.0));
        e.play();
        for _ in 0..300 {
            e.process(128);
        }
        // 0.25 amplitude · -3 dB pan = -15 dBFS, then -12 dB EQ: under threshold.
        let peak = e.output(128).0.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        assert!((20.0 * peak.log10() + 27.0).abs() < 0.3, "peak {peak}");
        assert_eq!(e.gain_reduction_db(0), 0.0);

        assert_eq!(e.replace_track(0, vec![0.0; 10], None), 0);
        assert_eq!(e.duration_frames(), 10.0);
        assert_eq!(e.replace_track(5, vec![0.0; 10], None), -1);
        assert_eq!(e.replace_track(0, vec![0.0; 10], Some(vec![0.0; 3])), -2);
    }

    #[test]
    fn pitch_correct_returns_both_channels() {
        let x: Vec<f32> = (0..24_000).map(|i| (i as f32 * 0.0563).sin() * 0.3).collect();
        assert_eq!(pitch_correct(&x, Some(x.clone()), 48_000.0, 0, 0, 1.0, 0.0, 0.1).len(), 48_000);
        assert_eq!(pitch_correct(&x, None, 48_000.0, 0, 1, 1.0, 0.0, 0.1).len(), 24_000);
    }

    #[test]
    fn bounce_returns_both_channels_of_the_whole_mix() {
        let mut e = WasmEngine::new(48_000.0);
        e.add_track(vec![0.5; 100], None, 50.0);
        assert!(e.set_pan(0, 1.0));
        let out = e.bounce();
        assert_eq!(out.len(), 300);
        let (l, r) = out.split_at(150);
        assert!(l.iter().all(|&s| s == 0.0));
        assert!(r[..50].iter().all(|&s| s == 0.0));
        assert!(r[50..].iter().all(|&s| (s - 0.5).abs() < 1e-6));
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
