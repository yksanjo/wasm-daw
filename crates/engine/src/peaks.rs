//! Waveform overview data for drawing, computed once at load time.

/// Min/max envelope of a (mono or stereo) signal in buckets of
/// `bucket_frames` frames. Returns interleaved `[min0, max0, min1, max1, …]`;
/// for stereo each bucket covers both channels. The last bucket may be
/// partial. A UI can then draw any zoom level by merging buckets, without
/// touching the raw samples again.
pub fn peaks(left: &[f32], right: Option<&[f32]>, bucket_frames: usize) -> Vec<f32> {
    let bucket = bucket_frames.max(1);
    let mut out = Vec::with_capacity(2 * left.len().div_ceil(bucket));
    for (i, chunk) in left.chunks(bucket).enumerate() {
        let (mut lo, mut hi) = min_max(chunk);
        if let Some(r) = right {
            let start = (i * bucket).min(r.len());
            let end = (start + bucket).min(r.len());
            let (rlo, rhi) = min_max(&r[start..end]);
            lo = lo.min(rlo);
            hi = hi.max(rhi);
        }
        out.push(lo);
        out.push(hi);
    }
    out
}

fn min_max(s: &[f32]) -> (f32, f32) {
    // Starting from 0 keeps silent or empty buckets at zero height.
    s.iter().fold((0.0f32, 0.0f32), |(lo, hi), &x| (lo.min(x), hi.max(x)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buckets_and_partial_tail() {
        let s = [0.1, -0.5, 0.3, 0.9, -0.2];
        assert_eq!(peaks(&s, None, 2), vec![-0.5, 0.1, 0.0, 0.9, -0.2, 0.0]);
    }

    #[test]
    fn stereo_merges_channels() {
        let l = [0.2, 0.2, 0.0, 0.0];
        let r = [-0.7, 0.0, 0.0, 0.4];
        assert_eq!(peaks(&l, Some(&r), 2), vec![-0.7, 0.2, 0.0, 0.4]);
    }

    #[test]
    fn empty_and_zero_bucket() {
        assert!(peaks(&[], None, 256).is_empty());
        assert_eq!(peaks(&[0.5, -0.5], None, 0).len(), 4);
    }
}
