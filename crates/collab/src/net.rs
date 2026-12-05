//! The networked session: iroh-gossip carries edits, iroh-blobs carries the
//! audio files. Runs natively and in the browser (main thread; an
//! AudioWorklet can't open network connections).

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

use anyhow::{ensure, Result};
use bytes::Bytes;
use iroh::{address_lookup::MemoryLookup, protocol::Router, Endpoint, EndpointAddr, SecretKey};
use iroh_base::EndpointId;
use iroh_blobs::{api::Store, store::mem::MemStore, BlobsProtocol, Hash};
use iroh_gossip::{Event, Gossip, GossipReceiver, GossipSender, TopicId, ALPN as GOSSIP_ALPN};
use n0_future::StreamExt;
use tokio::sync::mpsc;

use crate::{
    model::{
        author_tag, Change, Clock, LoopRegion, Op, Param, Session, TrackId, TrackInfo, Transport,
        MAX_FILE_BYTES, MAX_NAME_LEN,
    },
    proto::{self, Msg},
    ticket::SessionTicket,
};

/// Gossip's default limit is small; a full session snapshot can reach a few KB.
const MAX_GOSSIP_MESSAGE: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub enum CollabEvent {
    /// Apply to the UI and engine.
    Change(Change),
    /// The audio file for a track is available locally (added here, or
    /// fetched from a peer). Decode it and add it to the engine.
    TrackAudio { id: TrackId, bytes: Bytes },
    FetchFailed { id: TrackId, error: String },
    PeerUp { peer: EndpointId },
    PeerDown { peer: EndpointId },
    Name { peer: EndpointId, name: String },
}

struct Inner {
    session: Session,
    clock: Clock,
    seq: u64,
    next_track: u32,
    name: String,
    neighbors: BTreeSet<EndpointId>,
}

struct Shared {
    secret: SecretKey,
    endpoint: Endpoint,
    sender: GossipSender,
    store: Store,
    lookup: MemoryLookup,
    inner: Mutex<Inner>,
    events: mpsc::UnboundedSender<CollabEvent>,
}

impl Shared {
    fn emit(&self, ev: CollabEvent) {
        let _ = self.events.send(ev);
    }

    fn sign(&self, inner: &mut Inner, msg: &Msg) -> Bytes {
        inner.seq += 1;
        proto::encode(&self.secret, inner.seq, msg).into()
    }

    /// Apply a local edit, report it, and broadcast it.
    async fn local_op(&self, make: impl FnOnce(&mut Inner) -> Op) -> Result<()> {
        let bytes = {
            let mut inner = self.inner.lock().unwrap();
            let op = make(&mut inner);
            if let Some(change) = inner.session.apply(&op) {
                self.emit(CollabEvent::Change(change));
            }
            self.sign(&mut inner, &Msg::Op(op))
        };
        self.sender.broadcast(bytes).await?;
        Ok(())
    }
}

pub struct Collab {
    shared: Arc<Shared>,
    _mem: MemStore,
    router: Router,
    topic: [u8; 32],
    bootstrap: Vec<EndpointAddr>,
    recv_task: n0_future::task::JoinHandle<()>,
}

impl Collab {
    /// Host a new session (`ticket = None`) or join one.
    pub async fn start(
        endpoint: Endpoint,
        ticket: Option<SessionTicket>,
    ) -> Result<(Self, mpsc::UnboundedReceiver<CollabEvent>)> {
        let mem = MemStore::new();
        let store: Store = (*mem).clone();
        let gossip = Gossip::builder()
            .max_message_size(MAX_GOSSIP_MESSAGE)
            .spawn(endpoint.clone());
        let router = Router::builder(endpoint.clone())
            .accept(GOSSIP_ALPN, gossip.clone())
            .accept(iroh_blobs::ALPN, BlobsProtocol::new(&store, None))
            .spawn();

        let (topic, bootstrap) = match ticket {
            Some(t) => (t.topic, t.peers),
            None => (SecretKey::generate().to_bytes(), Vec::new()), // random topic
        };
        let lookup = MemoryLookup::new();
        for p in &bootstrap {
            lookup.add_endpoint_info(p.clone());
        }
        endpoint.address_lookup()?.add(lookup.clone());

        let ids = bootstrap.iter().map(|p| p.id).collect();
        let (sender, receiver) = gossip.subscribe(TopicId::from_bytes(topic), ids).await?.split();

        let secret = endpoint.secret_key().clone();
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                session: Session::default(),
                clock: Clock::new(author_tag(&secret.public())),
                seq: 0,
                next_track: 0,
                name: String::new(),
                neighbors: BTreeSet::new(),
            }),
            secret,
            endpoint,
            sender,
            store,
            lookup,
            events: tx,
        });
        let recv_task = n0_future::task::spawn(receive_loop(shared.clone(), receiver));
        Ok((Self { shared, _mem: mem, router, topic, bootstrap, recv_task }, rx))
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.shared.endpoint
    }

    pub fn ticket(&self) -> SessionTicket {
        let mut peers = vec![self.shared.endpoint.addr()];
        peers.extend(self.bootstrap.iter().take(3).cloned());
        SessionTicket { topic: self.topic, peers }
    }

    pub fn session(&self) -> Session {
        self.shared.inner.lock().unwrap().session.clone()
    }

    /// Share an audio file (original encoded bytes, e.g. a WAV or MP3).
    /// Emits `TrackAdded` and `TrackAudio` locally, like for a remote track.
    pub async fn add_track(&self, name: &str, bytes: Bytes) -> Result<TrackId> {
        ensure!(bytes.len() as u64 <= MAX_FILE_BYTES, "file too large");
        let tag = self.shared.store.add_bytes(bytes.clone()).await?;
        let name: String = name.chars().take(MAX_NAME_LEN).collect();
        let owner = self.shared.endpoint.id();
        let mut id = None;
        self.shared
            .local_op(|inner| {
                let tid = TrackId { author: author_tag(&owner), n: inner.next_track };
                inner.next_track += 1;
                id = Some(tid);
                Op::AddTrack(TrackInfo {
                    id: tid,
                    name,
                    blob: *tag.hash.as_bytes(),
                    size: bytes.len() as u64,
                    owner,
                })
            })
            .await?;
        let id = id.expect("set in closure");
        ensure!(self.session().track(id).is_some(), "track limit reached");
        self.shared.emit(CollabEvent::TrackAudio { id, bytes });
        Ok(id)
    }

    pub async fn set_param(&self, track: TrackId, param: Param) -> Result<()> {
        self.shared
            .local_op(|inner| Op::SetParam { track, param, stamp: inner.clock.tick() })
            .await
    }

    /// Start/stop/seek. `position_seconds` is where playback is (or starts)
    /// at wall-clock time `wall_ms` (ms since the Unix epoch).
    pub async fn set_transport(&self, playing: bool, position_seconds: f64, wall_ms: u64) -> Result<()> {
        let transport = Transport { playing, anchor_seconds: position_seconds.max(0.0), anchor_wall_ms: wall_ms };
        self.shared
            .local_op(|inner| Op::SetTransport { transport, stamp: inner.clock.tick() })
            .await
    }

    pub async fn set_loop(&self, region: LoopRegion) -> Result<()> {
        self.shared
            .local_op(|inner| Op::SetLoop { region, stamp: inner.clock.tick() })
            .await
    }

    pub async fn set_name(&self, name: &str) -> Result<()> {
        let name: String = name.chars().take(MAX_NAME_LEN).collect();
        let bytes = {
            let mut inner = self.shared.inner.lock().unwrap();
            inner.name = name.clone();
            let hello = Msg::Hello { name, addr: self.shared.endpoint.addr() };
            self.shared.sign(&mut inner, &hello)
        };
        self.shared.sender.broadcast(bytes).await?;
        Ok(())
    }

    pub async fn shutdown(self) -> Result<()> {
        self.recv_task.abort();
        self.router.shutdown().await?;
        Ok(())
    }
}

async fn receive_loop(shared: Arc<Shared>, mut receiver: GossipReceiver) {
    while let Some(event) = receiver.next().await {
        match event {
            Ok(Event::Received(m)) => handle_message(&shared, &m.content),
            Ok(Event::NeighborUp(peer)) => {
                shared.emit(CollabEvent::PeerUp { peer });
                let msgs = {
                    let mut inner = shared.inner.lock().unwrap();
                    inner.neighbors.insert(peer);
                    let state = Msg::State(inner.session.clone());
                    let hello = Msg::Hello { name: inner.name.clone(), addr: shared.endpoint.addr() };
                    [shared.sign(&mut inner, &hello), shared.sign(&mut inner, &state)]
                };
                for m in msgs {
                    let _ = shared.sender.broadcast_neighbors(m).await;
                }
            }
            Ok(Event::NeighborDown(peer)) => {
                shared.inner.lock().unwrap().neighbors.remove(&peer);
                shared.emit(CollabEvent::PeerDown { peer });
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
}

fn handle_message(shared: &Arc<Shared>, bytes: &[u8]) {
    let Ok((from, msg)) = proto::decode(bytes) else {
        return;
    };
    let changes = {
        let mut inner = shared.inner.lock().unwrap();
        match msg {
            Msg::Op(op) => {
                inner.clock.observe(op.counter());
                inner.session.apply(&op).into_iter().collect()
            }
            Msg::State(s) => {
                let c = s.max_counter();
                inner.clock.observe(c);
                inner.session.merge(&s)
            }
            Msg::Hello { name, addr } => {
                shared.lookup.add_endpoint_info(addr);
                if !name.is_empty() {
                    shared.emit(CollabEvent::Name { peer: from, name });
                }
                Vec::new()
            }
        }
    };
    for change in changes {
        if let Change::TrackAdded { info, .. } = &change {
            if info.owner != shared.endpoint.id() {
                n0_future::task::spawn(fetch_track(shared.clone(), info.clone()));
            }
        }
        shared.emit(CollabEvent::Change(change));
    }
}

/// Download a track's file from its owner or any neighbour that has it.
async fn fetch_track(shared: Arc<Shared>, info: TrackInfo) {
    let hash = Hash::from_bytes(info.blob);
    let res: Result<Bytes> = async {
        if !shared.store.blobs().has(hash).await? {
            let mut providers = vec![info.owner];
            providers.extend(shared.inner.lock().unwrap().neighbors.iter().copied());
            providers.dedup();
            shared.store.downloader(&shared.endpoint).download(hash, providers).await?;
        }
        Ok(shared.store.blobs().get_bytes(hash).await?)
    }
    .await;
    match res {
        Ok(bytes) => shared.emit(CollabEvent::TrackAudio { id: info.id, bytes }),
        Err(e) => shared.emit(CollabEvent::FetchFailed { id: info.id, error: format!("{e:#}") }),
    }
}
