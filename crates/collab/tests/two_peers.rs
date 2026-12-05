//! Two real peers on loopback (no relays, no internet): session edits flow
//! both ways over gossip, and audio files are fetched over iroh-blobs.

use std::time::{Duration, Instant};

use bytes::Bytes;
use daw_collab::{
    model::{Change, LoopRegion, Param},
    Collab, CollabEvent,
};
use iroh::{endpoint::presets, Endpoint, RelayMode};
use tokio::sync::mpsc::UnboundedReceiver;

async fn local_endpoint() -> Endpoint {
    let ep = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        // Loopback: no internet, and the macOS app firewall stays out of it.
        .bind_addr(std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .bind()
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while ep.addr().ip_addrs().next().is_none() {
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    ep
}

async fn expect<T>(
    rx: &mut UnboundedReceiver<CollabEvent>,
    what: &str,
    mut pick: impl FnMut(&CollabEvent) -> Option<T>,
) -> T {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let ev = rx.recv().await.expect("events closed");
            if let Some(t) = pick(&ev) {
                return t;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// A fake "audio file" big enough to need several blob chunks.
fn fake_audio(seed: u8, len: usize) -> Bytes {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect::<Vec<u8>>().into()
}

#[tokio::test(flavor = "multi_thread")]
async fn session_and_audio_sync_between_two_peers() {
    let (a, mut a_rx) = Collab::start(local_endpoint().await, None).await.unwrap();

    // A builds some session state before B exists.
    let drums = fake_audio(1, 300_000);
    let drums_id = a.add_track("drums.wav", drums.clone()).await.unwrap();
    a.set_param(drums_id, Param::Volume(0.5)).await.unwrap();
    a.set_loop(LoopRegion { start_seconds: 2.0, end_seconds: 6.0, enabled: true }).await.unwrap();
    a.set_transport(true, 1.0, 1_000_000).await.unwrap();

    // B joins late and catches up: track (with params), audio, loop, transport.
    let (b, mut b_rx) = Collab::start(local_endpoint().await, Some(a.ticket())).await.unwrap();
    let vol = expect(&mut b_rx, "TrackAdded on B", |e| match e {
        CollabEvent::Change(Change::TrackAdded { info, volume, .. }) if info.id == drums_id => Some(*volume),
        _ => None,
    })
    .await;
    assert_eq!(vol, 0.5);
    let got = expect(&mut b_rx, "drums audio on B", |e| match e {
        CollabEvent::TrackAudio { id, bytes } if *id == drums_id => Some(bytes.clone()),
        CollabEvent::FetchFailed { error, .. } => panic!("fetch failed: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(got, drums, "byte-identical file via iroh-blobs");

    // B edits; A sees it.
    b.set_param(drums_id, Param::Pan(-1.0)).await.unwrap();
    expect(&mut a_rx, "pan on A", |e| match e {
        CollabEvent::Change(Change::Param { param: Param::Pan(p), .. }) if *p == -1.0 => Some(()),
        _ => None,
    })
    .await;

    // B shares a file; A fetches it from B (B's address comes from its Hello).
    let bass = fake_audio(2, 120_000);
    let bass_id = b.add_track("bass.wav", bass.clone()).await.unwrap();
    let got = expect(&mut a_rx, "bass audio on A", |e| match e {
        CollabEvent::TrackAudio { id, bytes } if *id == bass_id => Some(bytes.clone()),
        CollabEvent::FetchFailed { error, .. } => panic!("fetch failed: {error}"),
        _ => None,
    })
    .await;
    assert_eq!(got, bass);

    // B stops the shared transport; A follows.
    b.set_transport(false, 4.25, 1_005_000).await.unwrap();
    let t = expect(&mut a_rx, "transport on A", |e| match e {
        CollabEvent::Change(Change::Transport(t)) if !t.playing => Some(*t),
        _ => None,
    })
    .await;
    assert_eq!(t.anchor_seconds, 4.25);

    // Replicas converge.
    let deadline = Instant::now() + Duration::from_secs(10);
    while a.session() != b.session() {
        assert!(Instant::now() < deadline, "sessions did not converge");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(a.session().tracks().count(), 2);

    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}
