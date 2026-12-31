//! Cutting text that is still being written into pieces the model can say.
//!
//! The model is trained on whole sentences, so nothing is said until one is
//! complete: half a sentence comes out with the wrong intonation.

use crate::reference;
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
    english: bool,
}

impl Sentences {
    pub fn new(english: bool) -> Self {
        Self {
            english,
            ..Self::default()
        }
    }

    /// Adds `text` and returns the sentences it completes, ready to be said.
    pub fn push(&mut self, text: &str) -> Vec<String> {
        say(self.take_whole(text), self.english)
    }

    /// As [`push`](Self::push), taking what is left as the last sentence.
    pub fn finish(&mut self, text: &str) -> Vec<String> {
        let mut done = self.take_whole(text);
        done.push(std::mem::take(&mut self.pending));
        say(done, self.english)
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
fn say(sentences: Vec<String>, english: bool) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let mut join = false;
    for sentence in sentences
        .iter()
        .map(|s| {
            if english {
                crate::english::spoken(s)
            } else {
                spoken(s)
            }
        })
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
            if next.is_whitespace() && (c != '.' || ends_after(&text[..i], &text[end..])?) {
                return Some(end);
            }
        }
        if seen > RUN_ON {
            // A comma inside "3,5" or a colon inside a URL is no place to cut.
            let after_mark = |&space: &usize| text[..space].ends_with([',', ';', ':']);
            let cut = text[..i]
                .rmatch_indices(' ')
                .map(|(space, _)| space)
                .find(after_mark);
            return cut
                .or_else(|| text[..i].rfind(' '))
                .filter(|&c| c > 0)
                .or(Some(i));
        }
    }
    None
}

/// Whether a period between `before` and `after` ends the sentence, rather than
/// an abbreviation or the number of a list item. `None` if what follows, still
/// to come, decides it.
fn ends_after(before: &str, after: &str) -> Option<bool> {
    let line = before.rsplit('\n').next().unwrap_or(before).trim_start();
    if !line.is_empty() && line.chars().all(|c| c.is_ascii_digit()) {
        return Some(false);
    }
    let word = line.rsplit([' ', '(']).next().unwrap_or(line);
    let next = after.trim_start();
    let is_p = word.eq_ignore_ascii_case("p");
    let ends_line = after[..after.len() - next.len()].contains('\n');
    if ends_line || (!is_p && abbreviation(word).is_none()) {
        return Some(true);
    }
    if is_p {
        return (next.len() > 1).then(|| !next.to_lowercase().starts_with("ej"));
    }
    // These can close a sentence; the rest come before a name.
    if ["uu", "aprox"].contains(&word.to_lowercase().as_str()) {
        return next.chars().next().map(char::is_uppercase);
    }
    Some(false)
}

/// Splits a sentence of more than `max` tokens at its commas, then between
/// words, into chunks that fit. Never inside a reference: the model skips the
/// one or two digits that would be left on their own.
pub fn split_long(text: &str, max: usize, tokens: &dyn Fn(&str) -> usize) -> Vec<String> {
    if tokens(text) <= max {
        return vec![text.to_string()];
    }
    let clauses = whole_numbers(text, &[',', ';', ':']);
    let clauses = clauses.into_iter().flat_map(|clause| {
        if tokens(clause) <= max {
            vec![clause]
        } else {
            whole_numbers(clause, &[' '])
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

/// `text` cut after each of `marks`, except between the digits of a reference.
fn whole_numbers<'a>(text: &'a str, marks: &[char]) -> Vec<&'a str> {
    let mut parts = vec![];
    let (mut start, mut end) = (0, 0);
    for part in text.split_inclusive(marks) {
        end += part.len();
        if !reference::splits(&text[start..end], &text[end..]) {
            parts.push(&text[start..end]);
            start = end;
        }
    }
    parts.extend((start < end).then(|| &text[start..end]));
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_keeps_native_spelling_and_drops_link_targets() {
        assert_eq!(
            Sentences::new(true).finish("Check the [build](https://example.com) and issue 42."),
            ["Check the build and issue 42."]
        );
    }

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
    fn an_abbreviation_can_close_a_sentence() {
        let mut sentences = Sentences::default();
        assert!(
            sentences
                .push("Los servidores están en EE. UU. ")
                .is_empty()
        );
        assert_eq!(
            sentences.push("Luego seguimos con la opción P. Ahora no."),
            [
                "Los servidores están en estados unidos.",
                "Luego seguimos con la opción P."
            ]
        );
        assert_eq!(sentences.finish(""), ["Ahora no."]);
        assert_eq!(
            sentences.finish("P. ej. este mismo archivo."),
            ["Por ejemplo este mismo archivo."]
        );
        // The end of the line settles it, whenever the next one comes.
        assert_eq!(
            sentences.push("Los servidores están en EE. UU.\n"),
            ["Los servidores están en estados unidos."]
        );
    }

    #[test]
    fn a_run_on_text_is_not_cut_inside_a_number_or_a_link() {
        let filler = "palabra ".repeat(45);
        for whole in ["tres coma cinco segundos", "ejemplo punto com"] {
            let written = whole
                .replace("tres coma cinco", "3,5")
                .replace("ejemplo punto com", "https://ejemplo.com/una");
            let text = format!("{filler}{written} {filler}");
            let out = Sentences::default().finish(&text);
            assert!(out.len() > 1);
            assert!(out.join(" ").contains(whole), "{out:?}");
        }
    }

    /// Whatever arrives, in whatever pieces, is taken without a panic (which
    /// a cut inside a letter would be) and without hanging.
    #[test]
    fn nothing_written_breaks_it() {
        let parts = [
            "$", "€5", "#", "-", "--", "1", "0", ".", ",", ":", "/", "%", "ñ", "É", "🎉", "`", "<",
            ">=", "=", " ", " ", "\n", "p.", "UU.", "v1", "Ab", "](", "http://", "ms", "x", "…",
            "¿", "_",
        ];
        let mut seed = 7u64;
        for _ in 0..20_000 {
            let mut sentences = Sentences::default();
            for _ in 0..12 {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                sentences.push(parts[(seed >> 33) as usize % parts.len()]);
            }
            sentences.finish("");
        }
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
        assert_eq!(
            split("see the fix in number one two seven."),
            ["see the fix in", "number one two seven."]
        );
        assert_eq!(
            split("está en la número cinco, cinco, cinco, y ya"),
            ["está en la", "número cinco, cinco, cinco,", "y ya"]
        );
    }
}
