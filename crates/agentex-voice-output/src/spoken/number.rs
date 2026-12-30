//! Numbers in Spanish words, in the shapes they take in coding talk.

/// How a number ending in one is said.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Form {
    /// "uno".
    Alone,
    /// "un commit".
    Masculine,
    /// "una línea", "doscientas líneas".
    Feminine,
}

impl Form {
    /// The form before `noun`, guessing its gender from its ending.
    pub fn before(noun: &str) -> Self {
        let noun = noun.to_lowercase();
        let singular = noun.strip_suffix('s').unwrap_or(&noun);
        let masculine_in_a = [
            "día", "problema", "programa", "sistema", "esquema", "tema", "idioma",
        ];
        if !noun.starts_with(char::is_alphabetic)
            || ["de", "a", "y", "o", "en", "por", "al"].contains(&&*noun)
        {
            Self::Alone
        } else if (singular.ends_with('a') && !masculine_in_a.contains(&singular))
            || noun.ends_with("ión")
            || noun.ends_with("iones")
            || noun.ends_with("dad")
            || noun.ends_with("dades")
        {
            Self::Feminine
        } else {
            Self::Masculine
        }
    }
}

/// Units as written after a number, with or without a space.
const UNITS: &[(&str, &str, &str)] = &[
    ("ms", "un milisegundo", "milisegundos"),
    ("s", "un segundo", "segundos"),
    ("min", "un minuto", "minutos"),
    ("h", "una hora", "horas"),
    ("KB", "un kilobyte", "kilobytes"),
    ("kB", "un kilobyte", "kilobytes"),
    ("MB", "un mega", "megas"),
    ("GB", "un giga", "gigas"),
    ("TB", "un tera", "teras"),
    ("px", "un píxel", "píxeles"),
    ("Hz", "un hercio", "hercios"),
    ("kHz", "un kilohercio", "kilohercios"),
    ("x", "una vez", "veces"),
    ("k", "mil", "mil"),
    ("K", "mil", "mil"),
    ("M", "un millón", "millones"),
    ("%", "uno por ciento", "por ciento"),
    ("$", "un dólar", "dólares"),
    ("€", "un euro", "euros"),
];

/// The unit `word` is, on its own after a number: the "ms" of "33 ms". "x" and
/// "k" are more likely variables.
pub fn unit(word: &str) -> Option<&'static str> {
    let (_, _, many) = UNITS
        .iter()
        .find(|(unit, ..)| *unit == word && !["x", "k", "K"].contains(unit))?;
    Some(many)
}

/// `word` in words when it is a number or something made of numbers: a
/// version, a time, a date, a range, a share, an amount.
pub fn say(word: &str, form: Form) -> Option<String> {
    if let Some(reference) = word.strip_prefix('#') {
        return number(reference, Form::Alone);
    }
    if let Some(version) = word.strip_prefix(['v', 'V']) {
        return Some(format!("uve {}", parts_of(version, '.')?.join(" punto ")));
    }
    if let Some(rest) = word.strip_prefix(['-', '−', '+']) {
        let sign = if word.starts_with('+') {
            "más"
        } else {
            "menos"
        };
        return starts_with_digit(rest)
            .then(|| say(rest, form))?
            .map(|said| format!("{sign} {said}"));
    }
    if let Some(amount) = word.strip_prefix(['$', '€']) {
        return starts_with_digit(amount).then(|| price(amount, word.starts_with('$')))?;
    }
    if !starts_with_digit(word) {
        return None;
    }
    number(word, form)
        .or_else(|| time(word))
        .or_else(|| date(word))
        .or_else(|| between(word, '/', "de", form))
        .or_else(|| between(word, ':', "a", form))
        .or_else(|| between(word, '-', "a", form))
        .or_else(|| between(word, '–', "a", form))
        .or_else(|| quantity(word))
}

fn starts_with_digit(word: &str) -> bool {
    word.starts_with(|c: char| c.is_ascii_digit())
}

/// "12/12", "3-5", "10-20%".
fn between(word: &str, separator: char, said: &str, form: Form) -> Option<String> {
    let (from, to) = word.split_once(separator)?;
    let to = number(to, form).or_else(|| quantity(to))?;
    Some(format!("{} {said} {to}", number(from, Form::Alone)?))
}

/// "33ms", "21%", "5€".
fn quantity(word: &str) -> Option<String> {
    let digits = word.trim_end_matches(|c: char| !c.is_ascii_digit());
    let (_, one, many) = UNITS
        .iter()
        .find(|(unit, ..)| *unit == &word[digits.len()..])?;
    if digits == "1" {
        return Some(one.to_string());
    }
    let form = match *many {
        "veces" | "horas" => Form::Feminine,
        "por ciento" => Form::Alone,
        _ => Form::Masculine,
    };
    Some(format!("{} {many}", number(digits, form)?))
}

/// What follows a currency sign: "5", "1.50", "200k", "2M".
fn price(amount: &str, dollars: bool) -> Option<String> {
    let said = number(amount, Form::Masculine).or_else(|| quantity(amount))?;
    let currency = match (dollars, amount) {
        (true, "1") => "dólar",
        (true, _) => "dólares",
        (false, "1") => "euro",
        (false, _) => "euros",
    };
    let of = if said.ends_with("millón") || said.ends_with("millones") {
        "de "
    } else {
        ""
    };
    Some(format!("{said} {of}{currency}"))
}

/// "14:30", "14:30:05".
fn time(word: &str) -> Option<String> {
    let mut fields = word.split(':');
    let hours = fields.next().filter(|h| h.len() <= 2)?;
    let rest: Vec<&str> = fields.collect();
    if !(1..=2).contains(&rest.len()) || rest.iter().any(|f| f.len() != 2) {
        return None;
    }
    let hours = hours.parse().ok().filter(|h| *h < 24)?;
    let mut said = integer(hours, Form::Feminine);
    if rest == ["00"] {
        return Some(said + " en punto");
    }
    for field in rest {
        let n = field.parse().ok().filter(|n| *n < 60)?;
        said += if n < 10 && n > 0 { " cero " } else { " " };
        said += &integer(n, Form::Alone);
    }
    Some(said)
}

fn date(word: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "enero",
        "febrero",
        "marzo",
        "abril",
        "mayo",
        "junio",
        "julio",
        "agosto",
        "septiembre",
        "octubre",
        "noviembre",
        "diciembre",
    ];
    let parts: Vec<&str> = word.split(['-', '/']).collect();
    let [first, month, last] = parts[..] else {
        return None;
    };
    // "2026-12-30", or as it is written in Spanish, "30/12/2026".
    let (year, day) = if first.len() == 4 {
        (first, last)
    } else {
        (last, first)
    };
    if year.len() != 4 || month.len() > 2 || day.len() > 2 {
        return None;
    }
    let month = MONTHS.get(month.parse::<usize>().ok()?.checked_sub(1)?)?;
    let day = integer(day.parse().ok()?, Form::Alone);
    Some(format!(
        "{day} de {month} de {}",
        integer(year.parse().ok()?, Form::Alone)
    ))
}

/// Digits with their points and commas: an amount, a decimal or a version.
fn number(word: &str, form: Form) -> Option<String> {
    // With both, the last is the decimal mark: "1.234,56", "1,234.56".
    if let Some(mark) = word.rfind(['.', ','])
        && let Some(other) = [',', '.']
            .into_iter()
            .find(|c| !word[mark..].starts_with(*c))
        && word[..mark].contains(other)
    {
        let groups = parts_of(&word[..mark], other).map(|_| word[..mark].replace(other, ""))?;
        return number(&format!("{groups}{}", &word[mark..]), form);
    }
    let separator = if word.contains(',') { ',' } else { '.' };
    let said = parts_of(word, separator)?;
    let parts: Vec<&str> = word.split(separator).collect();
    let grouped = parts[0].len() <= 3
        && !parts[0].starts_with('0')
        && parts[1..].iter().all(|p| p.len() == 3);
    if parts.len() == 1 || grouped {
        return Some(whole(&parts.concat(), form));
    }
    Some(said.join(if separator == ',' {
        " coma "
    } else {
        " punto "
    }))
}

/// Each run of digits between separators, in words.
fn parts_of(word: &str, separator: char) -> Option<Vec<String>> {
    let digits = |p: &str| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit());
    word.split(separator)
        .map(|p| digits(p).then(|| whole(p, Form::Alone)))
        .collect()
}

fn whole(digits: &str, form: Form) -> String {
    let leading_zeros = digits.len() - digits.trim_start_matches('0').len();
    match digits.parse::<u64>() {
        Ok(n) if digits == "0" || (leading_zeros == 0 && n < 1_000_000_000_000) => integer(n, form),
        // "007", a phone number, a run of decimals: one digit at a time.
        _ => {
            let said = digits
                .bytes()
                .map(|d| integer(u64::from(d - b'0'), Form::Alone));
            said.collect::<Vec<_>>().join(" ")
        }
    }
}

fn integer(n: u64, form: Form) -> String {
    #[rustfmt::skip]
    const SMALL: [&str; 30] = [
        "cero", "uno", "dos", "tres", "cuatro", "cinco", "seis", "siete", "ocho", "nueve",
        "diez", "once", "doce", "trece", "catorce", "quince", "dieciséis", "diecisiete",
        "dieciocho", "diecinueve", "veinte", "veintiuno", "veintidós", "veintitrés",
        "veinticuatro", "veinticinco", "veintiséis", "veintisiete", "veintiocho", "veintinueve",
    ];
    const TENS: [&str; 7] = [
        "treinta",
        "cuarenta",
        "cincuenta",
        "sesenta",
        "setenta",
        "ochenta",
        "noventa",
    ];
    const HUNDREDS: [&str; 9] = [
        "ciento",
        "doscient",
        "trescient",
        "cuatrocient",
        "quinient",
        "seiscient",
        "setecient",
        "ochocient",
        "novecient",
    ];
    let with = |head: String, rest: u64| match rest {
        0 => head,
        _ => format!("{head} {}", integer(rest, form)),
    };
    // Only what is counted in feminine agrees with it: "doscientos millones".
    let below = if form == Form::Feminine {
        form
    } else {
        Form::Masculine
    };
    match n {
        1 if form == Form::Masculine => "un".into(),
        1 if form == Form::Feminine => "una".into(),
        21 if form == Form::Masculine => "veintiún".into(),
        21 if form == Form::Feminine => "veintiuna".into(),
        0..=29 => SMALL[n as usize].into(),
        30..=99 => {
            let tens = TENS[(n / 10 - 3) as usize];
            match n % 10 {
                0 => tens.into(),
                units => format!("{tens} y {}", integer(units, form)),
            }
        }
        100 => "cien".into(),
        101..=199 => with("ciento".into(), n % 100),
        200..=999 => {
            let ending = if form == Form::Feminine { "as" } else { "os" };
            with(
                format!("{}{ending}", HUNDREDS[(n / 100 - 1) as usize]),
                n % 100,
            )
        }
        1000..=1999 => with("mil".into(), n % 1000),
        2000..=999_999 => with(format!("{} mil", integer(n / 1000, below)), n % 1000),
        1_000_000..=1_999_999 => with("un millón".into(), n % 1_000_000),
        _ => {
            let millions = integer(n / 1_000_000, Form::Masculine);
            with(format!("{millions} millones"), n % 1_000_000)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn check(cases: &[(&str, &str)]) {
        for (written, said) in cases {
            assert_eq!(
                say(written, Form::Alone).as_deref(),
                Some(*said),
                "{written:?}"
            );
        }
    }

    #[test]
    fn whole_numbers() {
        check(&[
            ("0", "cero"),
            ("16", "dieciséis"),
            ("31", "treinta y uno"),
            ("100", "cien"),
            ("101", "ciento uno"),
            ("514", "quinientos catorce"),
            ("1000", "mil"),
            ("1.250", "mil doscientos cincuenta"),
            ("21,000", "veintiún mil"),
            ("1.000.000", "un millón"),
            ("2300000", "dos millones trescientos mil"),
            ("007", "cero cero siete"),
            ("-3", "menos tres"),
        ]);
        assert_eq!(
            integer(201_201, Form::Feminine),
            "doscientas una mil doscientas una"
        );
        assert_eq!(integer(21_000_000, Form::Feminine), "veintiún millones");
    }

    #[test]
    fn decimals_versions_and_units() {
        check(&[
            ("3,5", "tres coma cinco"),
            ("0.125", "cero punto ciento veinticinco"),
            ("0.05", "cero punto cero cinco"),
            ("0.8.10", "cero punto ocho punto diez"),
            ("v2", "uve dos"),
            ("33ms", "treinta y tres milisegundos"),
            ("1h", "una hora"),
            ("10x", "diez veces"),
            ("21%", "veintiuno por ciento"),
            ("$5", "cinco dólares"),
            ("$1", "un dólar"),
            ("$200k", "doscientos mil dólares"),
            ("€2M", "dos millones de euros"),
            ("5€", "cinco euros"),
            ("-5%", "menos cinco por ciento"),
            ("-10ms", "menos diez milisegundos"),
            (
                "1.234,56",
                "mil doscientos treinta y cuatro coma cincuenta y seis",
            ),
            (
                "1,234,567.8",
                "un millón doscientos treinta y cuatro mil quinientos sesenta y siete punto ocho",
            ),
            ("v1.100", "uve uno punto cien"),
            ("3-5", "tres a cinco"),
            ("10-20%", "diez a veinte por ciento"),
            ("12/12", "doce de doce"),
        ]);
    }

    #[test]
    fn times_and_dates() {
        check(&[
            ("14:30", "catorce treinta"),
            ("9:05", "nueve cero cinco"),
            ("14:30:05", "catorce treinta cero cinco"),
            ("16:9", "dieciséis a nueve"),
            ("2026-12-30", "treinta de diciembre de dos mil veintiséis"),
        ]);
    }

    #[test]
    fn what_is_not_a_number_is_refused() {
        for word in ["", ".", "a5cbf41", "3.", "sha256", "2026-13-01", "/", "1/"] {
            assert_eq!(say(word, Form::Alone), None, "{word:?}");
        }
    }
}
