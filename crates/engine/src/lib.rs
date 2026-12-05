//! `daw-engine`: a small, platform-independent, real-time-safe audio engine.
//!
//! The crate has no web, wasm or OS-audio dependencies. A host (AudioWorklet,
//! CPAL callback, nih-plug plugin, ...) owns an [`Engine`], feeds it
//! [`Command`]s between blocks, and calls [`Engine::process`] once per block.
//!
//! # Real-time contract
//! [`Engine::process`] and [`Engine::apply`] never allocate, lock, or log.
//! All allocation happens in [`Engine::add_track`] (when the samples are
//! handed over), which the host must call outside the time-critical path
//! or accept a one-off cost. `tests/no_alloc.rs` enforces this.

mod biquad;
mod compressor;
mod engine;
mod eq;
mod error;
mod mixer;
mod pan;
mod peaks;
mod pitch;
mod resample;
mod smoother;
mod track;
mod transport;

pub use biquad::{Coeffs, State as BiquadState};
pub use compressor::{Compressor, CompressorParams};
pub use eq::{Eq, EqBand, EQ_BANDS, EQ_DEFAULTS, EQ_MAX_GAIN_DB};
pub use engine::{Command, Engine, DEFAULT_SMOOTHING_MS};
pub use error::EngineError;
pub use mixer::{Mixer, MAX_TRACKS, MAX_VOLUME};
pub use pan::equal_power_gains;
pub use peaks::peaks;
pub use pitch::{correct_pitch, detect_pitch, scale_mask, PitchSettings, PitchTrack, Scale};
pub use resample::resample;
pub use smoother::Smoothed;
pub use track::Track;
pub use transport::Transport;
