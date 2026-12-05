use crate::{CompressorParams, EngineError, EqBand, Track};

/// Maximum number of tracks. Track storage is preallocated to this capacity so
/// adding tracks never reallocates the track list.
pub const MAX_TRACKS: usize = 16;

/// Maximum linear track volume (+6 dB).
pub const MAX_VOLUME: f32 = 2.0;

/// Sums tracks into a stereo buffer, applying per-track volume, equal-power
/// pan, mute and solo, with smoothed (click-free) parameter changes.
#[derive(Clone, Debug)]
pub struct Mixer {
    tracks: Vec<Track>,
    ramp_len: u32,
    sample_rate: f32,
}

impl Mixer {
    /// `ramp_len` is the parameter smoothing length in samples.
    /// Effects assume 48 kHz; use [`Mixer::with_sample_rate`] otherwise.
    pub fn new(ramp_len: u32) -> Self {
        Self::with_sample_rate(ramp_len, 48_000.0)
    }

    pub fn with_sample_rate(ramp_len: u32, sample_rate: f32) -> Self {
        Self {
            tracks: Vec::with_capacity(MAX_TRACKS),
            ramp_len,
            sample_rate,
        }
    }

    /// Add a track and return its index. Not real-time safe in general: the
    /// track's sample buffers were allocated by the caller, and dropping a
    /// rejected track frees memory.
    pub fn add_track(&mut self, mut track: Track) -> Result<usize, EngineError> {
        if self.tracks.len() >= MAX_TRACKS {
            return Err(EngineError::TooManyTracks);
        }
        track.set_ramp_len(self.ramp_len);
        track.set_sample_rate(self.sample_rate);
        self.tracks.push(track);
        self.refresh_gains();
        Ok(self.tracks.len() - 1)
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn track(&self, index: usize) -> Option<&Track> {
        self.tracks.get(index)
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// Timeline frame where the last track ends.
    pub fn duration_frames(&self) -> usize {
        self.tracks.iter().map(Track::end).max().unwrap_or(0)
    }

    pub fn set_volume(&mut self, track: usize, value: f32) -> Result<(), EngineError> {
        if !value.is_finite() {
            return Err(EngineError::InvalidValue);
        }
        self.track_mut(track)?.volume = value.clamp(0.0, MAX_VOLUME);
        self.refresh_gains();
        Ok(())
    }

    pub fn set_pan(&mut self, track: usize, value: f32) -> Result<(), EngineError> {
        if !value.is_finite() {
            return Err(EngineError::InvalidValue);
        }
        self.track_mut(track)?.pan = value.clamp(-1.0, 1.0);
        self.refresh_gains();
        Ok(())
    }

    pub fn set_mute(&mut self, track: usize, muted: bool) -> Result<(), EngineError> {
        self.track_mut(track)?.mute = muted;
        self.refresh_gains();
        Ok(())
    }

    pub fn set_solo(&mut self, track: usize, soloed: bool) -> Result<(), EngineError> {
        self.track_mut(track)?.solo = soloed;
        self.refresh_gains();
        Ok(())
    }

    /// Set one EQ band (0 low shelf, 1–2 bells, 3 high shelf). Real-time safe.
    pub fn set_eq_band(&mut self, track: usize, band: usize, p: EqBand) -> Result<(), EngineError> {
        if self.track_mut(track)?.eq.set_band(band, p) {
            Ok(())
        } else {
            Err(EngineError::InvalidValue)
        }
    }

    /// Set the compressor's parameters. Real-time safe.
    pub fn set_compressor(&mut self, track: usize, p: CompressorParams) -> Result<(), EngineError> {
        if self.track_mut(track)?.comp.set_params(p) {
            Ok(())
        } else {
            Err(EngineError::InvalidValue)
        }
    }

    /// Replace a track's audio, keeping its settings. Returns the old
    /// buffers. Not real-time safe (the caller frees the old buffers).
    pub fn replace_audio(
        &mut self,
        track: usize,
        left: Vec<f32>,
        right: Vec<f32>,
    ) -> Result<(Vec<f32>, Vec<f32>), EngineError> {
        self.track_mut(track)?.replace_audio(left, right)
    }

    /// Mix all tracks, reading from frame `pos`, *adding* into the outputs.
    #[inline]
    pub fn render_add(&mut self, pos: usize, out_l: &mut [f32], out_r: &mut [f32]) {
        for t in &mut self.tracks {
            t.render_add(pos, out_l, out_r);
        }
    }

    /// Finish all parameter ramps instantly (offline rendering).
    pub fn settle(&mut self) {
        for t in &mut self.tracks {
            t.settle();
        }
    }

    /// Advance parameter ramps without rendering (used while stopped).
    pub fn skip(&mut self, frames: u32) {
        for t in &mut self.tracks {
            t.skip(frames);
        }
    }

    fn track_mut(&mut self, index: usize) -> Result<&mut Track, EngineError> {
        self.tracks
            .get_mut(index)
            .ok_or(EngineError::NoSuchTrack(index))
    }

    fn refresh_gains(&mut self) {
        let any_solo = self.tracks.iter().any(|t| t.solo);
        for t in &mut self.tracks {
            t.update_targets(any_solo);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::f32::consts::FRAC_1_SQRT_2;

    const EPS: f32 = 1e-6;

    fn constant(value: f32, len: usize) -> Track {
        Track::mono(vec![value; len])
    }

    fn render(m: &mut Mixer, pos: usize, n: usize) -> (Vec<f32>, Vec<f32>) {
        let mut l = vec![0.0; n];
        let mut r = vec![0.0; n];
        m.render_add(pos, &mut l, &mut r);
        (l, r)
    }

    #[test]
    fn sums_tracks() {
        let mut m = Mixer::new(0);
        m.add_track(constant(0.25, 64)).unwrap();
        m.add_track(constant(0.5, 64)).unwrap();
        let (l, r) = render(&mut m, 0, 64);
        let expected = 0.75 * FRAC_1_SQRT_2; // centre pan, -3 dB
        assert!(l.iter().chain(&r).all(|&s| (s - expected).abs() < EPS));
    }

    #[test]
    fn keeps_stereo_channels_separate() {
        let mut m = Mixer::new(0);
        m.add_track(Track::stereo(vec![1.0; 8], vec![-1.0; 8]).unwrap())
            .unwrap();
        let (l, r) = render(&mut m, 0, 8);
        assert!(l.iter().all(|&s| (s - FRAC_1_SQRT_2).abs() < EPS));
        assert!(r.iter().all(|&s| (s + FRAC_1_SQRT_2).abs() < EPS));
    }

    #[test]
    fn volume_scales_linearly_and_is_clamped() {
        let mut m = Mixer::new(0);
        m.add_track(constant(1.0, 8)).unwrap();
        m.set_volume(0, 0.5).unwrap();
        let (l, _) = render(&mut m, 0, 8);
        assert!((l[0] - 0.5 * FRAC_1_SQRT_2).abs() < EPS);
        m.set_volume(0, 100.0).unwrap();
        assert_eq!(m.track(0).unwrap().volume(), MAX_VOLUME);
        m.set_volume(0, -1.0).unwrap();
        assert_eq!(m.track(0).unwrap().volume(), 0.0);
    }

    #[test]
    fn pans_with_equal_power_law() {
        let mut m = Mixer::new(0);
        m.add_track(constant(1.0, 8)).unwrap();

        m.set_pan(0, -1.0).unwrap();
        let (l, r) = render(&mut m, 0, 8);
        assert_eq!((l[0], r[0]), (1.0, 0.0));

        m.set_pan(0, 1.0).unwrap();
        let (l, r) = render(&mut m, 0, 8);
        assert_eq!((l[0], r[0]), (0.0, 1.0));

        m.set_pan(0, 0.5).unwrap();
        let (l, r) = render(&mut m, 0, 8);
        assert!((l[0] * l[0] + r[0] * r[0] - 1.0).abs() < 1e-5);
        assert!(r[0] > l[0]);
    }

    #[test]
    fn mute_silences_track() {
        let mut m = Mixer::new(0);
        m.add_track(constant(1.0, 8)).unwrap();
        m.add_track(constant(0.5, 8)).unwrap();
        m.set_mute(0, true).unwrap();
        let (l, _) = render(&mut m, 0, 8);
        assert!((l[0] - 0.5 * FRAC_1_SQRT_2).abs() < EPS);
    }

    #[test]
    fn solo_isolates_soloed_tracks_and_mute_wins() {
        let mut m = Mixer::new(0);
        m.add_track(constant(1.0, 8)).unwrap();
        m.add_track(constant(0.5, 8)).unwrap();
        m.add_track(constant(0.25, 8)).unwrap();

        m.set_solo(1, true).unwrap();
        let (l, _) = render(&mut m, 0, 8);
        assert!((l[0] - 0.5 * FRAC_1_SQRT_2).abs() < EPS);

        m.set_solo(2, true).unwrap();
        let (l, _) = render(&mut m, 0, 8);
        assert!((l[0] - 0.75 * FRAC_1_SQRT_2).abs() < EPS);

        m.set_mute(2, true).unwrap(); // muted + soloed = silent
        let (l, _) = render(&mut m, 0, 8);
        assert!((l[0] - 0.5 * FRAC_1_SQRT_2).abs() < EPS);

        m.set_solo(1, false).unwrap();
        m.set_solo(2, false).unwrap(); // no solos: everything unmuted plays
        let (l, _) = render(&mut m, 0, 8);
        assert!((l[0] - 1.5 * FRAC_1_SQRT_2).abs() < EPS);
    }

    #[test]
    fn reading_past_end_is_silent() {
        let mut m = Mixer::new(0);
        m.add_track(constant(1.0, 10)).unwrap();
        let (l, _) = render(&mut m, 6, 8);
        assert!(l[..4].iter().all(|&s| s > 0.0));
        assert!(l[4..].iter().all(|&s| s == 0.0));
        let (l, _) = render(&mut m, 1_000_000, 8);
        assert!(l.iter().all(|&s| s == 0.0));
    }

    #[test]
    fn volume_change_is_smoothed_without_jumps() {
        let ramp = 64;
        let mut m = Mixer::new(ramp);
        m.add_track(constant(1.0, 1024)).unwrap();
        render(&mut m, 0, 256); // let the add fade-in settle
        m.set_volume(0, 0.0).unwrap();
        let (l, _) = render(&mut m, 256, 128);

        let max_step = FRAC_1_SQRT_2 / ramp as f32 + EPS;
        let mut prev = FRAC_1_SQRT_2;
        for &s in &l {
            assert!(s <= prev + EPS, "must decrease monotonically");
            assert!(prev - s <= max_step, "jump {} too large", prev - s);
            prev = s;
        }
        assert!(l[ramp as usize - 1].abs() < EPS, "reaches target after ramp");
        assert!(l[ramp as usize..].iter().all(|&s| s == 0.0));
    }

    #[test]
    fn rejects_bad_input() {
        let mut m = Mixer::new(0);
        assert_eq!(m.set_volume(0, 1.0), Err(EngineError::NoSuchTrack(0)));
        m.add_track(constant(1.0, 4)).unwrap();
        assert_eq!(m.set_pan(0, f32::NAN), Err(EngineError::InvalidValue));
        for _ in 1..MAX_TRACKS {
            m.add_track(constant(0.0, 1)).unwrap();
        }
        assert_eq!(m.add_track(constant(0.0, 1)), Err(EngineError::TooManyTracks));
    }
}
