//! Writing text the way it is read aloud in Spanish.
//!
//! The model pronounces what is written with Spanish spelling rules, and it
//! was trained on prose: digits, acronyms, paths and identifiers come out as
//! noise, and English terms as a Spanish reader would say them cold. So
//! numbers become words, acronyms letters, code its words, and the English of
//! everyday coding is respelled by ear.

mod lexicon;
mod number;

pub use lexicon::abbreviation;
use lexicon::{lookup, spell};
use number::Form;

/// Stripped from around a word: quotes, brackets and Markdown marks.
const AROUND: &str = "\"'“”‘’«»()[]{}<>*_`~¿¡|";
const PAUSES: &str = ".,;:!?…";

/// One sentence as it is said, with its capital and final mark; empty when
/// there is nothing to say in it.
pub fn spoken(sentence: &str) -> String {
    let sentence = without_link_targets(sentence);
    let words: Vec<&str> = sentence.split_whitespace().collect();
    let mut out = String::new();
    let mut after_number = false;
    for (i, raw) in words.iter().enumerate() {
        let (core, pause) = trim(raw);
        if pause == Some('.')
            && let Some(whole) = abbreviation(core)
        {
            // Its period is not a pause.
            push(&mut out, whole, None);
            continue;
        }
        let next = words.get(i + 1).map_or("", |w| trim(w).0);
        // "3 commits": what comes next decides between "uno", "un" and "una".
        let form = if pause.is_some() {
            Form::Alone
        } else {
            Form::before(next)
        };
        let said = match after_number.then(|| number::unit(core)).flatten() {
            Some(unit) => unit.to_string(),
            None => word(core, form),
        };
        after_number = core.ends_with(|c: char| c.is_ascii_digit()) && pause.is_none();
        push(&mut out, &said, pause);
    }
    finish(&out)
}

/// The word inside its quotes and marks, and the pause written after it.
fn trim(raw: &str) -> (&str, Option<char>) {
    let raw = raw.trim_start_matches(|c| AROUND.contains(c));
    let core = raw.trim_end_matches(|c| AROUND.contains(c) || PAUSES.contains(c));
    let pause = raw[core.len()..].chars().find(|c| PAUSES.contains(*c));
    (core, pause)
}

fn push(out: &mut String, said: &str, pause: Option<char>) {
    // Nothing the model has no sound for, such as emoji.
    let said: String = said
        .chars()
        .filter(|c| c.is_alphabetic() || " ,-'".contains(*c))
        .collect();
    let said = said.trim();
    if said.starts_with(',') {
        while out.ends_with(' ') {
            out.pop();
        }
    } else if !said.is_empty() && !out.is_empty() && !out.ends_with(' ') {
        out.push(' ');
    }
    out.push_str(said);
    if let Some(pause) = pause
        && out.ends_with(char::is_alphanumeric)
    {
        out.push(pause);
    }
}

fn finish(out: &str) -> String {
    let out = out.trim_matches([' ', ',', '-']);
    let mut chars = out.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let end = if out.ends_with(['.', '!', '?', '…', ':']) {
        ""
    } else {
        "."
    };
    let rest = chars.as_str().trim_end_matches([',', ';']);
    format!("{}{rest}{end}", first.to_uppercase())
}

/// `[text](target)` without its target.
fn without_link_targets(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("](") {
        out.push_str(&rest[..at]);
        rest = &rest[at + 2..];
        rest = rest.find(')').map_or("", |end| &rest[end + 1..]);
    }
    out + rest
}

fn word(core: &str, form: Form) -> String {
    if let Some(symbol) = lexicon::symbol(core) {
        return symbol.to_string();
    }
    if let Some(known) = lookup(core) {
        return known;
    }
    if let Some(number) = number::say(core, form) {
        return number;
    }
    if core.chars().all(char::is_alphabetic) && !is_code(core) {
        return piece(core);
    }
    if let Some((_, address)) = core.split_once("://") {
        return dotted(address.split(['/', '?', '#']).next().unwrap_or(address));
    }
    if core.contains('/') {
        return path(core);
    }
    dotted(core)
}

/// Whether an all-letters word is an identifier: `getUserName`, not `Lola`.
fn is_code(word: &str) -> bool {
    let mut chars = word.chars();
    chars.next();
    let inner_capital = chars.any(char::is_uppercase);
    inner_capital && word.chars().any(char::is_lowercase)
}

/// The file at the end of a path; both sides of "cliente/servidor".
fn path(core: &str) -> String {
    let parts: Vec<&str> = core.split('/').filter(|p| !p.is_empty()).collect();
    let is_path = core.starts_with(['/', '~', '.', '@'])
        || core.ends_with('/')
        || parts.len() > 2
        || parts.last().is_some_and(|p| p.contains('.'));
    if is_path {
        return parts.last().map_or(String::new(), |p| dotted(p));
    }
    let said: Vec<String> = parts.iter().map(|p| word(p, Form::Alone)).collect();
    said.join(" ")
}

/// File names, hosts and method calls: their periods are said.
fn dotted(core: &str) -> String {
    let (name, line) = match core.rsplit_once(':') {
        Some((name, line)) if !name.is_empty() && line.parse::<u32>().is_ok() => (name, Some(line)),
        _ => (core, None),
    };
    let parts: Vec<String> = name.split('.').map(identifier).collect();
    let mut said = parts.join(" punto ");
    if let Some(line) = line.and_then(|l| number::say(l, Form::Alone)) {
        said.push_str(&format!(", línea {line}"));
    }
    said
}

/// `follow_up`, `--dry-run`, `AgentHandle::new`, `Vec<String>`, `v2`: its words.
fn identifier(core: &str) -> String {
    let mut words: Vec<String> = vec![];
    let mut current = String::new();
    let mut take = |current: &mut String| {
        if !current.is_empty() {
            words.push(piece(&std::mem::take(current)));
        }
    };
    let chars: Vec<char> = core.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            take(&mut current);
            if let Some(symbol) = lexicon::inner_symbol(c) {
                current.push_str(symbol);
                take(&mut current);
            }
            continue;
        }
        let before = i.checked_sub(1).map(|b| chars[b]);
        let next_is_lower = chars.get(i + 1).is_some_and(|c| c.is_lowercase());
        let starts_word = before.is_some_and(|b| {
            (c.is_uppercase() && (b.is_lowercase() || (b.is_uppercase() && next_is_lower)))
                || c.is_ascii_digit() != b.is_ascii_digit()
        });
        // "GitHub" is one word, however it is capitalized.
        if starts_word && lookup(&rest_of_word(&chars, i, &current)).is_none() {
            take(&mut current);
        }
        current.push(c);
    }
    take(&mut current);
    words.join(" ")
}

fn rest_of_word(chars: &[char], at: usize, current: &str) -> String {
    let rest = chars[at..].iter().take_while(|c| c.is_alphanumeric());
    current.chars().chain(rest.copied()).collect()
}

/// A word with nothing left to split.
fn piece(word: &str) -> String {
    if let Some(known) = lookup(word) {
        return known;
    }
    if let Some(number) = number::say(word, Form::Alone) {
        return number;
    }
    let letters = word.chars().count();
    let is_vowel = |c: char| "aeiouáéíóúüAEIOUÁÉÍÓÚÜyY".contains(c);
    let capitals = letters > 1 && word.chars().all(char::is_uppercase);
    if capitals && letters <= 5 {
        // "API" can be read; "URL", "CPU" and "PR" are spelled.
        let mut ends = word.chars().zip(word.chars().skip(1));
        let first = ends.next();
        let last = ends.last().or(first);
        let cluster =
            |pair: Option<(char, char)>| pair.is_some_and(|(a, b)| !is_vowel(a) && !is_vowel(b));
        if letters == 2 || cluster(first) || cluster(last) {
            return spell(word);
        }
    } else if (2..=5).contains(&letters) && !word.chars().any(is_vowel) {
        return spell(word);
    }
    if capitals {
        word.to_lowercase()
    } else {
        word.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn check(cases: &[(&str, &str)]) {
        for (written, said) in cases {
            assert_eq!(&spoken(written), said, "{written:?}");
        }
    }

    #[test]
    fn prose_is_left_alone() {
        check(&[
            (
                "He terminado el módulo de autenticación y todo funciona.",
                "He terminado el módulo de autenticación y todo funciona.",
            ),
            ("¿Quieres que lo haga?", "Quieres que lo haga?"),
            ("Quedó así, más o menos,", "Quedó así, más o menos."),
            ("NO lo borres", "No lo borres."),
            ("", ""),
            ("🎉 —", ""),
        ]);
    }

    #[test]
    fn markdown_marks_are_dropped() {
        check(&[
            (
                "## **Listo**: usa `cargo test` ✅",
                "Listo: usa cargo test.",
            ),
            (
                "- Mira [la guía](https://example.com/a_b) antes",
                "Mira la guía antes.",
            ),
        ]);
    }

    #[test]
    fn code_is_read_as_its_words() {
        check(&[
            ("Llama a get_user_name().", "Llama a get iúser néim."),
            (
                "Mira en AgentHandle::follow_up",
                "Mira en Agent Handle follow up.",
            ),
            ("Un Vec<String> vacío", "Un Vec String vacío."),
            (
                "Está en crates/agentex-voice-output/src/main.rs:42.",
                "Está en mein punto erre ese, línea cuarenta y dos.",
            ),
            ("Pasa --dry-run siempre", "Pasa dry run siempre."),
            ("De cliente/servidor", "De cliente servidor."),
            ("Un HTTPServer nuevo", "Un hache te te pe Server nuevo."),
            ("a -> b", "A, b."),
        ]);
    }

    #[test]
    fn acronyms_are_spelled_unless_they_can_be_read() {
        check(&[
            ("La PR y la CI", "La pe erre y la ce i."),
            ("La API por HTTP", "La api por hache te te pe."),
            ("La CPU y el SDK", "La ce pe u y el ese de ka."),
        ]);
    }

    #[test]
    fn known_terms_are_respelled_whatever_their_case() {
        check(&[
            ("El Pull Request en GitHub", "El pul ricuest en guítjab."),
            ("github.com", "Guítjab punto com."),
            ("Dos scripts y tres hooks", "Dos scrípts y tres juks."),
        ]);
    }

    #[test]
    fn numbers_agree_with_what_follows() {
        check(&[
            ("1 test, 21 líneas y 1", "Un test, veintiuna líneas y uno."),
            (
                "Tarda 33 ms, un 45% menos",
                "Tarda treinta y tres milisegundos, un cuarenta y cinco por ciento menos.",
            ),
            ("La PR #514", "La pe erre quinientos catorce."),
        ]);
    }
}
