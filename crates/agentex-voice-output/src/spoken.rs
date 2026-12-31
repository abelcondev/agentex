//! Writing text the way it is read aloud in Spanish.
//!
//! The model pronounces what is written with Spanish spelling rules, and it
//! was trained on prose: digits, acronyms, paths and identifiers come out as
//! noise, and English terms as a Spanish reader would say them cold. So
//! numbers become words, acronyms letters, code its words, and the English of
//! everyday coding is respelled by ear.

use crate::reference::SPANISH;

mod lexicon;
mod number;

pub use lexicon::abbreviation;
use lexicon::{lookup, spell};
use number::Form;

/// Stripped from around a word: quotes, brackets and Markdown marks.
const AROUND: &str = "\"'“”‘’«»()[]{}<>*_`~¿¡|";
/// The part of those that is never an operator.
const QUOTES: &str = "\"'“”‘’«»()*`";
const PAUSES: &str = ".,;:!?…";

/// One sentence as it is said, with its capital and final mark; empty when
/// there is nothing to say in it.
pub fn spoken(sentence: &str) -> String {
    let mut sentence = without_link_targets(sentence);
    if is_shouted(&sentence) {
        sentence = lowered(&sentence);
    }
    let sentence = SPANISH.expand(&sentence);
    let mut words: Vec<&str> = sentence.split_whitespace().collect();
    // The marks of a heading or a quote.
    let marks = words
        .iter()
        .take_while(|w| w.chars().all(|c| c == '#' || c == '>'));
    words.drain(..marks.count());
    let mut out = String::new();
    let mut i = 0;
    while let Some(raw) = words.get(i) {
        i += 1;
        let next_raw = words.get(i).copied().unwrap_or("");
        // Before trimming, which takes "<" for a bracket.
        let (operator, pause) = trim_marks(raw, QUOTES);
        if let Some(symbol) = lexicon::symbol(operator) {
            // "Ajustes > Privacidad" compares nothing.
            let is_menu =
                operator == ">" && !raw.contains('`') && !next_raw.contains(char::is_numeric);
            push(&mut out, if is_menu { "," } else { symbol }, pause);
            continue;
        }
        let raw = match limit(raw) {
            Some((said, rest)) => {
                push(&mut out, said, None);
                rest
            }
            None => raw,
        };
        let (core, pause) = trim(raw);
        let (next, next_pause) = trim(next_raw);
        if pause == Some('.') {
            // Its period is not a pause.
            let is_por = core.eq_ignore_ascii_case("p") && next.eq_ignore_ascii_case("ej");
            let whole = if is_por {
                Some("por")
            } else {
                abbreviation(core)
            };
            if let Some(whole) = whole {
                push(&mut out, whole, None);
                continue;
            }
        }
        // "3 commits": what comes next decides between "uno", "un" and "una".
        let form = if pause.is_some() {
            Form::Alone
        } else {
            Form::before(next)
        };
        // "1 MB" is one amount: "un mega".
        if pause.is_none()
            && core.ends_with(|c: char| c.is_ascii_digit())
            && let Some(unit) = number::unit(next)
        {
            let said = number::say(&format!("{core}{next}"), Form::Alone);
            push(
                &mut out,
                &said.unwrap_or_else(|| format!("{} {unit}", word(core, form))),
                next_pause,
            );
            i += 1;
            continue;
        }
        push(&mut out, &word(core, form), pause);
    }
    finish(&out)
}

/// Whether it is written in capitals, so that they don't mean acronyms: at
/// least one is too long to be one.
fn is_shouted(sentence: &str) -> bool {
    let words = sentence.split_whitespace().map(|w| trim(w).0);
    let words = words.filter(|w| w.chars().count() > 1 && w.chars().all(char::is_alphabetic));
    let (capitals, rest): (Vec<&str>, Vec<&str>) =
        words.partition(|w| w.chars().all(char::is_uppercase));
    capitals.len() > 2
        && capitals.len() > 2 * rest.len()
        && capitals.iter().any(|w| w.chars().count() > 5)
}

/// In lower case, but for units: "219 MB".
fn lowered(sentence: &str) -> String {
    let mut after_number = false;
    let words = sentence.split_whitespace().map(|raw| {
        let is_unit = after_number && number::unit(trim(raw).0).is_some();
        after_number = trim(raw).0.ends_with(|c: char| c.is_ascii_digit());
        if is_unit {
            raw.to_string()
        } else {
            raw.to_lowercase()
        }
    });
    words.collect::<Vec<_>>().join(" ")
}

/// What a sign stuck to a number says of it, and the number: "<10", "~$5".
fn limit(raw: &str) -> Option<(&'static str, &str)> {
    let raw = raw.trim_start_matches(|c| QUOTES.contains(c));
    let (said, rest) = [
        ("<=", "como mucho"),
        (">=", "al menos"),
        ("≤", "como mucho"),
        ("≥", "al menos"),
        ("<", "menos de"),
        (">", "más de"),
        ("~", "unos"),
    ]
    .iter()
    .find_map(|(sign, said)| Some((*said, raw.strip_prefix(sign)?)))?;
    let amount = rest.trim_start_matches(['$', '€', '-']);
    amount
        .starts_with(|c: char| c.is_ascii_digit())
        .then_some((said, rest))
}

/// The word inside its quotes and marks, and the pause written after it.
fn trim(raw: &str) -> (&str, Option<char>) {
    trim_marks(raw, AROUND)
}

fn trim_marks<'a>(raw: &'a str, marks: &str) -> (&'a str, Option<char>) {
    let raw = raw.trim_start_matches(|c| marks.contains(c));
    let core = raw.trim_end_matches(|c| marks.contains(c) || PAUSES.contains(c));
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

/// With a capital and a final mark.
pub(crate) fn finish(out: &str) -> String {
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
pub(crate) fn without_link_targets(text: &str) -> String {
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

/// Whether an all-letters word is an identifier: `getUserName`, not `George`.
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
        || parts.last().is_some_and(|p| p.contains('.'));
    if is_path {
        return parts.last().map_or(String::new(), |p| dotted(p));
    }
    let said: Vec<String> = parts.iter().map(|p| word(p, Form::Alone)).collect();
    said.join(" ")
}

/// File names, hosts and method calls: their periods are said, and what the
/// numbers after a colon are.
fn dotted(core: &str) -> String {
    let mut fields = core.split(':').collect::<Vec<_>>();
    let mut numbers = vec![];
    while fields.len() > 1
        && let Some(said) = fields
            .last()
            .filter(|f| f.chars().all(|c| c.is_ascii_digit()))
            .and_then(|f| number::say(f, Form::Alone))
    {
        numbers.push(said);
        fields.pop();
    }
    let name = fields.join(":");
    let parts: Vec<String> = name.split('.').map(identifier).collect();
    let mut said = parts.join(" punto ");
    // In "main.rs:42:10" the line is the first, and the column is left out.
    if let Some(number) = numbers.last() {
        let end = name.rsplit('.').next().unwrap_or("");
        let is_host = name == "localhost"
            || name.parse::<std::net::Ipv4Addr>().is_ok()
            || ["app", "com", "dev", "io", "local", "net", "org"].contains(&end);
        let what = match () {
            () if is_host => ", puerto",
            () if name.contains('.') => ", línea",
            () => "",
        };
        said.push_str(&format!("{what} {number}"));
    }
    said
}

/// `follow_up`, `--dry-run`, `AgentHandle::new`, `Vec<String>`, `v2`: its words.
fn identifier(core: &str) -> String {
    // "APIs", "URLs": a capital before a small letter doesn't start a word here.
    if let Some(acronym) = core.strip_suffix('s')
        && acronym.len() > 1
        && acronym.chars().all(char::is_uppercase)
        && lookup(core).is_none()
    {
        return format!("{}s", piece(acronym));
    }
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
            (
                "Falla en src/main.rs:42:10",
                "Falla en mein punto erre ese, línea cuarenta y dos.",
            ),
            (
                "Abre http://localhost:3000/login",
                "Abre localhost, puerto tres mil.",
            ),
            (
                "Soporta macOS/Linux/Windows",
                "Soporta mac o ese Linux Windows.",
            ),
            ("Ejecuta `$ cargo test`", "Ejecuta cargo test."),
        ]);
    }

    #[test]
    fn acronyms_are_spelled_unless_they_can_be_read() {
        check(&[
            ("La PR y la CI", "La pe erre y la ce i."),
            ("La API por HTTP", "La api por hache te te pe."),
            ("La CPU y el SDK", "La ce pe u y el ese de ka."),
            ("Las APIs y las URLs", "Las apis y las u erre eles."),
            ("NO SE HA GUARDADO EL PLAN", "No se ha guardado el plan."),
            (
                "LA DESCARGA OCUPA 219 MB",
                "La descarga ocupa doscientos diecinueve megas.",
            ),
            ("Usa CPU, GPU y RAM", "Usa ce pe u, ge pe u y ram."),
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
    fn comparisons_keep_their_meaning() {
        check(&[
            (
                "Necesitas Node >= 20",
                "Necesitas nóud mayor o igual que veinte.",
            ),
            (
                "Si x <= 5 || y != 3",
                "Si x menor o igual que cinco o y distinto de tres.",
            ),
            ("Tarda <10 ms", "Tarda menos de diez milisegundos."),
            ("Con Node >=20 basta", "Con nóud al menos veinte basta."),
            ("> Una cita", "Una cita."),
            (
                "Usa `!=` en vez de `==`.",
                "Usa distinto de en vez de igual a.",
            ),
            (
                ">90% de cobertura",
                "Más de noventa por ciento de cobertura.",
            ),
            (">= 20 basta", "Mayor o igual que veinte basta."),
            ("Tarda >=20 ms", "Tarda al menos veinte milisegundos."),
            (
                "Node ≥20 por <$5",
                "Nóud al menos veinte por menos de cinco dólares.",
            ),
            ("Ve a Ajustes > Privacidad", "Ve a Ajustes, Privacidad."),
        ]);
    }

    #[test]
    fn abbreviations_are_said_whole() {
        check(&[("Usa otro, p. ej. este", "Usa otro, por ejemplo este.")]);
    }

    #[test]
    fn references_are_read_digit_by_digit() {
        check(&[
            ("Ya está en #525", "Ya está en número cinco dos cinco."),
            (
                "#511 está lista, y el issue número #100 no",
                "Número cinco uno, uno está lista, y el íschuu número uno cero cero no.",
            ),
            ("## #525: hecho", "Número cinco dos cinco: hecho."),
            (
                "Mira [la PR #525](https://github.com/o/r/pull/525), **#536** y `#537`.",
                "Mira la pe erre número cinco dos cinco, número cinco tres seis y número cinco tres siete.",
            ),
            (
                "Van #536/#537 (y o/r#538)",
                "Van número cinco tres seis, número cinco tres siete y o r número cinco tres ocho.",
            ),
            (
                "FALLA EL DESPLIEGUE DE #514",
                "Falla el despliegue de número cinco uno cuatro.",
            ),
            (
                "Sale en v0.9.0 a las 12:30 con un 75%",
                "Sale en uve cero punto nueve punto cero a las doce treinta con un setenta y cinco por ciento.",
            ),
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
            (
                "La PR #514 arregla el fallo",
                "La pe erre número cinco uno cuatro arregla el fallo.",
            ),
            (
                "Ocupa 1 MB y tarda 21 h.",
                "Ocupa un mega y tarda veintiuna horas.",
            ),
            (
                "Un -5% en 3-5 días",
                "Un menos cinco por ciento en tres a cinco días.",
            ),
        ]);
    }
}
