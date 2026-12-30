//! Spanish speech for the desktop app: text in, sound out, all on this Mac.
//!
//! [`Model`] downloads Pocket TTS once; [`Speaker`] then says text as it
//! arrives, without the network. See the crate's `README.md` for how to use it
//! from the app, the model's terms and what was measured.

mod error;
mod model;
mod output;
mod pocket;
mod speaker;
mod spoken;
mod text;

pub use error::{Error, Result};
pub use model::{ATTRIBUTION, DOWNLOAD_BYTES, Model};
pub use pocket::SAMPLE_RATE;
pub use speaker::{Event, Events, Speaker, State, Turn, TurnId};

/// Says `text` into memory instead of the speakers, for tests and
/// measurements: blocks until it is all done, calling `audio` with each piece.
#[doc(hidden)]
pub fn render(model: &Model, texts: &[&str], mut audio: impl FnMut(usize, &[f32])) -> Result<()> {
    use speaker::Voice as _;
    output::hurry();
    let mut voice = pocket::Pocket::load(model)?;
    for (i, text) in texts.iter().enumerate() {
        for sentence in text::Sentences::default().finish(text) {
            voice.speak(&sentence, &mut |samples| {
                audio(i, samples);
                true
            })?;
        }
    }
    Ok(())
}
