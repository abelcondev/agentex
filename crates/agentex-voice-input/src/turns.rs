//! The audio of a turn while it is being spoken, and how its text is put
//! together.
//!
//! Parakeet v3 is not a streaming model: live text comes from running it
//! again over the open part of the turn. That part is kept short by closing
//! it now and then, preferably in a pause: what was closed is not run again.

use crate::SAMPLE_RATE;
use std::time::Duration;

const SECOND: usize = SAMPLE_RATE as usize;

/// The open part never gets longer. Up to about 20 s the model attends to all
/// of it and takes under 0.3 s on an M4, which is also the longest a cancelled
/// run can hold up the next one.
const LONGEST: usize = 20 * SECOND;
/// When it must be cut, the cut falls in the quietest moment of this stretch.
const CUT_WITHIN: usize = 8 * SECOND;
/// A pause closes the open part once it is this long. Shorter ones stay open:
/// the model punctuates better with the whole sentence.
const PAUSE_CLOSES: usize = 10 * SECOND;
/// Below this the model tends to make words up.
const SHORTEST_PARTIAL: usize = SECOND * 8 / 10;
/// Live text is refreshed at most this often.
const REFRESH: usize = SECOND * 3 / 10;
/// An open part with less voice than this is a knock or a breath, for which the model
/// makes up a "Yeah". A short "no" has about 300 ms.
const LEAST_VOICE: usize = SECOND * 19 / 100;
/// Silence kept after the last word.
const AFTER: usize = SECOND * 3 / 10;

pub(crate) struct Turn {
    pub(crate) id: u64,
    /// The open part.
    audio: Vec<f32>,
    /// How much of it there was when a voice was last heard.
    heard: usize,
    /// How much of it the last partial covered.
    shown: usize,
    /// The stretches of it with a voice: where each ends and its length.
    voice: Vec<(usize, usize)>,
}

impl Turn {
    pub(crate) fn new(id: u64) -> Self {
        Self {
            id,
            audio: Vec::new(),
            heard: 0,
            shown: 0,
            voice: Vec::new(),
        }
    }

    /// Adds `audio`, of which `voice` samples have a voice.
    pub(crate) fn push(&mut self, audio: &[f32], voice: usize) {
        self.audio.extend_from_slice(audio);
        if voice > 0 {
            self.voice.push((self.audio.len(), voice));
            self.heard = self.audio.len();
        }
    }

    fn is_speech(&self) -> bool {
        self.voice.iter().map(|(_, n)| n).sum::<usize>() >= LEAST_VOICE
    }

    /// Whether everything said so far is in closed parts.
    pub(crate) fn is_closed(&self) -> bool {
        self.audio.is_empty()
    }

    /// The audio to refresh the live text with, if there is enough new speech.
    /// `took` is how long the last run took: runs get at most a third of the
    /// time, so a slow Mac shows fewer partials instead of falling behind.
    pub(crate) fn partial(&mut self, took: Duration) -> Option<Vec<f32>> {
        let wait = REFRESH.max((took.as_secs_f64() * 3.0 * SECOND as f64) as usize);
        if self.audio.len() < SHORTEST_PARTIAL
            || !self.is_speech()
            || self.heard <= self.shown
            || self.audio.len() < self.shown + wait
        {
            return None;
        }
        self.shown = self.audio.len();
        Some(self.audio.clone())
    }

    /// The part to close because it is getting too long.
    pub(crate) fn overlong(&mut self) -> Option<Vec<f32>> {
        if self.audio.len() < LONGEST {
            return None;
        }
        let at = quietest(&self.audio, self.audio.len() - CUT_WITHIN);
        let rest = self.audio.split_off(at);
        self.heard = self.heard.saturating_sub(at);
        self.voice.retain_mut(|(end, _)| {
            let kept = *end > at;
            *end = end.saturating_sub(at);
            kept
        });
        self.shown = 0;
        Some(std::mem::replace(&mut self.audio, rest))
    }

    /// The part to close because the speaker paused.
    pub(crate) fn paused(&mut self) -> Option<Vec<f32>> {
        (self.audio.len() >= PAUSE_CLOSES).then(|| self.close())
    }

    /// Everything still open, without the silence at the end. Empty when
    /// it has too little voice to be speech.
    pub(crate) fn close(&mut self) -> Vec<f32> {
        let mut open = std::mem::replace(self, Self::new(self.id));
        if !open.is_speech() {
            return Vec::new();
        }
        open.audio.truncate(open.heard + AFTER);
        open.audio
    }
}

/// The middle of the quietest 200 ms of `audio` after `from`.
fn quietest(audio: &[f32], from: usize) -> usize {
    let window = SECOND / 5;
    let energy = |at: usize| audio[at..at + window].iter().map(|s| s * s).sum::<f32>();
    let quietest = (from..=audio.len() - window)
        .step_by(SECOND / 100)
        .min_by(|a, b| energy(*a).total_cmp(&energy(*b)))
        .unwrap_or(from);
    quietest + window / 2
}

/// Parakeet often punctuates even "Could you?" and "Quiero que." as
/// complete sentences. Prefer lexical cues over its final period.
pub(crate) fn unfinished(text: &str) -> bool {
    let text = text.trim_end();
    if text.ends_with(['…', '—']) || text.ends_with("...") {
        return true;
    }
    let lower = text.to_lowercase();
    let mut words = lower
        .split(|c: char| !c.is_alphanumeric())
        .rev()
        .filter(|s| !s.is_empty());
    let last = words.next().unwrap_or_default();
    let previous = words.next().unwrap_or_default();
    let filler = matches!(last, "eh" | "ehh" | "em" | "emm" | "mm" | "mmm" | "mmmm" | "hmm")
        || matches!(last, "um" | "umm" | "uh" | "uhh" | "erm")
        // A demonstrative can finish a request ("revisa este").
        || (last == "este" && (previous.is_empty() || lower.contains(", este") || previous == "que"));
    let connector = matches!(
        last,
        "que" | "porque" | "pero" | "con" | "del" | "una" | "un" | "y"
    ) || (last == "para" && !previous.is_empty()) // Standalone “¡Para!” means stop.
        || matches!(last, "the" | "because" | "and" | "but" | "an" | "if");
    filler
        || connector
        || matches!(
            (previous, last),
            ("could" | "would" | "can" | "will", "you")
                | ("want" | "need" | "like" | "going" | "you", "to")
                | ("me", "gustaría")
        )
}

/// Adds the text of the next part to that of the ones before.
pub(crate) fn join(before: &str, next: &str) -> String {
    match (before.is_empty(), next.is_empty()) {
        (_, true) => before.to_string(),
        (true, _) => next.to_string(),
        _ => format!("{before} {next}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speak(turn: &mut Turn, samples: usize) {
        turn.push(&vec![0.5; samples], samples);
    }

    #[test]
    fn partials_wait_for_new_speech() {
        let mut turn = Turn::new(1);
        speak(&mut turn, SECOND / 2);
        assert!(turn.partial(Duration::ZERO).is_none(), "too short");
        speak(&mut turn, SECOND / 2);
        assert_eq!(turn.partial(Duration::ZERO).unwrap().len(), SECOND);
        speak(&mut turn, SECOND / 10);
        assert!(turn.partial(Duration::ZERO).is_none(), "too soon");
        speak(&mut turn, SECOND / 2);
        assert!(turn.partial(Duration::from_millis(500)).is_none(), "slow");
        assert!(turn.partial(Duration::from_millis(100)).is_some());
        turn.push(&vec![0.0; SECOND], 0);
        assert!(turn.partial(Duration::ZERO).is_none(), "only silence");
    }

    #[test]
    fn a_long_turn_is_cut_where_it_is_quiet() {
        let mut turn = Turn::new(1);
        speak(&mut turn, 15 * SECOND);
        turn.push(&vec![0.0; SECOND / 2], 0);
        assert!(turn.overlong().is_none());
        speak(&mut turn, 5 * SECOND);
        let part = turn.overlong().unwrap();
        assert!((15 * SECOND..15 * SECOND + SECOND / 2).contains(&part.len()));
        let rest = turn.close();
        assert_eq!(part.len() + rest.len(), 20 * SECOND + SECOND / 2);
        assert!(turn.close().is_empty());
    }

    #[test]
    fn what_is_left_after_a_cut_must_be_speech_too() {
        // It gets too long during the silence that is about to end it.
        let mut turn = Turn::new(1);
        speak(&mut turn, 19 * SECOND + SECOND / 2);
        turn.push(&vec![0.0; SECOND / 2], 0);
        assert!(turn.overlong().is_some());
        turn.push(&vec![0.0; SECOND / 4], 0);
        assert!(turn.close().is_empty());
        // A knock after a part was closed.
        speak(&mut turn, 11 * SECOND);
        assert!(turn.paused().is_some());
        assert!(turn.is_closed());
        speak(&mut turn, SECOND / 10);
        assert!(turn.close().is_empty());
    }

    #[test]
    fn a_pause_closes_only_long_parts_and_drops_the_silence() {
        let mut turn = Turn::new(1);
        speak(&mut turn, 9 * SECOND);
        assert!(turn.paused().is_none());
        speak(&mut turn, 2 * SECOND);
        turn.push(&vec![0.0; SECOND], 0);
        assert_eq!(turn.paused().unwrap().len(), 11 * SECOND + AFTER);
    }

    #[test]
    fn parts_join_with_one_space() {
        assert_eq!(join("", "Hola."), "Hola.");
        assert_eq!(join("Hola.", ""), "Hola.");
        assert_eq!(join("Hola.", "Abre el archivo."), "Hola. Abre el archivo.");
    }

    #[test]
    fn a_knock_is_not_speech() {
        let mut turn = Turn::new(1);
        speak(&mut turn, SECOND / 10);
        turn.push(&vec![0.0; SECOND], 0);
        assert!(turn.partial(Duration::ZERO).is_none());
        assert!(turn.close().is_empty());
        speak(&mut turn, SECOND / 5);
        assert!(!turn.close().is_empty());
    }
}
