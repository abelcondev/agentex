//! References to issues and pull requests, read digit by digit in both
//! languages: "#525" names something, it doesn't count it.

/// The words of one language.
pub struct Words {
    digits: [&'static str; 10],
    number: &'static str,
    /// Already said before the reference, so that it isn't repeated.
    labels: &'static [&'static str],
    /// Between the ends of "#536-#538".
    to: &'static str,
    /// Between "#536+#537".
    and: &'static str,
    /// Two of this digit in a row run together: "uno uno".
    merges: Option<u8>,
    /// How many of a digit said three times or more go between pauses.
    together: usize,
}

pub const SPANISH: Words = Words {
    digits: [
        "cero", "uno", "dos", "tres", "cuatro", "cinco", "seis", "siete", "ocho", "nueve",
    ],
    number: "número",
    labels: &["número", "números", "numero", "numeros", "núm"],
    to: "a",
    and: "y",
    merges: Some(b'1'),
    together: 2,
};

pub const ENGLISH: Words = Words {
    digits: [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
    ],
    number: "number",
    labels: &["number", "numbers"],
    to: "to",
    and: "and",
    merges: None,
    together: 1,
};

impl Words {
    /// `text` with its references in words. The rest, marks included, stays.
    pub fn expand(&self, text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find('#') {
            let (before, from) = rest.split_at(at);
            out.push_str(before);
            let Some(digits) = digits(&from[1..]).filter(|_| can_precede(&out)) else {
                out.push('#');
                rest = &from[1..];
                continue;
            };
            if out.ends_with(char::is_alphanumeric) {
                out.push(' ');
            }
            if !self.is_labelled(&out) {
                out.push_str(self.number);
                out.push(' ');
            }
            self.push_digits(&mut out, digits);
            rest = &from[1 + digits.len()..];
            rest = self.join(&mut out, digits, rest);
        }
        out + rest
    }

    /// Says what ties a reference to the next one when no space does, as in
    /// "#536/#537" or "#536-538", and gives back what follows.
    fn join<'a>(&self, out: &mut String, digits: &str, rest: &'a str) -> &'a str {
        let mut chars = rest.chars();
        let said = match chars.next() {
            Some('/' | ',') => ", ".into(),
            Some('-' | '–') => format!(" {} ", self.to),
            Some('+' | '&') => format!(" {} ", self.and),
            _ => return rest,
        };
        let next = chars.as_str();
        if next.strip_prefix('#').and_then(self::digits).is_some() {
            out.push_str(&said);
            return next;
        }
        // "#536-538", but not "#536-2".
        if rest.starts_with(['-', '–'])
            && let Some(last) = self::digits(next).filter(|last| last.len() >= digits.len())
        {
            out.push_str(&said);
            self.push_digits(out, last);
            return &next[last.len()..];
        }
        rest
    }

    fn is_labelled(&self, before: &str) -> bool {
        let last = before.split_whitespace().next_back().unwrap_or("");
        let last = last.trim_matches(|c: char| !c.is_alphanumeric());
        self.labels.contains(&&*last.to_lowercase())
    }

    fn push_digits(&self, out: &mut String, digits: &str) {
        // The voices lose count of the same digit three times running, unless
        // there are pauses in between. Zeros come out right only without them.
        for run in digits.as_bytes().chunk_by(|a, b| a == b) {
            let digit = self.digits[usize::from(run[0] - b'0')];
            let together = match run[0] {
                b'0' => run.len(),
                one if self.merges == Some(one) => 1,
                _ if run.len() == 2 => 2,
                _ => self.together,
            };
            for i in 0..run.len() {
                if i > 0 && i % together == 0 {
                    out.push(',');
                }
                if !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str(digit);
            }
        }
    }
}

/// Whether a cut between `before` and `after` would split a reference, as
/// [`Words::expand`] writes them.
pub fn splits(before: &str, after: &str) -> bool {
    let bare = |word: &str| {
        word.trim_matches(|c: char| !c.is_alphanumeric())
            .to_lowercase()
    };
    [SPANISH, ENGLISH].iter().any(|words| {
        let is_digit = |word: &&str| words.digits.contains(&&*bare(word));
        // Back over the first end of a range, too.
        let mut back = before.split_whitespace().rev();
        let label = back.find(|w| !is_digit(w) && *w != words.to);
        after
            .split_whitespace()
            .next()
            .is_some_and(|w| is_digit(&w))
            && label.is_some_and(|w| words.labels.contains(&&*bare(w)))
    })
}

/// The digits `text` starts with, if they are a whole number: not those of the
/// color "#525abc".
fn digits(text: &str) -> Option<&str> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    (end > 0 && !text[end..].starts_with(char::is_alphanumeric)).then(|| &text[..end])
}

/// Whether a "#" after `before` can open a reference, as in "owner/repo#525":
/// not in the version "C#12", the entity "&#39;" or a URL.
fn can_precede(before: &str) -> bool {
    let word = before.rsplit(char::is_whitespace).next().unwrap_or("");
    let language = word.trim_start_matches(|c: char| !c.is_alphanumeric());
    !word.ends_with(['#', '&'])
        && !word.contains("://")
        && !["c", "f"].contains(&&*language.to_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_are_told_from_what_looks_like_one() {
        let cases = [
            ("PR #525", "PR number five two five"),
            ("PR#525", "PR number five two five"),
            ("number #525", "number five two five"),
            ("#525's branch", "number five two five's branch"),
            ("owner/repo#1004", "owner/repo number one zero zero four"),
            ("#1000", "number one zero zero zero"),
            ("#5/#6", "number five, number six"),
            ("#5,#6", "number five, number six"),
            ("#5+#6", "number five and number six"),
            ("#5-#6", "number five to number six"),
            ("#536–538.", "number five three six to five three eight."),
            ("#536-2", "number five three six-2"),
            ("(#007)", "(number zero zero seven)"),
            ("#5550", "number five, five, five zero"),
            ("#5511", "number five five one one"),
        ];
        for (written, said) in cases {
            assert_eq!(ENGLISH.expand(written), said, "{written:?}");
        }
        assert!(splits("number five three six to five", "three eight."));
        assert!(!splits("number five three six", "to five three eight."));
        assert!(!splits("from two", "three times"));
        assert_eq!(SPANISH.expand("#5511"), "número cinco cinco uno, uno");
        assert_eq!(SPANISH.expand("#5550"), "número cinco cinco, cinco cero");
        for same in [
            "C#12",
            "(F#8)",
            "&#39;",
            "#525abc",
            "##525",
            "# 525",
            "#",
            "#ñ",
            "https://example.com/a#525",
        ] {
            assert_eq!(ENGLISH.expand(same), same);
        }
    }
}
