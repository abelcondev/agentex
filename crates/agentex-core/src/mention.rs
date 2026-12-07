//! `@path` mentions in a prompt. Image files go with the prompt as images
//! ([`crate::image::mentions`]); other files and folders are shown to the
//! model as context, in a reminder after the prompt, as ZCode's "@ to add
//! context" does, and count as read for write/edit.

use std::path::{Path, PathBuf};

use crate::prompt::REMINDER_TAG;

/// Bytes of a mentioned file the model is shown.
const MAX_FILE_BYTES: usize = 100 << 10;
/// Entries of a mentioned folder listed.
const MAX_DIR_ENTRIES: usize = 200;

/// The words of `prompt` written as `@token` or `@"token with spaces"`, at
/// the start of a word (so emails don't count), without trailing
/// punctuation, `~/` expanded.
pub fn tokens(prompt: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(off) = prompt[from..].find('@') {
        let at = from + off;
        from = at + 1;
        if prompt[..at]
            .chars()
            .next_back()
            .is_some_and(|c| !c.is_whitespace())
        {
            continue;
        }
        let rest = &prompt[at + 1..];
        let token = if let Some(quoted) = rest.strip_prefix('"') {
            let Some(end) = quoted.find('"') else {
                continue;
            };
            &quoted[..end]
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            rest[..end].trim_end_matches([',', ';', ')', '?', '!'])
        };
        let token = token.strip_suffix('.').unwrap_or(token);
        if token.is_empty() {
            continue;
        }
        out.push(match token.strip_prefix("~/") {
            Some(t) => dirs::home_dir().map_or_else(|| PathBuf::from(token), |h| h.join(t)),
            None => PathBuf::from(token),
        });
    }
    out
}

/// How `prompt` mentions a path: `@path`, quoted when it has a space.
pub fn mention(path: &str) -> String {
    if path.contains(char::is_whitespace) {
        format!("@\"{path}\"")
    } else {
        format!("@{path}")
    }
}

/// The files (not images) and folders `prompt` mentions that exist, resolved
/// against `cwd`, each once.
pub fn paths(prompt: &str, cwd: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for token in tokens(prompt) {
        if crate::image::is_image_path(&token) {
            continue;
        }
        let path = crate::tools::resolve(cwd, &token.to_string_lossy());
        if path.exists() && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// The reminder showing the model what `prompt` mentions, or `None` when it
/// mentions no file or folder. Returns the files shown, which count as read.
pub fn context(prompt: &str, cwd: &Path) -> Option<(String, Vec<PathBuf>)> {
    let paths = paths(prompt, cwd);
    if paths.is_empty() {
        return None;
    }
    let mut text = format!(
        "{REMINDER_TAG}\nThe user mentioned these with @; their contents as of now follow, so you don't need to read them again unless they change."
    );
    let mut read = Vec::new();
    for path in paths {
        let shown = crate::tools::display_path(cwd, &path.to_string_lossy());
        if path.is_dir() {
            let mut names: Vec<String> = std::fs::read_dir(&path)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    if e.file_type().is_ok_and(|t| t.is_dir()) {
                        name + "/"
                    } else {
                        name
                    }
                })
                .collect();
            names.sort();
            let more = names.len().saturating_sub(MAX_DIR_ENTRIES);
            names.truncate(MAX_DIR_ENTRIES);
            text.push_str(&format!(
                "\n<folder path=\"{shown}\">\n{}",
                names.join("\n")
            ));
            if more > 0 {
                text.push_str(&format!("\n… and {more} more"));
            }
            text.push_str("\n</folder>");
            continue;
        }
        let body = match std::fs::read(&path) {
            Ok(bytes) => match std::str::from_utf8(&bytes) {
                Ok(s) if s.len() > MAX_FILE_BYTES => {
                    let mut cut = MAX_FILE_BYTES;
                    while !s.is_char_boundary(cut) {
                        cut -= 1;
                    }
                    format!(
                        "{}\n… (truncated at {MAX_FILE_BYTES} bytes of {}; read the rest with the read tool)",
                        &s[..cut],
                        s.len()
                    )
                }
                Ok(s) => {
                    read.push(path.clone());
                    s.to_string()
                }
                Err(_) => "(not a text file)".into(),
            },
            Err(e) => format!("(could not read it: {e})"),
        };
        text.push_str(&format!("\n<file path=\"{shown}\">\n{body}\n</file>"));
    }
    text.push_str("\n</system-reminder>");
    Some((text, read))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_skip_emails_and_trailing_punctuation() {
        assert_eq!(
            tokens("see @src/main.rs, and @\"my notes.md\". mail me@x.org @"),
            [PathBuf::from("src/main.rs"), PathBuf::from("my notes.md")]
        );
        assert_eq!(mention("a b.md"), "@\"a b.md\"");
        assert_eq!(mention("src/x.rs"), "@src/x.rs");
    }

    #[test]
    fn context_shows_files_and_folders_but_not_images() {
        let dir = std::env::temp_dir().join(format!("agentex-mention-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.join("shot.png"), "x").unwrap();
        assert!(context("no mentions @missing.rs", &dir).is_none());
        let (text, read) = context(
            "look at @src/main.rs and @src and @shot.png and @src/main.rs",
            &dir,
        )
        .unwrap();
        assert!(text.starts_with(REMINDER_TAG));
        assert!(text.contains("<file path=\"src/main.rs\">\nfn main() {}\n\n</file>"));
        assert!(text.contains("<folder path=\"src\">\nmain.rs\n</folder>"));
        assert!(!text.contains("shot.png"));
        assert_eq!(text.matches("<file ").count(), 1);
        assert_eq!(read, [dir.join("src/main.rs")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
