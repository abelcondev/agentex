//! Parakeet through transcribe.cpp, behind a trait so that sessions can be
//! tested without a model.

use crate::{Error, ModelStore};
use transcribe_cpp::{Model, RunOptions, Session, SessionOptions};

/// Turns audio into text. Lives on the inference thread.
pub trait Recognizer: Send {
    /// The text of `pcm` (16 kHz mono), empty when nothing was said.
    fn transcribe(&mut self, pcm: &[f32]) -> Result<String, Error>;
}

/// Loads a [`Recognizer`], once, when it is first needed.
pub trait Engine: Send + Sync + 'static {
    /// Fails, without loading anything, when [`Engine::load`] cannot work.
    fn check(&self) -> Result<(), Error>;
    /// Called on the inference thread.
    fn load(&self) -> Result<Box<dyn Recognizer>, Error>;
}

impl Engine for ModelStore {
    fn check(&self) -> Result<(), Error> {
        if self.is_ready() {
            Ok(())
        } else {
            Err(Error::ModelMissing)
        }
    }

    fn load(&self) -> Result<Box<dyn Recognizer>, Error> {
        self.check()?;
        transcribe_cpp::disable_logging();
        // Listing the devices is what first touches the GPU.
        transcribe_cpp::devices();
        crate::worker::free_at_exit();
        let invalid = |e: transcribe_cpp::Error| Error::ModelInvalid(e.to_string());
        let model = Model::load(self.path()).map_err(invalid)?;
        // The decoder runs many tiny steps on the CPU. With several threads,
        // each step waits for all of them to be scheduled: while something
        // else compiles, that made it ten times slower. Idle, one is as fast.
        let options = SessionOptions {
            n_threads: 1,
            ..SessionOptions::default()
        };
        let mut parakeet = Parakeet {
            session: model.session_with(&options).map_err(invalid)?,
        };
        // The first run compiles the GPU programs (about half a second): do
        // it now, not on the user's first words.
        parakeet.transcribe(&[0.0; 16_000])?;
        Ok(Box::new(parakeet))
    }
}

struct Parakeet {
    /// Keeps the model alive.
    session: Session,
}

impl Recognizer for Parakeet {
    fn transcribe(&mut self, pcm: &[f32]) -> Result<String, Error> {
        // The language is detected: Parakeet v3 takes no hint.
        match self.session.run(pcm, &RunOptions::default()) {
            Ok(t) => Ok(t.text.trim().to_string()),
            Err(e) => match e.partial() {
                Some(t) => Ok(t.text.trim().to_string()),
                None => Err(Error::Recognition(e.to_string())),
            },
        }
    }
}
