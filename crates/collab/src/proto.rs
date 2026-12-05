//! Signed gossip messages. Gossip relays messages through other peers, so
//! authorship comes from an ed25519 signature by the author's endpoint key.

use iroh_base::{EndpointAddr, EndpointId, SecretKey, Signature};
use serde::{Deserialize, Serialize};

use crate::model::{author_tag, Op, Session, MAX_NAME_LEN};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Msg {
    Op(Op),
    /// Full replica, sent to new neighbours.
    State(Session),
    /// Name and dialing address (so peers can fetch blobs from us).
    Hello { name: String, addr: EndpointAddr },
}

#[derive(Serialize, Deserialize)]
struct Body {
    /// Makes repeated identical messages unique (gossip de-duplicates).
    seq: u64,
    msg: Msg,
}

#[derive(Serialize, Deserialize)]
struct Signed {
    from: EndpointId,
    body: Vec<u8>,
    sig: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    Malformed,
    BadSignature,
    /// The message claims authorship (stamp, track id, owner, addr) for
    /// someone other than the signer.
    Impersonation,
}

pub fn encode(secret: &SecretKey, seq: u64, msg: &Msg) -> Vec<u8> {
    let body = postcard::to_stdvec(&Body { seq, msg: msg.clone() }).expect("serializable");
    let sig = secret.sign(&body).to_bytes().to_vec();
    postcard::to_stdvec(&Signed { from: secret.public(), body, sig }).expect("serializable")
}

pub fn decode(bytes: &[u8]) -> Result<(EndpointId, Msg), DecodeError> {
    let s: Signed = postcard::from_bytes(bytes).map_err(|_| DecodeError::Malformed)?;
    let sig: [u8; 64] = s.sig.as_slice().try_into().map_err(|_| DecodeError::Malformed)?;
    s.from
        .verify(&s.body, &Signature::from_bytes(&sig))
        .map_err(|_| DecodeError::BadSignature)?;
    let body: Body = postcard::from_bytes(&s.body).map_err(|_| DecodeError::Malformed)?;
    let tag = author_tag(&s.from);
    let honest = match &body.msg {
        Msg::Op(Op::AddTrack(info)) => info.owner == s.from && info.id.author == tag,
        Msg::Op(Op::SetParam { stamp, .. })
        | Msg::Op(Op::SetTransport { stamp, .. })
        | Msg::Op(Op::SetLoop { stamp, .. }) => stamp.author == tag,
        Msg::Hello { name, addr } => addr.id == s.from && name.chars().count() <= MAX_NAME_LEN,
        Msg::State(_) => true, // contains others' stamps by design
    };
    if !honest {
        return Err(DecodeError::Impersonation);
    }
    Ok((s.from, body.msg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Param, Stamp, TrackId};

    #[test]
    fn round_trip_and_impersonation() {
        let me = SecretKey::generate();
        let other = SecretKey::generate();
        let ok = Msg::Op(Op::SetParam {
            track: TrackId { author: 1, n: 0 },
            param: Param::Mute(true),
            stamp: Stamp { counter: 1, author: author_tag(&me.public()) },
        });
        assert_eq!(decode(&encode(&me, 1, &ok)).unwrap(), (me.public(), ok));

        let forged = Msg::Hello { name: "x".into(), addr: EndpointAddr::new(other.public()) };
        assert_eq!(decode(&encode(&me, 2, &forged)), Err(DecodeError::Impersonation));

        let mut bytes = encode(&me, 3, &Msg::State(Session::default()));
        let n = bytes.len();
        bytes[n - 70] ^= 0xff;
        assert!(decode(&bytes).is_err());
    }
}
