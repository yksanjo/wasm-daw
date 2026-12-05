use core::fmt;

/// Errors returned by engine operations. `Copy` and allocation-free so they
/// can be produced on the audio thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineError {
    /// The given track index does not exist.
    NoSuchTrack(usize),
    /// [`crate::MAX_TRACKS`] tracks are already loaded.
    TooManyTracks,
    /// Left and right channel buffers have different lengths.
    ChannelLengthMismatch,
    /// A parameter value was NaN or infinite.
    InvalidValue,
    /// Loop end must be strictly greater than loop start.
    InvalidLoopRegion,
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EngineError::NoSuchTrack(i) => write!(f, "no track with index {i}"),
            EngineError::TooManyTracks => write!(f, "track limit reached"),
            EngineError::ChannelLengthMismatch => {
                write!(f, "left and right channels differ in length")
            }
            EngineError::InvalidValue => write!(f, "parameter value is not finite"),
            EngineError::InvalidLoopRegion => write!(f, "loop end must be after loop start"),
        }
    }
}

impl std::error::Error for EngineError {}
