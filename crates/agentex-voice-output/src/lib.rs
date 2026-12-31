//! Spanish and English speech for the desktop app: text in, sound out, all on this Mac.
//!
//! [`Model`] downloads Pocket TTS once; [`Speaker`] then says text as it
//! arrives, without the network. See the crate's `README.md` for how to use it
//! from the app, the model's terms and what was measured.

mod english;
mod error;
mod model;
mod output;
mod pocket;
mod reference;
mod speaker;
mod spoken;
mod text;

pub use error::{Error, Result};
pub use model::{ATTRIBUTION, EN_ATTRIBUTION, GEORGE_ATTRIBUTION, Model, VoiceName};
pub use pocket::SAMPLE_RATE;
pub use speaker::{Event, Events, Speaker, State, Turn, TurnId};

/// For the tests of the app: a [`Speaker`] over a stand-in for the model and
/// for the sound output.
#[doc(hidden)]
pub mod parts {
    pub use crate::output::Output;
    pub use crate::speaker::{Sound, Voice};
}

/// Says `text` into memory instead of the speakers, for tests and
/// measurements: blocks until it is all done, calling `audio` with each piece.
#[doc(hidden)]
pub fn render(model: &Model, texts: &[&str], mut audio: impl FnMut(usize, &[f32])) -> Result<()> {
    use speaker::Voice as _;
    output::hurry();
    let mut voice = pocket::Pocket::load(model)?;
    for (i, text) in texts.iter().enumerate() {
        for sentence in text::Sentences::new(model.english).finish(text) {
            voice.speak(&sentence, &mut |samples| {
                audio(i, samples);
                true
            })?;
        }
    }
    Ok(())
}
