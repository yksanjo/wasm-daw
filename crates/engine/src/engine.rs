use crate::{CompressorParams, EngineError, EqBand, Mixer, Smoothed, Track, Transport};

/// Default parameter smoothing time.
pub const DEFAULT_SMOOTHING_MS: f32 = 5.0;

/// A control message from the UI, applied by the host between blocks.
/// Small and `Copy` so it can cross a message channel cheaply.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    Play,
    /// Stop, keeping the playhead position.
    Pause,
    /// Stop and return to frame 0. Pressing Stop while stopped also rewinds.
    Stop,
    /// Move the playhead to an absolute frame.
    Seek(u64),
    SetLoopRegion { start: u64, end: u64 },
    SetLoopEnabled(bool),
    SetVolume { track: usize, value: f32 },
    SetPan { track: usize, value: f32 },
    SetMute { track: usize, muted: bool },
    SetSolo { track: usize, soloed: bool },
    /// Band 0 = low shelf, 1–2 = bells, 3 = high shelf.
    SetEqBand { track: usize, band: usize, params: EqBand },
    SetCompressor { track: usize, params: CompressorParams },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingStop {
    Pause,
    Stop,
}

/// The complete engine: mixer + transport + click-free start/stop.
#[derive(Clone, Debug)]
pub struct Engine {
    sample_rate: f32,
    mixer: Mixer,
    transport: Transport,
    /// Master fade used to de-click transport start/stop.
    master: Smoothed,
    /// A stop requested while playing waits for the fade-out to finish.
    pending_stop: Option<PendingStop>,
}

impl Engine {
    pub fn new(sample_rate: f32) -> Self {
        Self::with_smoothing(sample_rate, DEFAULT_SMOOTHING_MS)
    }

    /// `smoothing_ms` sets both parameter smoothing and start/stop fade time.
    /// `0.0` disables smoothing (useful for tests).
    pub fn with_smoothing(sample_rate: f32, smoothing_ms: f32) -> Self {
        let ramp = (sample_rate * smoothing_ms.max(0.0) / 1000.0).round() as u32;
        Self {
            sample_rate,
            mixer: Mixer::with_sample_rate(ramp, sample_rate),
            transport: Transport::new(),
            master: Smoothed::new(0.0, ramp),
            pending_stop: None,
        }
    }

    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// Add a track (samples must be at `sample_rate`). Allocates; call it
    /// outside `process`.
    pub fn add_track(&mut self, track: Track) -> Result<usize, EngineError> {
        self.mixer.add_track(track)
    }

    /// Replace a track's audio (e.g. with a pitch-corrected version),
    /// keeping its position, mix settings and effects. Returns the old
    /// buffers. Not real-time safe: call it outside `process`, like
    /// `add_track`.
    pub fn replace_track_audio(
        &mut self,
        track: usize,
        left: Vec<f32>,
        right: Vec<f32>,
    ) -> Result<(Vec<f32>, Vec<f32>), EngineError> {
        self.mixer.replace_audio(track, left, right)
    }

    pub fn mixer(&self) -> &Mixer {
        &self.mixer
    }

    pub fn transport(&self) -> &Transport {
        &self.transport
    }

    /// True while playing; false as soon as stop/pause is requested.
    pub fn is_playing(&self) -> bool {
        self.transport.is_playing() && self.pending_stop.is_none()
    }

    /// Playhead in frames.
    pub fn position(&self) -> u64 {
        self.transport.position()
    }

    pub fn position_seconds(&self) -> f64 {
        self.transport.position() as f64 / self.sample_rate as f64
    }

    /// Apply a command. Real-time safe (no allocation, locking or logging).
    pub fn apply(&mut self, cmd: Command) -> Result<(), EngineError> {
        match cmd {
            Command::Play => {
                if !self.transport.is_playing() {
                    self.master.reset(0.0);
                    self.transport.play();
                }
                self.pending_stop = None;
                self.master.set_target(1.0);
            }
            Command::Pause | Command::Stop => {
                let kind = if cmd == Command::Stop {
                    PendingStop::Stop
                } else {
                    PendingStop::Pause
                };
                if self.transport.is_playing() {
                    // A Stop already in flight is not downgraded to Pause.
                    if self.pending_stop != Some(PendingStop::Stop) {
                        self.pending_stop = Some(kind);
                    }
                    self.master.set_target(0.0);
                    self.finish_stop_if_faded();
                } else if kind == PendingStop::Stop {
                    self.transport.stop();
                }
            }
            Command::Seek(frame) => {
                self.transport.seek(frame);
                // An explicit seek overrides the rewind of a fading Stop.
                if self.pending_stop == Some(PendingStop::Stop) {
                    self.pending_stop = Some(PendingStop::Pause);
                }
            }
            Command::SetLoopRegion { start, end } => {
                self.transport.set_loop_region(start, end)?;
            }
            Command::SetLoopEnabled(on) => self.transport.set_loop_enabled(on),
            Command::SetVolume { track, value } => self.mixer.set_volume(track, value)?,
            Command::SetPan { track, value } => self.mixer.set_pan(track, value)?,
            Command::SetMute { track, muted } => self.mixer.set_mute(track, muted)?,
            Command::SetSolo { track, soloed } => self.mixer.set_solo(track, soloed)?,
            Command::SetEqBand { track, band, params } => {
                self.mixer.set_eq_band(track, band, params)?
            }
            Command::SetCompressor { track, params } => self.mixer.set_compressor(track, params)?,
        }
        Ok(())
    }

    /// Render one block. Outputs are overwritten. If the slices differ in
    /// length, only the common length is rendered (the rest is zeroed).
    ///
    /// Real-time safe: no allocation, locking or logging.
    pub fn process(&mut self, out_left: &mut [f32], out_right: &mut [f32]) {
        out_left.fill(0.0);
        out_right.fill(0.0);
        let n = out_left.len().min(out_right.len());
        if n == 0 {
            return;
        }
        if !self.transport.is_playing() {
            self.mixer.skip(n as u32);
            return;
        }

        let out_l = &mut out_left[..n];
        let out_r = &mut out_right[..n];

        // Split the block at loop boundaries so each run reads contiguous
        // samples (keeps the inner loops simple and SIMD-friendly).
        let mut offset = 0;
        while offset < n {
            let run = self.transport.contiguous_run(n - offset);
            let pos = usize::try_from(self.transport.position()).unwrap_or(usize::MAX);
            self.mixer.render_add(
                pos,
                &mut out_l[offset..offset + run],
                &mut out_r[offset..offset + run],
            );
            self.transport.advance(run as u64);
            offset += run;
        }

        if self.master.is_ramping() || self.master.value() != 1.0 {
            for (l, r) in out_l.iter_mut().zip(out_r.iter_mut()) {
                let g = self.master.next_value();
                *l *= g;
                *r *= g;
            }
        }

        self.finish_stop_if_faded();
    }

    /// Render the whole mix offline ("bounce"), from frame 0 to the end of
    /// the last track, exactly as playback sounds: current volume, pan,
    /// mute/solo and effects, all already settled at frame 0, and no loop.
    /// Allocates the output: call it on an offline engine (in a worker),
    /// never the one playing on the audio thread.
    pub fn bounce(&mut self) -> (Vec<f32>, Vec<f32>) {
        const BLOCK: usize = 4096;
        let total = self.mixer.duration_frames();

        self.mixer.settle();
        self.transport.set_loop_enabled(false);
        self.transport.stop();
        self.transport.play();
        self.pending_stop = None;
        self.master.reset(1.0);

        let mut left = vec![0.0f32; total];
        let mut right = vec![0.0f32; total];
        for (l, r) in left.chunks_mut(BLOCK).zip(right.chunks_mut(BLOCK)) {
            self.process(l, r);
        }
        self.transport.stop();
        self.master.reset(0.0);
        (left, right)
    }

    fn finish_stop_if_faded(&mut self) {
        if self.master.is_ramping() {
            return;
        }
        match self.pending_stop.take() {
            Some(PendingStop::Pause) => self.transport.pause(),
            Some(PendingStop::Stop) => self.transport.stop(),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::f32::consts::FRAC_1_SQRT_2;

    const SR: f32 = 48_000.0;
    const BLOCK: usize = 128;

    /// Track whose sample value equals its frame index: lets tests read the
    /// playhead straight out of the audio.
    fn ramp_track(len: usize) -> Track {
        Track::mono((0..len).map(|i| i as f32).collect())
    }

    /// Engine with no smoothing and a hard-left ramp track, so
    /// `out_left[i] == frame index` exactly.
    fn index_engine(len: usize) -> Engine {
        let mut e = Engine::with_smoothing(SR, 0.0);
        e.add_track(ramp_track(len)).unwrap();
        e.apply(Command::SetPan { track: 0, value: -1.0 }).unwrap();
        e
    }

    fn block(e: &mut Engine, n: usize) -> (Vec<f32>, Vec<f32>) {
        let mut l = vec![0.0; n];
        let mut r = vec![0.0; n];
        e.process(&mut l, &mut r);
        (l, r)
    }

    #[test]
    fn silent_when_stopped() {
        let mut e = index_engine(1000);
        let (l, r) = block(&mut e, BLOCK);
        assert!(l.iter().chain(&r).all(|&s| s == 0.0));
        assert_eq!(e.position(), 0);
    }

    #[test]
    fn playhead_advances_exactly_one_block() {
        let mut e = index_engine(10_000);
        e.apply(Command::Play).unwrap();
        for i in 1..=10 {
            block(&mut e, BLOCK);
            assert_eq!(e.position(), (i * BLOCK) as u64);
        }
    }

    #[test]
    fn output_is_sample_accurate_across_blocks() {
        let mut e = index_engine(10_000);
        e.apply(Command::Play).unwrap();
        for b in 0..5 {
            let (l, r) = block(&mut e, BLOCK);
            for (i, &s) in l.iter().enumerate() {
                assert_eq!(s, (b * BLOCK + i) as f32);
            }
            assert!(r.iter().all(|&s| s == 0.0));
        }
    }

    #[test]
    fn seek_is_sample_accurate() {
        let mut e = index_engine(100_000);
        e.apply(Command::Play).unwrap();
        block(&mut e, BLOCK);
        for &target in &[0_u64, 1, 4_321, 77_777, 99_999 - BLOCK as u64] {
            e.apply(Command::Seek(target)).unwrap();
            let (l, _) = block(&mut e, BLOCK);
            assert_eq!(l[0], target as f32, "first sample after seek");
            assert_eq!(l[BLOCK - 1], (target + BLOCK as u64 - 1) as f32);
            assert_eq!(e.position(), target + BLOCK as u64);
        }
    }

    #[test]
    fn seek_while_stopped_then_play() {
        let mut e = index_engine(10_000);
        e.apply(Command::Seek(5000)).unwrap();
        e.apply(Command::Play).unwrap();
        let (l, _) = block(&mut e, BLOCK);
        assert_eq!(l[0], 5000.0);
    }

    #[test]
    fn loop_wraps_mid_block_sample_accurately() {
        let mut e = index_engine(10_000);
        e.apply(Command::SetLoopRegion { start: 100, end: 200 }).unwrap();
        e.apply(Command::SetLoopEnabled(true)).unwrap();
        e.apply(Command::Seek(150)).unwrap();
        e.apply(Command::Play).unwrap();
        let (l, _) = block(&mut e, BLOCK);
        for (i, &s) in l.iter().enumerate() {
            let expected = if i < 50 { 150 + i } else { 100 + (i - 50) };
            assert_eq!(s, expected as f32, "frame {i}");
        }
        assert_eq!(e.position(), 100 + (BLOCK - 50) as u64);
    }

    #[test]
    fn short_loop_wraps_many_times_per_block() {
        let mut e = index_engine(1000);
        e.apply(Command::SetLoopRegion { start: 10, end: 20 }).unwrap();
        e.apply(Command::SetLoopEnabled(true)).unwrap();
        e.apply(Command::Seek(10)).unwrap();
        e.apply(Command::Play).unwrap();
        let (l, _) = block(&mut e, BLOCK);
        for (i, &s) in l.iter().enumerate() {
            assert_eq!(s, (10 + i % 10) as f32);
        }
    }

    #[test]
    fn loop_stays_seamless_over_many_blocks() {
        let mut e = index_engine(48_000);
        e.apply(Command::SetLoopRegion { start: 1000, end: 1333 }).unwrap();
        e.apply(Command::SetLoopEnabled(true)).unwrap();
        e.apply(Command::Seek(1000)).unwrap();
        e.apply(Command::Play).unwrap();
        let mut frame = 0usize;
        for _ in 0..50 {
            let (l, _) = block(&mut e, BLOCK);
            for &s in &l {
                assert_eq!(s, (1000 + frame % 333) as f32);
                frame += 1;
            }
        }
    }

    #[test]
    fn disabling_loop_mid_play_continues_linearly() {
        let mut e = index_engine(10_000);
        e.apply(Command::SetLoopRegion { start: 0, end: 200 }).unwrap();
        e.apply(Command::SetLoopEnabled(true)).unwrap();
        e.apply(Command::Play).unwrap();
        block(&mut e, BLOCK);
        e.apply(Command::SetLoopEnabled(false)).unwrap();
        let (l, _) = block(&mut e, BLOCK);
        assert_eq!(l[BLOCK - 1], 255.0);
    }

    #[test]
    fn plays_silence_past_end_of_material() {
        let mut e = index_engine(100);
        e.apply(Command::Play).unwrap();
        let (l, _) = block(&mut e, BLOCK);
        assert_eq!(l[99], 99.0);
        assert!(l[100..].iter().all(|&s| s == 0.0));
        assert_eq!(e.position(), BLOCK as u64);
    }

    #[test]
    fn odd_block_sizes_and_mismatched_slices() {
        let mut e = index_engine(1000);
        e.apply(Command::Play).unwrap();
        let mut l = vec![1.0; 7];
        let mut r = vec![1.0; 5];
        e.process(&mut l, &mut r);
        assert_eq!(&l[..5], &[0.0, 1.0, 2.0, 3.0, 4.0]);
        assert_eq!(&l[5..], &[0.0, 0.0], "excess is zeroed");
        assert_eq!(e.position(), 5);
        e.process(&mut [], &mut []);
        assert_eq!(e.position(), 5);
    }

    #[test]
    fn stop_rewinds_and_pause_keeps_position() {
        let mut e = index_engine(10_000);
        e.apply(Command::Play).unwrap();
        block(&mut e, BLOCK);
        e.apply(Command::Pause).unwrap();
        assert!(!e.is_playing());
        assert_eq!(e.position(), BLOCK as u64);
        e.apply(Command::Play).unwrap();
        block(&mut e, BLOCK);
        e.apply(Command::Stop).unwrap();
        assert_eq!(e.position(), 0);
    }

    #[test]
    fn stop_fades_out_then_stops() {
        let mut e = Engine::new(SR); // 5 ms = 240 samples
        e.add_track(Track::mono(vec![1.0; 48_000])).unwrap();
        e.apply(Command::Play).unwrap();
        for _ in 0..4 {
            block(&mut e, BLOCK); // fade-in done after 240 samples
        }
        let (l, _) = block(&mut e, BLOCK);
        assert!((l[0] - FRAC_1_SQRT_2).abs() < 1e-6);

        e.apply(Command::Stop).unwrap();
        assert!(!e.is_playing());
        let (l1, _) = block(&mut e, BLOCK);
        let (l2, _) = block(&mut e, BLOCK);
        let tail: Vec<f32> = l1.into_iter().chain(l2).collect();
        // Monotonic fade, no step bigger than one ramp increment.
        let max_step = FRAC_1_SQRT_2 / 240.0 + 1e-6;
        let mut prev = FRAC_1_SQRT_2;
        for &s in &tail {
            assert!(s <= prev + 1e-6 && prev - s <= max_step);
            prev = s;
        }
        assert!(tail[239].abs() < 1e-6);
        assert_eq!(e.position(), 0, "rewound after fade completes");
        let (l, _) = block(&mut e, BLOCK);
        assert!(l.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn play_starts_with_fade_in() {
        let mut e = Engine::new(SR);
        e.add_track(Track::mono(vec![1.0; 48_000])).unwrap();
        e.apply(Command::Play).unwrap();
        let (l, _) = block(&mut e, BLOCK);
        assert!(l[0] < 0.01, "first sample is near-silent, got {}", l[0]);
        for w in l.windows(2) {
            assert!(w[1] >= w[0]);
        }
    }

    #[test]
    fn invalid_commands_return_errors_without_side_effects() {
        let mut e = index_engine(100);
        assert_eq!(
            e.apply(Command::SetVolume { track: 9, value: 1.0 }),
            Err(EngineError::NoSuchTrack(9))
        );
        assert_eq!(
            e.apply(Command::SetLoopRegion { start: 10, end: 10 }),
            Err(EngineError::InvalidLoopRegion)
        );
        assert_eq!(e.transport().loop_region(), (0, 0));
    }

    #[test]
    fn bounce_renders_whole_mix_from_frame_zero_at_full_level() {
        // Default smoothing: a bounce must not fade in or glide.
        let mut e = Engine::new(SR);
        e.add_track(Track::mono(vec![0.5; 1000])).unwrap();
        e.add_track(Track::mono(vec![0.25; 500]).with_start(2000)).unwrap();
        e.apply(Command::SetVolume { track: 0, value: 0.5 }).unwrap();
        e.apply(Command::SetPan { track: 0, value: -1.0 }).unwrap();
        e.apply(Command::SetLoopRegion { start: 0, end: 100 }).unwrap();
        e.apply(Command::SetLoopEnabled(true)).unwrap();
        e.apply(Command::Seek(777)).unwrap();
        let (l, r) = e.bounce();
        assert_eq!(l.len(), 2500);
        assert_eq!((l[0], r[0]), (0.25, 0.0), "first sample at full level");
        assert!(l[..1000].iter().all(|&s| s == 0.25));
        assert!(l[1000..2000].iter().chain(&r[1000..2000]).all(|&s| s == 0.0));
        let c = 0.25 * FRAC_1_SQRT_2;
        assert!(l[2000..].iter().chain(&r[2000..]).all(|&s| (s - c).abs() < 1e-6));
        assert!(!e.is_playing());
    }

    #[test]
    fn bounce_respects_mute_and_applies_settled_eq() {
        let mut e = Engine::new(SR);
        e.add_track(Track::mono(vec![0.5; 1000])).unwrap();
        e.add_track(Track::mono(vec![0.9; 1000])).unwrap();
        e.apply(Command::SetMute { track: 1, muted: true }).unwrap();
        let params = EqBand { freq: 100.0, gain_db: 12.0, q: 4.0 };
        e.apply(Command::SetEqBand { track: 0, band: 1, params }).unwrap();
        let (l, _) = e.bounce();
        assert_eq!(l.len(), 1000);
        // Same as a fresh track with the EQ already in place.
        let mut eq = crate::Eq::new(SR);
        eq.set_band(1, params);
        eq.settle();
        let mut a = vec![0.5f32; 1000];
        let mut b = a.clone();
        eq.process(&mut a, &mut b);
        for i in 0..1000 {
            assert!((l[i] - a[i] * FRAC_1_SQRT_2).abs() < 1e-5, "frame {i}");
        }
    }
}
