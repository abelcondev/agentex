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

/// The unit written on its own after a number: the "ms" of "33 ms".
pub fn unit(word: &str) -> Option<&'static str> {
    // "x" and "k" alone are more likely variables.
    let (_, _, many) = UNITS
        .iter()
        .find(|(unit, ..)| *unit == word && !["x", "k", "K"].contains(unit))?;
    Some(many)
}

/// `word` in words when it is a number, a version, a time, a date, a share or
/// an amount.
pub fn say(word: &str, form: Form) -> Option<String> {
    let word = word.strip_prefix('#').unwrap_or(word);
    if let Some(rest) = word.strip_prefix(['-', '−']) {
        return number(rest, form).map(|said| format!("menos {said}"));
    }
    if let Some(amount) = word.strip_prefix(['$', '€']) {
        let currency = &word[..word.len() - amount.len()];
        return say(&format!("{amount}{currency}"), form);
    }
    if let Some(version) = word.strip_prefix(['v', 'V'])
        && let Some(said) = number(version, Form::Alone)
    {
        return Some(format!("uve {said}"));
    }
    if let Some(said) = number(word, form)
        .or_else(|| time(word))
        .or_else(|| date(word))
    {
        return Some(said);
    }
    if let Some((done, all)) = word.split_once('/') {
        return Some(format!(
            "{} de {}",
            number(done, Form::Alone)?,
            number(all, form)?
        ));
    }
    let digits = word.trim_end_matches(|c: char| !c.is_ascii_digit());
    let (_, one, many) = UNITS
        .iter()
        .find(|(unit, ..)| *unit == &word[digits.len()..])?;
    if digits == "1" {
        return Some(one.to_string());
    }
    let form = if ["veces", "horas"].contains(many) {
        Form::Feminine
    } else {
        Form::Masculine
    };
    let form = if *many == "por ciento" {
        Form::Alone
    } else {
        form
    };
    Some(format!("{} {many}", number(digits, form)?))
}

fn time(word: &str) -> Option<String> {
    let (hours, minutes) = word.split_once(':')?;
    if minutes.len() != 2 || hours.len() > 2 {
        return None;
    }
    let (h, m): (u64, u64) = (hours.parse().ok()?, minutes.parse().ok()?);
    if h > 23 || m > 59 {
        return None;
    }
    let hours = integer(h, Form::Feminine);
    Some(match m {
        0 => format!("{hours} en punto"),
        1..=9 => format!("{hours} cero {}", integer(m, Form::Alone)),
        _ => format!("{hours} {}", integer(m, Form::Alone)),
    })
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
    let parts: Vec<&str> = word.split('-').collect();
    let [year, month, day] = parts[..] else {
        return None;
    };
    if (year.len(), month.len(), day.len()) != (4, 2, 2) {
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
    let parts: Vec<&str> = word.split(['.', ',']).collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let grouped = parts[0].len() <= 3
        && !parts[0].starts_with('0')
        && parts[1..].iter().all(|p| p.len() == 3);
    if parts.len() == 1 || grouped {
        return Some(whole(&parts.concat(), form));
    }
    let separator = if word.contains(',') {
        " coma "
    } else {
        " punto "
    };
    let said: Vec<String> = parts.iter().map(|p| whole(p, Form::Alone)).collect();
    Some(said.join(separator))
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
            ("12/12", "doce de doce"),
        ]);
    }

    #[test]
    fn times_and_dates() {
        check(&[
            ("14:30", "catorce treinta"),
            ("9:05", "nueve cero cinco"),
            ("2026-12-30", "treinta de diciembre de dos mil veintiséis"),
        ]);
    }

    #[test]
    fn what_is_not_a_number_is_refused() {
        for word in [
            "",
            ".",
            "a5cbf41",
            "3.",
            "sha256",
            "99:99",
            "2026-13-01",
            "/",
            "1/",
        ] {
            assert_eq!(say(word, Form::Alone), None, "{word:?}");
        }
    }
}
