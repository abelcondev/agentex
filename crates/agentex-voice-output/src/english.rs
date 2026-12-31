//! Writing text the way it is read aloud in English.
//!
//! The English model says amounts and percentages well as they are written.
//! What it skips or garbles is written out: references, versions, and times
//! with a zero in them.

use crate::reference::ENGLISH;
use crate::spoken::{finish, without_link_targets};

/// One sentence as it is said, with its capital and final mark; empty when
/// there is nothing to say in it.
pub fn spoken(sentence: &str) -> String {
    let text = without_link_targets(sentence)
        .replace(['*', '`', '[', ']'], "")
        .replace("~~", "");
    let text = ENGLISH.expand(without_opening_marks(&text));
    let raw: Vec<&str> = text.split_whitespace().collect();
    let mut words: Vec<String> = vec![];
    for (i, word) in raw.iter().enumerate() {
        let marks = |c: char| !c.is_alphanumeric();
        // The marks around it are its pauses, but for those of "_this_".
        let tail = word.trim_start_matches(marks);
        let core = tail.trim_end_matches(marks);
        let mut head = word[..word.len() - tail.len()].replace('_', "");
        if head.ends_with(['-', '−']) && core.starts_with(|c: char| c.is_ascii_digit()) {
            head.pop();
            head.push_str("minus ");
        }
        let tail = tail[core.len()..].replace('_', "");
        let after_version = i > 0 && raw[i - 1].eq_ignore_ascii_case("version");
        let next = raw.get(i + 1).map_or("", |w| w.trim_matches(marks));
        let before_half = ["am", "pm", "a.m", "p.m"].contains(&&*next.to_lowercase());
        let said = version(core, after_version).or_else(|| time(core, before_half));
        words.push(format!("{head}{}{tail}", said.as_deref().unwrap_or(core)));
    }
    let said = words.join(" ");
    if said.contains(char::is_alphanumeric) {
        finish(&said)
    } else {
        String::new()
    }
}

/// Without the marks of a quote or a heading, but with the "#" of "#525".
fn without_opening_marks(text: &str) -> &str {
    let mut text = text;
    loop {
        text = text.trim_start_matches(|c: char| c == '>' || c.is_whitespace());
        let rest = text.trim_start_matches('#');
        let marks = text.len() - rest.len();
        if marks == 0 || marks == 1 && rest.starts_with(|c: char| c.is_ascii_digit()) {
            return text;
        }
        text = rest;
    }
}

/// "v0.9.0", "0.9.1", "v2", "v1.0.0-beta.2", "v0.9.0-v0.9.1".
fn version(word: &str, after_version: bool) -> Option<String> {
    if let Some((from, to)) = word.split_once(['-', '–'])
        && let Some(to) = version(to, true)
    {
        return Some(format!("{} to {to}", version(from, after_version)?));
    }
    // "V8" is a name.
    let bare = word
        .strip_prefix('v')
        .or_else(|| word.strip_prefix('V').filter(|n| n.contains('.')));
    let (numbers, label) = match bare.unwrap_or(word).split_once('-') {
        Some((numbers, label)) => (numbers, Some(label)),
        None => (bare.unwrap_or(word), None),
    };
    let parts: Vec<&str> = numbers.split('.').collect();
    // Without the "v", "0.9" is a decimal and "1.000.000" an amount.
    let is_amount = parts[0] != "0" && parts[1..].iter().all(|p| p.len() == 3);
    let is_version = bare.is_some() || parts.len() > 2 && !is_amount;
    if !is_version || !parts.iter().all(|p| is_digits(p)) {
        return None;
    }
    let parts: Vec<String> = parts.into_iter().map(small).collect();
    let mut said = parts.join(" point ");
    if bare.is_some() && !after_version {
        said.insert_str(0, "version ");
    }
    if let Some(label) = label {
        said.push(' ');
        said.push_str(&label.replace(['.', '-'], " "));
    }
    Some(said)
}

/// "12:30", "9:05", "12:00", "14:30:05", "12:30pm".
fn time(word: &str, before_half: bool) -> Option<String> {
    let lower = word.to_ascii_lowercase();
    let half = ["am", "pm"].into_iter().find(|h| lower.ends_with(h));
    let clock = &word[..word.len() - half.map_or(0, str::len)];
    let fields: Vec<&str> = clock.split(':').collect();
    let (hour, rest) = fields.split_first()?;
    if !(1..=2).contains(&rest.len())
        || !(1..=2).contains(&hour.len())
        || rest.iter().any(|f| f.len() != 2)
        || !fields.iter().all(|f| is_digits(f))
        || hour.parse::<u8>().ok()? > 23
        || rest.iter().any(|f| *f > "59")
    {
        return None;
    }
    let mut said = small(hour);
    let rest = match rest {
        [minutes, "00"] => &[*minutes],
        _ => rest,
    };
    if rest == ["00"] {
        // Neither "twelve o'clock PM" nor "fourteen o'clock" is said.
        match hour.parse::<u8>().ok()? {
            0 if half.is_none() && !before_half => said = "midnight".into(),
            1..=12 if half.is_none() && !before_half => said.push_str(" o'clock"),
            0..=12 => {}
            _ => said.push_str(" hundred"),
        }
    } else {
        for field in rest {
            said.push(' ');
            said.push_str(&match field.strip_prefix('0') {
                Some("0") => "zero zero".into(),
                Some(units) => format!("oh {}", small(units)),
                None => small(field),
            });
        }
    }
    if let Some(half) = half {
        said.push(' ');
        said.push_str(&half.to_uppercase());
    }
    Some(said)
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// A number below a hundred in words. The model reads the longer ones.
fn small(digits: &str) -> String {
    #[rustfmt::skip]
    const SMALL: [&str; 20] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
        "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen", "eighteen",
        "nineteen",
    ];
    const TENS: [&str; 8] = [
        "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
    ];
    match digits.parse::<usize>() {
        Ok(n @ 0..=19) => SMALL[n].into(),
        Ok(n @ 20..=99) if n % 10 == 0 => TENS[n / 10 - 2].into(),
        Ok(n @ 20..=99) => format!("{}-{}", TENS[n / 10 - 2], SMALL[n % 10]),
        _ => digits.into(),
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
    fn references_are_read_digit_by_digit() {
        check(&[
            ("The fix is in #525", "The fix is in number five two five."),
            ("#525 is ready.", "Number five two five is ready."),
            (
                "I opened [PR #525](https://github.com/o/r/pull/525).",
                "I opened PR number five two five.",
            ),
            (
                "See **#536**, `#537` and _#538_!",
                "See number five three six, number five three seven and number five three eight!",
            ),
            (
                "Is it in issue (#1004)?",
                "Is it in issue (number one zero zero four)?",
            ),
        ]);
    }

    #[test]
    fn headings_and_quotes_lose_their_marks_and_references_do_not() {
        check(&[
            ("## Changes", "Changes."),
            ("### #525: done", "Number five two five: done."),
            ("> #525 is done", "Number five two five is done."),
            ("# 3 things", "3 things."),
            ("🎉 —", ""),
        ]);
    }

    #[test]
    fn versions_and_times_are_written_out() {
        check(&[
            (
                "Ships in v0.9.0.",
                "Ships in version zero point nine point zero.",
            ),
            (
                "Version v0.10.21 (0.9.1)",
                "Version zero point ten point twenty-one (zero point nine point one).",
            ),
            (
                "Try v1.0.0-beta.2",
                "Try version one point zero point zero beta 2.",
            ),
            (
                "Node v20 or v1.100",
                "Node version twenty or version one point 100.",
            ),
            (
                "At 12:30, 9:05 and 14:30:05",
                "At twelve thirty, nine oh five and fourteen thirty oh five.",
            ),
            (
                "At 12:00, 14:00 or 00:00",
                "At twelve o'clock, fourteen hundred or midnight.",
            ),
            (
                "At 12:00 PM or 1:45pm",
                "At twelve PM or one forty-five PM.",
            ),
        ]);
    }

    #[test]
    fn amounts_stay_as_they_are() {
        for same in [
            "There are 3 commits and 42 tests.",
            "Coverage is 75% now, up from 0.5%.",
            "See main.rs:42 and 16:9.",
            "Use 2-3 threads for 1.5 s.",
            "The V8 engine took 1.000.000 steps.",
        ] {
            check(&[(same, same)]);
        }
        check(&[
            ("-5 degrees", "Minus 5 degrees."),
            ("- 3 commits", "3 commits."),
        ]);
    }

    #[test]
    fn ranges_of_versions_and_whole_minutes() {
        check(&[
            (
                "From v0.9.0-v0.9.1 or 0.8.0–0.9.0",
                "From version zero point nine point zero to zero point nine point one \
                 or zero point eight point zero to zero point nine point zero.",
            ),
            (
                "At 12:00:00, 14:30:00 or 14:00:05",
                "At twelve o'clock, fourteen thirty or fourteen zero zero oh five.",
            ),
        ]);
    }
}
