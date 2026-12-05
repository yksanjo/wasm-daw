//! The shared session as a state-based CRDT. No networking, no engine.
//!
//! - Tracks are add-only and identified by `(author, n)`, so concurrent adds
//!   never collide.
//! - Per-track volume/pan/mute, the loop region and the transport are
//!   last-writer-wins registers ordered by Lamport [`Stamp`].
//! - **Solo is deliberately not shared.** It's a personal monitoring tool, so
//!   each peer keeps it in its own engine.
//! - The transport is *state*, not commands: `{playing, anchor_seconds,
//!   anchor_wall_ms}`. Every peer derives the same playhead from the wall
//!   clock, so late joiners start at the right place automatically.
//!
//! Positions are in seconds, because peers may run at different sample rates.

use std::collections::BTreeMap;

use iroh_base::EndpointId;
use serde::{Deserialize, Serialize};

pub const MAX_TRACKS: usize = 16;
pub const MAX_NAME_LEN: usize = 128;
/// Upper bound for a shared audio file (encoded bytes).
pub const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
pub struct Stamp {
    pub counter: u64,
    pub author: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TrackId {
    pub author: u64,
    pub n: u32,
}

/// Last-writer-wins register.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lww<T> {
    pub value: T,
    pub stamp: Stamp,
}

impl<T: PartialEq> Lww<T> {
    pub fn new(value: T) -> Self {
        Self { value, stamp: Stamp::default() }
    }

    /// Returns true if the visible value changed.
    pub fn set(&mut self, value: T, stamp: Stamp) -> bool {
        if stamp > self.stamp {
            let changed = self.value != value;
            self.value = value;
            self.stamp = stamp;
            changed
        } else {
            false
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackInfo {
    pub id: TrackId,
    pub name: String,
    /// BLAKE3 hash of the original encoded file (its iroh-blobs address).
    pub blob: [u8; 32],
    pub size: u64,
    /// Endpoint that added the track; always has the blob.
    pub owner: EndpointId,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Param {
    Volume(f32),
    Pan(f32),
    Mute(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Params {
    pub volume: Lww<f32>,
    pub pan: Lww<f32>,
    pub mute: Lww<bool>,
}

impl Default for Params {
    fn default() -> Self {
        Self { volume: Lww::new(1.0), pan: Lww::new(0.0), mute: Lww::new(false) }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct TrackSlot {
    /// `None` while we've seen parameter edits but not yet the AddTrack
    /// (gossip doesn't guarantee ordering between messages).
    info: Option<TrackInfo>,
    params: Params,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Transport {
    pub playing: bool,
    pub anchor_seconds: f64,
    pub anchor_wall_ms: u64,
}

impl Transport {
    /// Playhead at wall-clock time `wall_ms`.
    pub fn position_at(&self, wall_ms: u64) -> f64 {
        if self.playing {
            self.anchor_seconds + wall_ms.saturating_sub(self.anchor_wall_ms) as f64 / 1000.0
        } else {
            self.anchor_seconds
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LoopRegion {
    pub start_seconds: f64,
    pub end_seconds: f64,
    pub enabled: bool,
}

/// An edit to the session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Op {
    AddTrack(TrackInfo),
    SetParam { track: TrackId, param: Param, stamp: Stamp },
    SetTransport { transport: Transport, stamp: Stamp },
    SetLoop { region: LoopRegion, stamp: Stamp },
}

impl Op {
    pub fn counter(&self) -> u64 {
        match self {
            Op::AddTrack(_) => 0,
            Op::SetParam { stamp, .. } | Op::SetTransport { stamp, .. } | Op::SetLoop { stamp, .. } => {
                stamp.counter
            }
        }
    }
}

/// A visible change, for the UI and the audio engine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Change {
    /// Includes current parameters (edits may have arrived first).
    TrackAdded { info: TrackInfo, volume: f32, pan: f32, mute: bool },
    Param { track: TrackId, param: Param },
    Transport(Transport),
    Loop(LoopRegion),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Session {
    tracks: BTreeMap<TrackId, TrackSlot>,
    transport: Lww<Transport>,
    loop_region: Lww<LoopRegion>,
}

impl Default for Lww<Transport> {
    fn default() -> Self {
        Lww::new(Transport::default())
    }
}

impl Default for Lww<LoopRegion> {
    fn default() -> Self {
        Lww::new(LoopRegion::default())
    }
}

impl Session {
    /// Apply an edit. Returns the visible change, if any. Invalid edits are
    /// ignored, so a bad peer can't poison the session.
    pub fn apply(&mut self, op: &Op) -> Option<Change> {
        match op {
            Op::AddTrack(info) => {
                if info.name.chars().count() > MAX_NAME_LEN || info.size > MAX_FILE_BYTES {
                    return None;
                }
                let known = self.tracks.values().filter(|t| t.info.is_some()).count();
                let slot = self.tracks.get(&info.id);
                if slot.is_some_and(|s| s.info.is_some()) {
                    return None; // add-only: first add is final
                }
                if known >= MAX_TRACKS {
                    return None;
                }
                let slot = self.tracks.entry(info.id).or_insert_with(|| TrackSlot {
                    info: None,
                    params: Params::default(),
                });
                slot.info = Some(info.clone());
                let p = slot.params;
                Some(Change::TrackAdded {
                    info: info.clone(),
                    volume: p.volume.value,
                    pan: p.pan.value,
                    mute: p.mute.value,
                })
            }
            Op::SetParam { track, param, stamp } => {
                let param = sanitize(*param)?;
                if !self.tracks.contains_key(track) && self.tracks.len() >= 4 * MAX_TRACKS {
                    return None; // bound ghost slots
                }
                let slot = self.tracks.entry(*track).or_insert_with(|| TrackSlot {
                    info: None,
                    params: Params::default(),
                });
                let changed = match param {
                    Param::Volume(v) => slot.params.volume.set(v, *stamp),
                    Param::Pan(v) => slot.params.pan.set(v, *stamp),
                    Param::Mute(v) => slot.params.mute.set(v, *stamp),
                };
                (changed && slot.info.is_some()).then_some(Change::Param { track: *track, param })
            }
            Op::SetTransport { transport, stamp } => {
                if !transport.anchor_seconds.is_finite() || transport.anchor_seconds < 0.0 {
                    return None;
                }
                self.transport.set(*transport, *stamp).then_some(Change::Transport(*transport))
            }
            Op::SetLoop { region, stamp } => {
                let ok = region.start_seconds.is_finite()
                    && region.end_seconds.is_finite()
                    && region.start_seconds >= 0.0
                    && region.end_seconds > region.start_seconds;
                if !ok {
                    return None;
                }
                self.loop_region.set(*region, *stamp).then_some(Change::Loop(*region))
            }
        }
    }

    /// The whole session expressed as edits (used to merge replicas).
    pub fn to_ops(&self) -> Vec<Op> {
        let mut ops = Vec::new();
        for (id, slot) in &self.tracks {
            // Parameters first, then the add: the receiver's TrackAdded then
            // already carries final values, with no default-then-correct glitch.
            let p = slot.params;
            for (param, stamp) in [
                (Param::Volume(p.volume.value), p.volume.stamp),
                (Param::Pan(p.pan.value), p.pan.stamp),
                (Param::Mute(p.mute.value), p.mute.stamp),
            ] {
                if stamp != Stamp::default() {
                    ops.push(Op::SetParam { track: *id, param, stamp });
                }
            }
            if let Some(info) = &slot.info {
                ops.push(Op::AddTrack(info.clone()));
            }
        }
        if self.transport.stamp != Stamp::default() {
            ops.push(Op::SetTransport { transport: self.transport.value, stamp: self.transport.stamp });
        }
        if self.loop_region.stamp != Stamp::default() {
            ops.push(Op::SetLoop { region: self.loop_region.value, stamp: self.loop_region.stamp });
        }
        ops
    }

    /// Merge another replica; returns the visible changes.
    pub fn merge(&mut self, other: &Session) -> Vec<Change> {
        other.to_ops().iter().filter_map(|op| self.apply(op)).collect()
    }

    /// Complete tracks in a stable order (same on every peer).
    pub fn tracks(&self) -> impl Iterator<Item = (&TrackInfo, &Params)> {
        self.tracks.values().filter_map(|s| s.info.as_ref().map(|i| (i, &s.params)))
    }

    pub fn track(&self, id: TrackId) -> Option<(&TrackInfo, &Params)> {
        self.tracks.get(&id).and_then(|s| s.info.as_ref().map(|i| (i, &s.params)))
    }

    pub fn transport(&self) -> Transport {
        self.transport.value
    }

    pub fn loop_region(&self) -> LoopRegion {
        self.loop_region.value
    }

    pub fn max_counter(&self) -> u64 {
        self.to_ops().iter().map(Op::counter).max().unwrap_or(0)
    }
}

fn sanitize(p: Param) -> Option<Param> {
    match p {
        Param::Volume(v) if v.is_finite() => Some(Param::Volume(v.clamp(0.0, 2.0))),
        Param::Pan(v) if v.is_finite() => Some(Param::Pan(v.clamp(-1.0, 1.0))),
        Param::Mute(m) => Some(Param::Mute(m)),
        _ => None,
    }
}

/// First 8 bytes of an endpoint id; used as the Lamport tie-breaker.
pub fn author_tag(id: &EndpointId) -> u64 {
    let b = id.as_bytes();
    u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

#[derive(Clone, Copy, Debug)]
pub struct Clock {
    counter: u64,
    author: u64,
}

impl Clock {
    pub fn new(author: u64) -> Self {
        Self { counter: 0, author }
    }
    pub fn tick(&mut self) -> Stamp {
        self.counter += 1;
        Stamp { counter: self.counter, author: self.author }
    }
    pub fn observe(&mut self, counter: u64) {
        self.counter = self.counter.max(counter);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh_base::SecretKey;

    fn st(counter: u64, author: u64) -> Stamp {
        Stamp { counter, author }
    }

    fn info(author: u64, n: u32) -> TrackInfo {
        TrackInfo {
            id: TrackId { author, n },
            name: format!("t{n}"),
            blob: [n as u8; 32],
            size: 10,
            owner: SecretKey::from_bytes(&[author as u8; 32]).public(),
        }
    }

    fn vol(author: u64, n: u32, v: f32, stamp: Stamp) -> Op {
        Op::SetParam { track: TrackId { author, n }, param: Param::Volume(v), stamp }
    }

    #[test]
    fn add_track_reports_params_that_arrived_first() {
        let mut s = Session::default();
        assert_eq!(s.apply(&vol(1, 0, 0.5, st(3, 1))), None, "track unknown yet");
        match s.apply(&Op::AddTrack(info(1, 0))) {
            Some(Change::TrackAdded { volume, .. }) => assert_eq!(volume, 0.5),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(s.apply(&Op::AddTrack(info(1, 0))), None, "duplicate add ignored");
    }

    #[test]
    fn lww_params_and_value_sanitizing() {
        let mut s = Session::default();
        s.apply(&Op::AddTrack(info(1, 0)));
        assert!(s.apply(&vol(1, 0, 0.3, st(2, 1))).is_some());
        assert!(s.apply(&vol(1, 0, 0.9, st(1, 9))).is_none(), "older stamp loses");
        assert_eq!(
            s.apply(&vol(1, 0, 50.0, st(5, 1))),
            Some(Change::Param { track: TrackId { author: 1, n: 0 }, param: Param::Volume(2.0) })
        );
        assert!(s.apply(&vol(1, 0, f32::NAN, st(6, 1))).is_none());
    }

    #[test]
    fn replicas_converge_regardless_of_order() {
        let ops = [
            Op::AddTrack(info(1, 0)),
            Op::AddTrack(info(2, 0)),
            vol(1, 0, 0.2, st(4, 2)),
            vol(1, 0, 0.7, st(4, 1)), // concurrent: author 2 wins
            Op::SetParam { track: TrackId { author: 2, n: 0 }, param: Param::Mute(true), stamp: st(2, 1) },
            Op::SetTransport {
                transport: Transport { playing: true, anchor_seconds: 3.0, anchor_wall_ms: 1000 },
                stamp: st(7, 1),
            },
            Op::SetLoop {
                region: LoopRegion { start_seconds: 1.0, end_seconds: 5.0, enabled: true },
                stamp: st(1, 2),
            },
        ];
        let mut fwd = Session::default();
        let mut rev = Session::default();
        ops.iter().for_each(|o| {
            fwd.apply(o);
        });
        ops.iter().rev().for_each(|o| {
            rev.apply(o);
        });
        assert_eq!(fwd, rev);
        assert_eq!(fwd.track(TrackId { author: 1, n: 0 }).unwrap().1.volume.value, 0.2);

        let mut merged = Session::default();
        merged.merge(&fwd);
        assert_eq!(merged, fwd);
        assert!(merged.merge(&fwd).is_empty(), "merge is idempotent");
    }

    #[test]
    fn transport_position_follows_wall_clock() {
        let t = Transport { playing: true, anchor_seconds: 10.0, anchor_wall_ms: 5_000 };
        assert_eq!(t.position_at(7_500), 12.5);
        assert_eq!(t.position_at(4_000), 10.0, "never before the anchor");
        let paused = Transport { playing: false, ..t };
        assert_eq!(paused.position_at(99_999), 10.0);
    }

    #[test]
    fn rejects_invalid_session_edits() {
        let mut s = Session::default();
        let bad_loop = LoopRegion { start_seconds: 5.0, end_seconds: 5.0, enabled: true };
        assert!(s.apply(&Op::SetLoop { region: bad_loop, stamp: st(1, 1) }).is_none());
        let bad_t = Transport { playing: true, anchor_seconds: f64::NAN, anchor_wall_ms: 0 };
        assert!(s.apply(&Op::SetTransport { transport: bad_t, stamp: st(1, 1) }).is_none());
        for n in 0..MAX_TRACKS as u32 {
            assert!(s.apply(&Op::AddTrack(info(1, n))).is_some());
        }
        assert!(s.apply(&Op::AddTrack(info(1, 99))).is_none(), "track limit");
    }

    #[test]
    fn full_session_fits_in_one_gossip_message() {
        let mut s = Session::default();
        for n in 0..MAX_TRACKS as u32 {
            let mut i = info(1, n);
            i.name = "x".repeat(MAX_NAME_LEN);
            s.apply(&Op::AddTrack(i));
            s.apply(&vol(1, n, 0.5, st(u32::MAX as u64, u64::MAX)));
        }
        let len = postcard::to_stdvec(&s).unwrap().len();
        assert!(len < 16 * 1024, "{len} bytes");
    }
}
