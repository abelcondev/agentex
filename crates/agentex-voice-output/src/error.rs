use std::fmt;

/// Why speech could not be set up or played. `Clone`, so it can travel in an
/// [`Event`](crate::Event); the messages are meant to be shown as they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The model has not been downloaded: offer [`Model::install`](crate::Model::install).
    ModelMissing,
    /// The files are there but don't load. Installing again replaces the
    /// damaged ones.
    ModelDamaged(String),
    /// The download failed; nothing partial is left behind.
    Download(String),
    /// The model failed while speaking.
    Synthesis(String),
    /// The sound output could not be opened, or stopped responding.
    Output(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModelMissing => write!(f, "the voice model is not downloaded"),
            Self::ModelDamaged(why) => write!(f, "the voice model could not be loaded: {why}"),
            Self::Download(why) => write!(f, "could not download the voice model: {why}"),
            Self::Synthesis(why) => write!(f, "could not synthesize speech: {why}"),
            Self::Output(why) => write!(f, "could not play audio: {why}"),
        }
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;
