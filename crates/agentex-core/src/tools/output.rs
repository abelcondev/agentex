//! Model-facing bash output: keep long results useful without filling the
//! context, and leave the complete text on disk for an explicit `read`.

use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Short commands are returned verbatim. The byte limit also catches a single
/// very long line, which a line-only limit would miss. Both are comfortably
/// below the foreground capture cap and the general 30k-char tool cap.
pub const TRIM_LINES: usize = 80;
pub const TRIM_BYTES: usize = 64 << 10;
const CONTEXT_LINES: usize = 2;
const TAIL_LINES: usize = 30;
/// Leave room for the header and omission markers within the ~150-line cap.
const MAX_KEPT_LINES: usize = 120;
/// Stay below the general 30k-character tool cap, even with long lines.
const MAX_TRIMMED_BYTES: usize = 24 << 10;

/// A unique file under the session data directory's temporary output area.
pub fn output_file(dir: &Path) -> std::io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    loop {
        let path = dir.join(format!("bash-{}.txt", crate::session::new_id()));
        match File::create_new(&path) {
            Ok(_) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Save text that is about to be trimmed, for the model's `read` tool.
pub fn save(text: &str, dir: &Path) -> std::io::Result<PathBuf> {
    let path = output_file(dir)?;
    let mut file = File::create(&path)?;
    file.write_all(text.as_bytes())?;
    file.flush()?;
    Ok(path)
}

pub fn needs_trim(text: &str) -> bool {
    text.len() > TRIM_BYTES || text.lines().take(TRIM_LINES + 1).count() > TRIM_LINES
}

/// Keep failure lines with a little context and the end of the command. The
/// result is capped at roughly 150 lines; the header always points at the
/// complete output and tells the model how to page through it.
pub fn trim(text: &str, full_output: &Path) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let mut selected = vec![false; total];
    let tail_start = total.saturating_sub(TAIL_LINES);
    for slot in &mut selected[tail_start..] {
        *slot = true;
    }

    // Select every failure window first. If there are too many, sample the
    // failure lines evenly rather than letting early failures flood the result.
    let failures: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| looks_like_failure(line).then_some(i))
        .collect();
    let room = MAX_KEPT_LINES.saturating_sub(TAIL_LINES.min(total));
    if failures.len() > room {
        for n in 0..room {
            selected[failures[n * failures.len() / room]] = true;
        }
    } else {
        for i in failures {
            let start = i.saturating_sub(CONTEXT_LINES);
            let end = (i + CONTEXT_LINES + 1).min(total);
            for slot in &mut selected[start..end] {
                *slot = true;
            }
        }
    }

    let kept = selected.iter().filter(|&&keep| keep).count();
    let kept_bytes: usize = lines
        .iter()
        .zip(&selected)
        .filter(|(_, keep)| **keep)
        .map(|(line, _)| line.len())
        .sum();
    let omitted = total - kept;
    let omitted_bytes = text.len().saturating_sub(kept_bytes);
    let mut out = format!(
        "[bash output trimmed: kept {kept} of {total} lines; omitted {omitted} lines ({omitted_bytes} bytes). Full output: {}. Use read with offset/limit to inspect it.]",
        full_output.display()
    );
    let mut previous = None;
    let mut marked_omission = false;
    let mut remaining = MAX_TRIMMED_BYTES;
    let mut selected_left = kept;
    for (i, line) in lines.iter().enumerate() {
        if !selected[i] {
            continue;
        }
        if let Some(previous_line) = previous
            && previous_line + 1 != i
            && !marked_omission
        {
            out.push_str("\n… [output omitted]");
            marked_omission = true;
        }
        out.push('\n');
        let line_budget = (remaining / selected_left).max(24);
        let mut end = line.len().min(line_budget.saturating_sub(3));
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        out.push_str(&line[..end]);
        remaining = remaining.saturating_sub(end + 4);
        selected_left -= 1;
        if end < line.len() {
            out.push('…');
        }
        previous = Some(i);
    }
    out
}

fn looks_like_failure(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    [
        "error",
        "failed",
        "failure",
        "fatal",
        "panic",
        "exception",
        "traceback",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Foreground shell capture has already written `full_output`; short results
/// need no artifact, while long results get a stable pointer to the file.
pub fn finish_foreground(text: String, full_output: &Path) -> String {
    if !needs_trim(&text) {
        let _ = fs::remove_file(full_output);
        text
    } else {
        trim(&text, full_output)
    }
}

/// `bash_output` reads from the shell's bounded buffer. Prefer the transcript
/// already being written alongside it; older shell handles without one save
/// exactly the text that would otherwise be returned.
pub fn finish_background(text: String, full_output: Option<&Path>, dir: &Path) -> String {
    if !needs_trim(&text) {
        return text;
    }
    let path = match full_output {
        Some(path) if path.is_file() => path.to_path_buf(),
        _ => match save(&text, dir) {
            Ok(path) => path,
            // A filesystem failure must not lose the command result. The normal
            // tool cap still applies in `finish`.
            Err(_) => return text,
        },
    };
    trim(&text, &path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path() -> PathBuf {
        PathBuf::from("/tmp/agentex-test-output.txt")
    }

    #[test]
    fn under_limit_is_untouched() {
        let text = format!(
            "{}\n",
            (0..TRIM_LINES)
                .map(|_| "short line")
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(!needs_trim(&text));
        assert_eq!(
            finish_background(text.clone(), None, Path::new("/unused")),
            text
        );
    }

    #[test]
    fn keeps_errors_with_context_and_the_tail() {
        let mut lines = (0..300).map(|i| format!("line {i}")).collect::<Vec<_>>();
        lines[99] = "ERROR: something failed".into();
        let text = format!("{}\n", lines.join("\n"));
        assert!(needs_trim(&text));
        let out = trim(&text, &path());
        assert!(out.contains("omitted"));
        assert!(out.contains("Full output: /tmp/agentex-test-output.txt"));
        assert!(out.contains("Use read with offset/limit"));
        assert!(out.contains("line 97\nline 98\nERROR: something failed\nline 100\nline 101"));
        assert!(out.contains("line 298\nline 299"));
        assert!(out.lines().count() <= 150, "{} lines", out.lines().count());
    }

    #[test]
    fn failure_windows_stay_within_the_line_cap() {
        let lines = (0..1000)
            .map(|i| {
                if i % 3 == 0 {
                    format!("ERROR {i}")
                } else {
                    format!("line {i}")
                }
            })
            .collect::<Vec<_>>();
        let out = trim(&format!("{}\n", lines.join("\n")), &path());
        assert!(out.lines().count() <= 150, "{} lines", out.lines().count());
        assert!(out.contains("ERROR 999"), "{out}");
    }

    #[test]
    fn byte_limit_catches_one_long_line_and_preserves_utf8() {
        let text = format!("{}\n{}", "é".repeat(TRIM_BYTES / 2 + 1), "tail");
        assert!(needs_trim(&text));
        let out = trim(&text, &path());
        assert!(out.contains("Full output:"));
        assert!(out.ends_with("tail"));
        assert!(out.is_char_boundary(out.len()));
    }

    #[test]
    fn long_selected_lines_stay_below_the_global_tool_cap() {
        let text = (0..200)
            .map(|i| format!("{i}: {}", "é".repeat(400)))
            .collect::<Vec<_>>()
            .join("\n");
        let out = trim(&text, &path());
        assert!(out.len() < 24 * 1024 + 512, "{} bytes", out.len());
        assert!(out.lines().last().unwrap().starts_with("199:"), "{out}");
        assert_eq!(out.matches('…').count(), 0);
    }

    #[test]
    fn omitted_regions_have_one_marker() {
        let lines = (0..200).map(|i| format!("line {i}")).collect::<Vec<_>>();
        let out = trim(&lines.join("\n"), &path());
        assert!(out.contains("omitted 170 lines"), "{out}");
        assert!(out.contains("kept 30 of 200 lines; omitted 170 lines"));
    }

    #[test]
    fn save_round_trips_utf8() {
        let dir = std::env::temp_dir().join(format!("agentex-output-test-{}", std::process::id()));
        let text = "one\n日本語\nthree\n";
        let path = save(text, &dir).unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), text);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn every_failure_keyword_is_recognized() {
        for line in [
            "error: bad",
            "FAILED tests",
            "failure",
            "fatal: no",
            "thread panicked",
            "exception",
            "Traceback (most recent call last):",
        ] {
            assert!(looks_like_failure(line), "{line}");
        }
        assert!(!looks_like_failure("everything succeeded"));
    }
}
