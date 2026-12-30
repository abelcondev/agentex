use std::fmt;

/// Why voice input could not start or had to stop. The text is fit to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The model has not been downloaded: offer [`crate::ModelStore::download`].
    ModelMissing,
    /// The model file is there but would not load: remove it and download it again.
    ModelInvalid(String),
    /// The user (or a device policy) denied the microphone. macOS asks only
    /// once: from then on it is changed in System Settings.
    PermissionDenied,
    /// No microphone, or it went away while in use.
    Microphone(String),
    /// The model failed on this audio.
    Recognition(String),
    /// The download stopped. What arrived is kept, so a retry resumes it.
    Download(String),
    /// The model is already being downloaded, here or in another agentex.
    DownloadBusy,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::ModelMissing => f.write_str("the speech model is not downloaded"),
            Error::ModelInvalid(e) => write!(f, "the speech model could not be loaded: {e}"),
            Error::PermissionDenied => f.write_str(
                "microphone access is denied: allow it in System Settings › Privacy & Security › Microphone",
            ),
            Error::Microphone(e) => write!(f, "the microphone is not available: {e}"),
            Error::Recognition(e) => write!(f, "speech recognition failed: {e}"),
            Error::Download(e) => write!(f, "the speech model download failed: {e}"),
            Error::DownloadBusy => f.write_str("the speech model is already being downloaded"),
        }
    }
}

impl std::error::Error for Error {}
