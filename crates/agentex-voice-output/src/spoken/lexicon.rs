//! How the English of everyday coding is spelled so that a Spanish voice says
//! it right. An entry earns its place by a test: a speech recognizer listening
//! to the voice understood this spelling, and not the original. The first ones
//! were chosen with an earlier voice and checked again with George.

/// In lower case and in singular; each word of "pull request" on its own.
#[rustfmt::skip]
const TERMS: &[(&str, &str)] = &[
    ("backend", "bákend"),
    ("build", "bild"),
    ("c#", "ce sharp"),
    ("c++", "ce más más"),
    ("file", "fáil"),
    ("git", "guit"),
    ("github", "guítjab"),
    ("gitlab", "guítlab"),
    ("hook", "juk"),
    ("hotfix", "jótfix"),
    ("issue", "íschuu"),
    ("js", "yei es"),
    ("json", "yeison"),
    ("main", "mein"),
    ("mock", "moc"),
    ("name", "néim"),
    ("node", "nóud"),
    ("ok", "okey"),
    ("pipeline", "páiplain"),
    ("prs", "pe erres"),
    ("pull", "pul"),
    ("react", "riact"),
    ("request", "ricuest"),
    ("rest", "rest"),
    ("review", "riviú"),
    ("runner", "ránner"),
    ("script", "scrípt"),
    ("staging", "stéiching"),
    ("tailwind", "téilwind"),
    ("thread", "thréd"),
    ("timeout", "táimaut"),
    ("toml", "tómel"),
    ("typescript", "taipscript"),
    ("user", "iúser"),
    ("vs", "versus"),
    ("wrapper", "ráper"),
    ("yaml", "yámel"),
    ("yml", "yámel"),
    // Spanish words that look like acronyms when shouted.
    ("al", "al"), ("da", "da"), ("de", "de"), ("el", "el"), ("en", "en"),
    ("es", "es"), ("ha", "ha"), ("he", "he"), ("la", "la"), ("le", "le"),
    ("lo", "lo"), ("me", "me"), ("mi", "mi"), ("ni", "ni"), ("no", "no"),
    ("se", "se"), ("si", "si"), ("sí", "sí"), ("su", "su"), ("te", "te"),
    ("tu", "tu"), ("un", "un"), ("va", "va"), ("ya", "ya"), ("yo", "yo"),
];

pub fn lookup(word: &str) -> Option<String> {
    let lower = word.to_lowercase();
    let find = |word: &str| {
        TERMS
            .iter()
            .find(|(term, _)| *term == word)
            .map(|(_, said)| *said)
    };
    if let Some(said) = find(&lower) {
        return Some(said.to_string());
    }
    let singular = lower.strip_suffix('s').filter(|s| s.len() > 3)?;
    find(singular).map(|said| format!("{said}s"))
}

/// Words written short, with a period that doesn't end the sentence.
const ABBREVIATIONS: &[(&str, &str)] = &[
    ("aprox", "aproximadamente"),
    ("art", "artículo"),
    ("dr", "doctor"),
    ("dra", "doctora"),
    ("e.g", "por ejemplo"),
    ("ee", "estados"),
    ("ej", "ejemplo"),
    ("i.e", "es decir"),
    ("núm", "número"),
    ("pág", "página"),
    ("sr", "señor"),
    ("sra", "señora"),
    ("uu", "unidos"),
    ("vs", "versus"),
];

/// What `word`, found before a period, is short for.
pub fn abbreviation(word: &str) -> Option<&'static str> {
    let lower = word.to_lowercase();
    ABBREVIATIONS
        .iter()
        .find(|(short, _)| *short == lower)
        .map(|(_, whole)| *whole)
}

/// A symbol standing on its own.
pub fn symbol(word: &str) -> Option<&'static str> {
    Some(match word {
        "->" | "=>" | "-" | "→" | "—" | "–" | "·" | "•" => ",",
        "=" | "==" | "===" => "igual a",
        "!=" | "!==" => "distinto de",
        "<" => "menor que",
        ">" => "mayor que",
        "<=" | "≤" => "menor o igual que",
        ">=" | "≥" => "mayor o igual que",
        "+" => "más",
        "&" | "&&" => "y",
        "||" => "o",
        "/" => "barra",
        "%" => "por ciento",
        "@" => "arroba",
        _ => return None,
    })
}

/// A symbol inside an identifier, when it is said.
pub fn inner_symbol(c: char) -> Option<&'static str> {
    match c {
        '=' => Some("igual"),
        '+' => Some("más"),
        '&' => Some("y"),
        '@' => Some("arroba"),
        '%' => Some("por ciento"),
        _ => None,
    }
}

pub fn spell(word: &str) -> String {
    let names: Vec<&str> = word.to_lowercase().chars().filter_map(letter).collect();
    names.join(" ")
}

fn letter(c: char) -> Option<&'static str> {
    Some(match c {
        'a' => "a",
        'b' => "be",
        'c' => "ce",
        'd' => "de",
        'e' => "e",
        'f' => "efe",
        'g' => "ge",
        'h' => "hache",
        'i' => "i",
        'j' => "jota",
        'k' => "ka",
        'l' => "ele",
        'm' => "eme",
        'n' => "ene",
        'ñ' => "eñe",
        'o' => "o",
        'p' => "pe",
        'q' => "cu",
        'r' => "erre",
        's' => "ese",
        't' => "te",
        'u' => "u",
        'v' => "uve",
        'w' => "uve doble",
        'x' => "equis",
        'y' => "i griega",
        'z' => "zeta",
        _ => return None,
    })
}
