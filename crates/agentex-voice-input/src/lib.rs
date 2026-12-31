//! Local speech recognition for the desktop app: microphone capture, speech
//! boundaries and live text, with Parakeet TDT 0.6B v3 running on this
//! machine. Audio never leaves the process and is never written to disk.
//!
//! [`VoiceInput`] is the app-wide entry point: it owns the model and one
//! inference thread. [`VoiceInput::start`] opens a [`Session`] bound to one
//! chat, with its own [`Events`] stream. Nothing here blocks the caller, needs
//! an async runtime or knows about GPUI. See `README.md` for how to wire it up.

mod audio;
#[cfg(target_os = "macos")]
mod echo;
mod error;
pub mod meter;
mod model;
mod recognizer;
mod resample;
mod segment;
mod session;
mod turns;
mod worker;

pub use audio::{Microphone, Sink, SystemMicrophone};
#[cfg(target_os = "macos")]
pub use echo::EchoCancellingMicrophone;
pub use error::Error;
pub use model::{Download, DownloadEvent, ModelSpec, ModelStatus, ModelStore, PARAKEET_V3};
pub use recognizer::{Engine, Recognizer};
pub use session::{Event, Events, Mode, Options, Session, State, VoiceInput};

/// The sample rate recognition works at, in Hz.
pub const SAMPLE_RATE: u32 = 16_000;

/// Standalone fillers often produced by noise. Keep these editable in
/// conversation mode. Dictation never uses this policy.
pub fn interjection(text: &str) -> bool {
    let normalized: String = text
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    matches!(
        normalized.as_str(),
        "mmhmm"
            | "mhm"
            | "mmhm"
            | "hmm"
            | "mmm"
            | "mm"
            | "oh"
            | "yeah"
            | "ohyeah"
            | "well"
            | "uh"
            | "uhhuh"
            | "um"
            | "ah"
            | "eh"
            | "ajá"
    )
}
