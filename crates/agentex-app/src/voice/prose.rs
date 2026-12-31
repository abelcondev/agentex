//! What of a reply is read aloud: its prose. Code blocks, diffs, tables, logs
//! and raw HTML stay on screen, where they can be read.

/// Said in place of what is only shown, the first time in a run of prose.
/// This is the Spanish one.
const SHOWN: &str = "Te lo dejo en pantalla.";

/// Takes a reply in Markdown as it arrives and gives back what to say.
/// Works by whole lines, since only its start tells a line of prose from one
/// of code; a line that is plainly prose is let through as it grows.
#[derive(Default)]
pub(crate) struct Prose {
    pub(super) english: bool,
    /// The open line, not yet known to be prose.
    line: String,
    /// The open line is prose: the rest of it goes straight through.
    flowing: bool,
    /// Inside a fence, and what closes it.
    fence: Option<(char, usize)>,
    /// The last line was left out.
    leaving_out: bool,
    /// Whether the line before was blank: indented code needs one.
    after_blank: bool,
    in_hunk: bool,
}

/// What a line of the reply is.
#[derive(Debug, PartialEq, Eq)]
enum Line {
    Prose,
    Blank,
    Fence(char, usize),
    /// Code, a table, a diff, a log: seen, not heard.
    Shown,
}

impl Prose {
    pub(crate) fn push(&mut self, text: &str) -> String {
        let mut out = String::new();
        for piece in text.split_inclusive('\n') {
            self.line.push_str(piece);
            if piece.ends_with('\n') {
                self.end_line(&mut out);
            } else if self.flowing {
                out.push_str(&std::mem::take(&mut self.line));
            } else if self.fence.is_none() && !self.in_hunk && flows(&self.line, self.after_blank) {
                self.flowing = true;
                self.leaving_out = false;
                out.push_str(&std::mem::take(&mut self.line));
            }
        }
        out
    }

    /// The text stops here: a tool runs, or the reply is over. Closes whatever
    /// was open.
    pub(crate) fn finish(&mut self) -> String {
        let mut out = String::new();
        if !self.line.is_empty() || self.flowing {
            self.end_line(&mut out);
        }
        *self = Self::default();
        out
    }

    fn end_line(&mut self, out: &mut String) {
        let line = std::mem::take(&mut self.line);
        if std::mem::take(&mut self.flowing) {
            out.push_str(line.trim_end());
            out.push('\n');
            self.after_blank = false;
            return;
        }
        let kind = kind(&line, self.after_blank);
        if let Some((mark, length)) = self.fence {
            // Only a bare run of the same mark, as long, closes it.
            let closes = matches!(kind, Line::Fence(m, n) if m == mark && n >= length)
                && line.trim().chars().all(|c| c == mark);
            if closes {
                self.fence = None;
                self.after_blank = true;
            }
            return;
        }
        if self.in_hunk && line.starts_with([' ', '+', '-', '\\']) {
            return;
        }
        self.in_hunk = line.starts_with("@@ ");
        // An indented code block continues across consecutive indented lines.
        self.after_blank =
            kind == Line::Blank || (self.after_blank && kind == Line::Shown && indented(&line));
        match kind {
            Line::Blank => {}
            Line::Prose => {
                self.leaving_out = false;
                out.push_str(line.trim_end());
                out.push('\n');
            }
            Line::Fence(..) | Line::Shown => {
                if let Line::Fence(mark, length) = kind {
                    self.fence = Some((mark, length));
                }
                if !std::mem::replace(&mut self.leaving_out, true) {
                    out.push_str(if self.english {
                        "You can see it on screen."
                    } else {
                        SHOWN
                    });
                    out.push('\n');
                }
            }
        }
    }
}

fn indented(line: &str) -> bool {
    line.starts_with("    ") || line.starts_with('\t')
}

fn kind(line: &str, after_blank: bool) -> Line {
    let text = line.trim();
    if text.is_empty() {
        return Line::Blank;
    }
    for mark in ['`', '~'] {
        let length = text.chars().take_while(|c| *c == mark).count();
        // "```code```" on one line is inline code.
        if length >= 3 && !text[length..].contains(mark) || length == text.len() && length >= 3 {
            return Line::Fence(mark, length);
        }
    }
    let shown = indented(line) && after_blank && !is_item(text)
        || text.starts_with('|')
        || text.starts_with('<') && text.ends_with('>')
        || ["diff --git ", "@@ ", "+++ ", "--- ", "index "]
            .iter()
            .any(|mark| text.starts_with(mark))
        || is_rule(text)
        || is_log(text);
    if shown { Line::Shown } else { Line::Prose }
}

/// Whether what has arrived of a line already says it is prose, so that a long
/// paragraph is heard as it is written.
fn flows(line: &str, after_blank: bool) -> bool {
    let text = line.trim_start();
    // A few words, or a short sentence that is over: by then a log's time
    // stamp or a diff's header would show.
    let over = text.ends_with(' ') && text.trim_end().ends_with(['.', '!', '?', '…']);
    (over || text.split_whitespace().count() > 4)
        && text.starts_with(|c: char| c.is_alphabetic() || "¿¡\"«*_(#-".contains(c))
        && kind(line, after_blank) == Line::Prose
}

fn is_item(text: &str) -> bool {
    let number = text.trim_start_matches(|c: char| c.is_ascii_digit());
    ["- ", "* ", "+ "].iter().any(|m| text.starts_with(m))
        || number.len() < text.len() && (number.starts_with(". ") || number.starts_with(") "))
}

/// A divider: "---", "***", "===".
fn is_rule(text: &str) -> bool {
    let mut marks = text.chars().filter(|c| !c.is_whitespace());
    let first = marks.next().unwrap_or(' ');
    "-*_=".contains(first) && text.len() >= 3 && marks.all(|c| c == first)
}

/// A line of output pasted without a fence: it opens with a time, a level or a
/// prompt, or is mostly symbols, not counting references: "#536, #537".
fn is_log(text: &str) -> bool {
    let first = text.split_whitespace().next().unwrap_or("");
    let bare = first.trim_matches(|c: char| "[]():".contains(c));
    let digits = bare.chars().filter(char::is_ascii_digit).count();
    let is_time = !is_reference(first)
        && digits >= 4
        && (bare.contains(':') || bare.matches('-').count() == 2);
    let is_level = ["ERROR", "WARN", "WARNING", "INFO", "DEBUG", "TRACE"].contains(&bare)
        || text.starts_with("error[")
        || text.starts_with("warning:");
    let letters: usize = text
        .split_inclusive(char::is_whitespace)
        .map(|word| {
            let said = |c: &char| is_reference(word) || c.is_alphabetic() || c.is_whitespace();
            word.chars().filter(said).count()
        })
        .sum();
    let total = text.chars().count();
    is_time || is_level || text.starts_with("$ ") || total > 12 && letters * 2 < total
}

/// Whether `word` only names issues or pull requests: "(#536),", "#536/#537",
/// "**[#536](https://…)**".
fn is_reference(word: &str) -> bool {
    let shown = word.split("](").next().unwrap_or(word);
    let mut names = shown
        .split(|c: char| c != '#' && !c.is_alphanumeric())
        .filter(|name| !name.is_empty())
        .peekable();
    let number = |name: &str| {
        name.strip_prefix('#')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    names.peek().is_some() && names.all(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What is said of `text`, arriving in pieces of `size` characters.
    fn said(text: &str, size: usize) -> String {
        let mut prose = Prose::default();
        let chars: Vec<char> = text.chars().collect();
        let mut out = String::new();
        for piece in chars.chunks(size) {
            out += &prose.push(&piece.iter().collect::<String>());
        }
        out + &prose.finish()
    }

    #[test]
    fn code_diffs_tables_and_logs_are_left_on_screen() {
        let reply = "Encontré el error en la función.\n\n```rust\nfn main() {}\n\nlet x = 1;\n```\n\
            Ahora paso los tests.\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nEl resultado:\n\n\
            2026-01-01T10:00:00 INFO started\n[10:00:01] listening\nerror[E0308]: mismatched types\n\n\
            @@ -1,2 +1,2 @@\n\nY con esto termino el cambio de hoy.";
        let whole = format!(
            "Encontré el error en la función.\n{SHOWN}\nAhora paso los tests.\n{SHOWN}\n\
             El resultado:\n{SHOWN}\nY con esto termino el cambio de hoy.\n"
        );
        for size in [1, 2, 7, 40, 1000] {
            assert_eq!(said(reply, size), whole, "in pieces of {size}");
        }
    }

    #[test]
    fn lines_of_references_are_prose() {
        for line in [
            "#536, #537, #538",
            "#536-#537-#538",
            "- [#536](https://github.com/o/r/pull/536)",
            "**#536**/**#537**, `#538` (#539).",
            "[#536](https://github.com/o/r/pull/536), [#537](https://github.com/o/r/pull/537)",
        ] {
            for size in [1, 3, 7, 1000] {
                assert_eq!(said(line, size), format!("{line}\n"), "in pieces of {size}");
            }
        }
        for line in [
            "#12 0.345 56.7% 1/8",
            "#0 0x00007f8a 0x1 ()",
            "#525abc; #00ff00; #123456ff",
            "[1](2)[3](4)[5](6)",
            "    #536, #537, #538",
            "| #536 | #537 |",
        ] {
            assert_eq!(
                said(&format!("Así:\n\n{line}"), 1),
                format!("Así:\n{SHOWN}\n"),
                "{line}"
            );
        }
    }

    #[test]
    fn multiline_code_and_diff_bodies_stay_on_screen() {
        let reply = "Así:\n\n    let a = 1;\n    let b = 2;\n\n@@ -1,2 +1,2 @@\n-old\n+new\n this context has several words here\nListo.";
        for size in [1, 5, 1000] {
            assert_eq!(said(reply, size), format!("Así:\n{SHOWN}\nListo.\n"));
        }
    }

    #[test]
    fn a_fence_closes_only_with_its_own_mark() {
        let reply = "Mira:\n````md\n```rust\nno se dice\n```\ntampoco\n````\nListo.";
        for size in [1, 5, 1000] {
            assert_eq!(said(reply, size), format!("Mira:\n{SHOWN}\nListo.\n"));
        }
        // Never closed: nothing of it is said.
        assert_eq!(said("```\nsecreto\nmás", 3), format!("{SHOWN}\n"));
    }

    #[test]
    fn lists_headings_and_inline_code_are_prose() {
        let reply =
            "## Cambios\n\n- Moví `foo()` a otro archivo\n    - y su test\n1. Primero esto\n";
        assert_eq!(said(reply, 3), reply.replace("\n\n", "\n"));
        assert_eq!(said("    let a = 1;\n", 4), "    let a = 1;\n");
        assert_eq!(
            said("Así:\n\n    let a = 1;\n", 4),
            format!("Así:\n{SHOWN}\n")
        );
    }

    #[test]
    fn a_long_paragraph_is_heard_as_it_is_written() {
        let mut prose = Prose::default();
        assert_eq!(prose.push("Ya terminé"), "");
        assert_eq!(
            prose.push(" de revisar el módulo. Ahora"),
            "Ya terminé de revisar el módulo. Ahora"
        );
        assert_eq!(prose.push(" sigo"), " sigo");
        assert_eq!(prose.push(" con otro.\nY"), " con otro.\n");
        assert_eq!(prose.push(" listo. "), "Y listo. ");
    }

    #[test]
    fn a_tool_call_closes_what_was_open() {
        let mut prose = Prose::default();
        prose.push("Miro el archivo");
        assert_eq!(prose.finish(), "Miro el archivo\n");
        prose.push("```\nabierto");
        prose.finish();
        assert_eq!(prose.push("Sigo.\n"), "Sigo.\n");
    }
}
