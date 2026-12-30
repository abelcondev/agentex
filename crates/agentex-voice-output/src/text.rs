//! Cutting text that is still being written into pieces the model can say.
//!
//! The model is trained on whole sentences, so nothing is said until one is
//! complete: half a sentence comes out with the wrong intonation.

use crate::spoken::{abbreviation, spoken};

/// Characters without a sentence end after which it is cut anyway.
const RUN_ON: usize = 400;
/// Shorter sentences than this are said with the next one when it is already
/// here: the model is unsteady on one or two words.
const FEW_WORDS: usize = 3;

const CLOSERS: &str = "\"'”’»)]*_`";

/// Takes text in pieces of any size and gives back whole sentences.
#[derive(Default)]
pub struct Sentences {
    pending: String,
}

impl Sentences {
    /// Adds `text` and returns the sentences it completes, ready to be said.
    pub fn push(&mut self, text: &str) -> Vec<String> {
        say(self.take_whole(text))
    }

    /// As [`push`](Self::push), taking what is left as the last sentence.
    pub fn finish(&mut self, text: &str) -> Vec<String> {
        let mut done = self.take_whole(text);
        done.push(std::mem::take(&mut self.pending));
        say(done)
    }

    fn take_whole(&mut self, text: &str) -> Vec<String> {
        self.pending.push_str(text);
        let mut done = vec![];
        while let Some(end) = sentence_end(&self.pending) {
            done.push(self.pending.drain(..end).collect());
        }
        done
    }
}

/// Writes the sentences as they are read aloud, joining the very short ones to
/// the next.
fn say(sentences: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut join = false;
    for sentence in sentences
        .iter()
        .map(|s| spoken(s))
        .filter(|s| !s.is_empty())
    {
        let short = sentence.split_whitespace().count() < FEW_WORDS;
        match out.last_mut() {
            Some(last) if join => *last = format!("{last} {sentence}"),
            _ => out.push(sentence),
        }
        join = short;
    }
    out
}

/// Where the first sentence of `text` ends, if what follows proves it did: the
/// period of "main.rs" or "3.5" may still be all that has arrived.
fn sentence_end(text: &str) -> Option<usize> {
    let mut chars = text.char_indices().peekable();
    let mut seen = 0;
    while let Some((i, c)) = chars.next() {
        seen += 1;
        if c == '\n' && !text[..i].trim().is_empty() {
            return Some(i + 1);
        }
        if ".!?…".contains(c) {
            while chars
                .next_if(|(_, c)| ".!?…".contains(*c) || CLOSERS.contains(*c))
                .is_some()
            {}
            let &(end, next) = chars.peek()?;
            if next.is_whitespace() && !(c == '.' && inner_period(&text[..i])) {
                return Some(end);
            }
        }
        if seen > RUN_ON {
            let cut = text[..i].rfind([',', ';', ':']).map(|c| c + 1);
            return cut
                .or_else(|| text[..i].rfind(' '))
                .filter(|&c| c > 0)
                .or(Some(i));
        }
    }
    None
}

/// Whether a period after `before` belongs to an abbreviation or to the number
/// of a list item.
fn inner_period(before: &str) -> bool {
    let line = before.rsplit('\n').next().unwrap_or(before).trim_start();
    if !line.is_empty() && line.chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    let word = line.rsplit([' ', '(']).next().unwrap_or(line);
    abbreviation(word).is_some()
}

/// Splits a sentence of more than `max` tokens at its commas, then between
/// words, into chunks that fit.
pub fn split_long(text: &str, max: usize, tokens: &dyn Fn(&str) -> usize) -> Vec<String> {
    if tokens(text) <= max {
        return vec![text.to_string()];
    }
    let clauses = text.split_inclusive([',', ';', ':']).flat_map(|clause| {
        if tokens(clause) <= max {
            vec![clause]
        } else {
            clause.split_inclusive(' ').collect()
        }
    });
    let mut chunks = vec![String::new()];
    for part in clauses {
        let last = chunks.last_mut().expect("never empty");
        if !last.is_empty() && tokens(&format!("{last}{part}")) > max {
            chunks.push(part.trim_start().to_string());
        } else {
            last.push_str(part);
        }
    }
    chunks
        .iter()
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentences_come_out_whole_whatever_the_pieces() {
        let text = "Ya está listo el cambio. ¿Quieres que abra otra rama? Sí, claro que puedo";
        let whole = [
            "Ya está listo el cambio.",
            "Quieres que abra otra rama?",
            "Sí, claro que puedo.",
        ];
        for size in [1, 3, 7, 100] {
            let mut sentences = Sentences::default();
            let chars: Vec<char> = text.chars().collect();
            let mut out = vec![];
            for piece in chars.chunks(size) {
                out.extend(sentences.push(&piece.iter().collect::<String>()));
            }
            out.extend(sentences.finish(""));
            assert_eq!(out, whole, "in pieces of {size}");
        }
    }

    #[test]
    fn a_period_waits_for_what_follows() {
        let mut sentences = Sentences::default();
        assert!(sentences.push("Lo cambié en Cargo.").is_empty());
        assert!(sentences.push("toml y ahora va mejor.").is_empty());
        assert_eq!(
            sentences.push(" Sigo"),
            ["Lo cambié en Cargo punto tómel y ahora va mejor."]
        );
        assert_eq!(sentences.finish(""), ["Sigo."]);
    }

    #[test]
    fn lines_end_sentences_but_list_numbers_and_abbreviations_do_not() {
        let mut sentences = Sentences::default();
        let out =
            sentences.finish("Quedan dos pasos:\n1. Revisar el Sr. Pérez\n2. Fusionar la rama");
        assert_eq!(
            out,
            [
                "Quedan dos pasos:",
                "Uno. Revisar el señor Pérez.",
                "Dos. Fusionar la rama."
            ]
        );
    }

    #[test]
    fn a_short_sentence_joins_the_next_when_it_is_there() {
        let mut sentences = Sentences::default();
        assert_eq!(
            sentences.push("Listo. Ya puedes revisar la rama. "),
            ["Listo. Ya puedes revisar la rama."]
        );
        assert_eq!(sentences.push("Listo. "), ["Listo."]);
    }

    #[test]
    fn a_run_on_text_is_cut_and_nothing_is_lost() {
        let mut sentences = Sentences::default();
        let text = "palabra ".repeat(200);
        let mut out = sentences.push(&text);
        assert!(out.len() > 1);
        out.extend(sentences.finish(""));
        let words = out.join(" ").to_lowercase().matches("palabra").count();
        assert_eq!(words, 200);
        assert!(sentences.push("").is_empty());
        // Not a space or comma to cut at.
        assert!(!sentences.push(&"ñ".repeat(500)).is_empty());
    }

    #[test]
    fn long_sentences_split_at_commas_then_words() {
        let words = |s: &str| s.split_whitespace().count();
        let split = |text: &str| split_long(text, 4, &words);
        assert_eq!(split("uno dos tres"), ["uno dos tres"]);
        assert_eq!(
            split("uno dos, tres cuatro, cinco seis"),
            ["uno dos, tres cuatro,", "cinco seis"]
        );
        assert_eq!(split("a b c d e f g h i"), ["a b c d", "e f g h", "i"]);
    }
}
