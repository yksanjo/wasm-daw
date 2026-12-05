//! Collaboration layer for the DAW, built on iroh.
//!
//! The audio engine (`daw-engine`) knows nothing about networking. This crate
//! keeps a shared [`model::Session`] in sync between peers and tells the host
//! what changed. The host (the web UI) turns those changes into engine
//! commands.
//!
//! ```text
//!   peer A                                   peer B
//!   UI ── edit ──► Collab ═══ iroh-gossip ═══► Collab ── Change ──► UI ──► engine
//!                    ║                          ▲
//!                    ╚═══ iroh-blobs (audio) ═══╝  fetched by BLAKE3 hash
//! ```

pub mod model;
pub mod proto;
pub mod ticket;

#[cfg(feature = "net")]
pub mod net;

#[cfg(feature = "net")]
pub use net::{Collab, CollabEvent};
pub use ticket::SessionTicket;
