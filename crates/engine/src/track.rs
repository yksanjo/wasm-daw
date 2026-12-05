use crate::{equal_power_gains, Compressor, EngineError, Eq, Smoothed};

/// Effects work in chunks of this many frames, in stack buffers (no heap).
const FX_CHUNK: usize = 256;

/// One audio track: decoded stereo samples plus mix parameters.
///
/// Samples must already be at the engine's sample rate. Parameter setters are
/// exposed through [`crate::Mixer`] / [`crate::Engine`] because solo depends on
/// the state of every track.
#[derive(Clone, Debug)]
pub struct Track {
    left: Vec<f32>,
    right: Vec<f32>,
    /// Timeline frame where the track's first sample plays.
    start: usize,
    pub(crate) volume: f32,
    pub(crate) pan: f32,
    pub(crate) mute: bool,
    pub(crate) solo: bool,
    /// Effective per-channel gain (volume × pan law × audible), smoothed.
    gain_l: Smoothed,
    gain_r: Smoothed,
    /// Insert effects, in order: EQ → compressor → volume/pan.
    pub(crate) eq: Eq,
    pub(crate) comp: Compressor,
}

impl Track {
    /// Create a track from separate left/right channels of equal length.
    pub fn stereo(left: Vec<f32>, right: Vec<f32>) -> Result<Self, EngineError> {
        if left.len() != right.len() {
            return Err(EngineError::ChannelLengthMismatch);
        }
        Ok(Self {
            left,
            right,
            start: 0,
            volume: 1.0,
            pan: 0.0,
            mute: false,
            solo: false,
            // Start silent; the mixer ramps up to the real gain on add,
            // so a track added mid-playback fades in instead of popping.
            gain_l: Smoothed::new(0.0, 0),
            gain_r: Smoothed::new(0.0, 0),
            // Re-tuned to the engine's rate when the track is added.
            eq: Eq::new(48_000.0),
            comp: Compressor::new(48_000.0),
        })
    }

    /// Create a track from a mono signal (duplicated to both channels).
    pub fn mono(samples: Vec<f32>) -> Self {
        let right = samples.clone();
        Self::stereo(samples, right).expect("equal lengths by construction")
    }

    /// Place the track on the timeline: its first sample plays at frame
    /// `start` (default 0). Used for recorded takes.
    pub fn with_start(mut self, start: usize) -> Self {
        self.start = start;
        self
    }

    /// Timeline frame of the first sample.
    pub fn start(&self) -> usize {
        self.start
    }

    /// Timeline frame just past the last sample.
    pub fn end(&self) -> usize {
        self.start + self.len()
    }

    /// Length in frames.
    pub fn len(&self) -> usize {
        self.left.len()
    }

    pub fn is_empty(&self) -> bool {
        self.left.is_empty()
    }

    pub fn left(&self) -> &[f32] {
        &self.left
    }

    pub fn right(&self) -> &[f32] {
        &self.right
    }

    pub fn volume(&self) -> f32 {
        self.volume
    }

    pub fn pan(&self) -> f32 {
        self.pan
    }

    pub fn is_muted(&self) -> bool {
        self.mute
    }

    pub fn is_soloed(&self) -> bool {
        self.solo
    }

    /// Current (possibly mid-ramp) effective channel gains.
    pub fn current_gains(&self) -> (f32, f32) {
        (self.gain_l.value(), self.gain_r.value())
    }

    pub fn eq(&self) -> &Eq {
        &self.eq
    }

    pub fn compressor(&self) -> &Compressor {
        &self.comp
    }

    /// True if any effect is processing (bypassed effects cost nothing).
    pub fn fx_active(&self) -> bool {
        self.eq.is_active() || self.comp.is_active()
    }

    pub(crate) fn set_sample_rate(&mut self, sample_rate: f32) {
        self.eq.set_sample_rate(sample_rate);
        self.comp.set_sample_rate(sample_rate);
    }

    /// Swap in new audio (e.g. a pitch-corrected take), keeping position,
    /// mix settings and effects. Returns the old buffers so the caller
    /// decides where they're freed.
    pub(crate) fn replace_audio(
        &mut self,
        left: Vec<f32>,
        right: Vec<f32>,
    ) -> Result<(Vec<f32>, Vec<f32>), EngineError> {
        if left.len() != right.len() {
            return Err(EngineError::ChannelLengthMismatch);
        }
        Ok((
            core::mem::replace(&mut self.left, left),
            core::mem::replace(&mut self.right, right),
        ))
    }

    /// Finish all parameter ramps and glides instantly (offline rendering).
    pub(crate) fn settle(&mut self) {
        self.gain_l.reset(self.gain_l.target());
        self.gain_r.reset(self.gain_r.target());
        self.eq.settle();
    }

    pub(crate) fn set_ramp_len(&mut self, ramp_len: u32) {
        self.gain_l.set_ramp_len(ramp_len);
        self.gain_r.set_ramp_len(ramp_len);
    }

    /// Recompute smoothed gain targets from volume/pan/mute/solo.
    pub(crate) fn update_targets(&mut self, any_solo: bool) {
        let audible = !self.mute && (!any_solo || self.solo);
        let g = if audible { self.volume } else { 0.0 };
        let (pl, pr) = equal_power_gains(self.pan);
        self.gain_l.set_target(g * pl);
        self.gain_r.set_target(g * pr);
    }

    /// Mix (add) this track into the outputs for the timeline block that
    /// starts at frame `pos`. Frames before the track's start or past its end
    /// contribute silence.
    #[inline]
    pub(crate) fn render_add(&mut self, pos: usize, out_l: &mut [f32], out_r: &mut [f32]) {
        let n = out_l.len().min(out_r.len());
        // Output frames [lead, lead + avail) overlap the track, reading from
        // sample index `src`.
        let lead = self.start.saturating_sub(pos).min(n);
        let src = (pos + lead).saturating_sub(self.start);
        let avail = self.len().saturating_sub(src).min(n - lead);

        // Ramps advance in timeline order: silence before, audio, silence after.
        self.skip(lead as u32);
        if avail > 0 {
            let silent = !self.gain_l.is_ramping()
                && !self.gain_r.is_ramping()
                && self.gain_l.value() == 0.0
                && self.gain_r.value() == 0.0;
            let out_l = &mut out_l[lead..lead + avail];
            let out_r = &mut out_r[lead..lead + avail];
            if silent {
                // Muted (or solo'd away): skip effects too.
                self.skip(avail as u32);
            } else if self.fx_active() {
                let mut done = 0;
                while done < avail {
                    let m = (avail - done).min(FX_CHUNK);
                    let mut bl = [0.0f32; FX_CHUNK];
                    let mut br = [0.0f32; FX_CHUNK];
                    let (bl, br) = (&mut bl[..m], &mut br[..m]);
                    bl.copy_from_slice(&self.left[src + done..src + done + m]);
                    br.copy_from_slice(&self.right[src + done..src + done + m]);
                    self.eq.process(bl, br);
                    self.comp.process(bl, br);
                    mix_add(
                        &mut self.gain_l,
                        &mut self.gain_r,
                        bl,
                        br,
                        &mut out_l[done..done + m],
                        &mut out_r[done..done + m],
                    );
                    done += m;
                }
            } else {
                mix_add(
                    &mut self.gain_l,
                    &mut self.gain_r,
                    &self.left[src..src + avail],
                    &self.right[src..src + avail],
                    out_l,
                    out_r,
                );
            }
        }
        self.skip((n - lead - avail) as u32);
    }

    #[inline]
    pub(crate) fn skip(&mut self, frames: u32) {
        self.gain_l.advance(frames);
        self.gain_r.advance(frames);
    }
}

/// Add `src * gain` into `out`, with per-sample gains only while ramping.
#[inline]
fn mix_add(
    gain_l: &mut Smoothed,
    gain_r: &mut Smoothed,
    src_l: &[f32],
    src_r: &[f32],
    out_l: &mut [f32],
    out_r: &mut [f32],
) {
    if !gain_l.is_ramping() && !gain_r.is_ramping() {
        // Steady state: constant gains, auto-vectorizes (SIMD in wasm).
        let gl = gain_l.value();
        let gr = gain_r.value();
        if gl != 0.0 {
            for (o, s) in out_l.iter_mut().zip(src_l) {
                *o += s * gl;
            }
        }
        if gr != 0.0 {
            for (o, s) in out_r.iter_mut().zip(src_r) {
                *o += s * gr;
            }
        }
    } else {
        for i in 0..out_l.len() {
            out_l[i] += src_l[i] * gain_l.next_value();
            out_r[i] += src_r[i] * gain_r.next_value();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Render `total` frames in blocks of `block`, starting at timeline 0.
    fn render(t: &mut Track, total: usize, block: usize) -> Vec<f32> {
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < total {
            let n = block.min(total - pos);
            let (mut l, mut r) = (vec![0.0; n], vec![0.0; n]);
            t.render_add(pos, &mut l, &mut r);
            out.extend_from_slice(&l);
            pos += n;
        }
        out
    }

    fn ramp_track(len: usize, start: usize) -> Track {
        let s: Vec<f32> = (1..=len).map(|i| i as f32).collect();
        let mut t = Track::mono(s).with_start(start);
        t.set_ramp_len(0);
        t.update_targets(false);
        t.gain_l = Smoothed::new(1.0, 0); // unity, no pan law, for exact values
        t
    }

    #[test]
    fn start_offset_is_sample_exact_across_block_sizes() {
        for block in [1, 7, 128, 1000] {
            let mut t = ramp_track(300, 250);
            let out = render(&mut t, 700, block);
            assert!(out[..250].iter().all(|&s| s == 0.0), "block {block}: early audio");
            assert_eq!(out[250], 1.0, "block {block}: first sample at frame 250");
            assert_eq!(out[549], 300.0, "block {block}: last sample at frame 549");
            assert!(out[550..].iter().all(|&s| s == 0.0), "block {block}: audio past end");
        }
    }

    #[test]
    fn start_and_end() {
        let t = Track::mono(vec![0.0; 10]).with_start(5);
        assert_eq!((t.start(), t.end(), t.len()), (5, 15, 10));
    }
}
