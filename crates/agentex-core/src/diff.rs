//! Unified diffs of the changes `write` and `edit` would make, for permission
//! prompts and transcripts.

use std::path::Path;
use std::time::Duration;

use serde_json::Value;
use similar::TextDiff;

const CONTEXT_LINES: usize = 3;

/// Unified diff of `old` → `new` with `---`/`+++` headers naming `path`.
/// Empty when nothing changes.
pub fn unified(path: &str, old: &str, new: &str) -> String {
    if old == new {
        return String::new();
    }
    let diff = TextDiff::configure()
        .timeout(Duration::from_millis(500))
        .diff_lines(old, new);
    let from = if old.is_empty() {
        "/dev/null".to_string()
    } else {
        format!("a/{path}")
    };
    let to = if new.is_empty() {
        "/dev/null".to_string()
    } else {
        format!("b/{path}")
    };
    let mut out = format!("--- {from}\n+++ {to}\n");
    for hunk in diff
        .unified_diff()
        .context_radius(CONTEXT_LINES)
        .iter_hunks()
    {
        out.push_str(&hunk.to_string());
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// The diff a `write` or `edit` call would apply to the file on disk, computed
/// before it runs. Falls back to [`from_input`] when the edit can't be located
/// in the file (the tool will then fail and report why).
pub fn for_call(name: &str, input: &Value, cwd: &Path) -> Option<String> {
    if name == crate::workflow::TOOL {
        // The script the user confirms, as a new file.
        return crate::workflow::script_of(input, cwd).map(|s| unified("workflow.js", "", &s));
    }
    let raw = input["path"].as_str()?;
    let path = crate::tools::resolve(cwd, raw);
    let shown = display_path(&path, cwd);
    let current = std::fs::read_to_string(&path).ok();
    match name {
        "write" => {
            let content = input["content"].as_str()?;
            Some(unified(&shown, current.as_deref().unwrap_or(""), content))
        }
        "edit" => {
            let old = input["old_string"].as_str()?;
            let new = input["new_string"].as_str()?;
            let all = input["replace_all"].as_bool().unwrap_or(false);
            match current {
                Some(text) if !old.is_empty() && (all || text.matches(old).count() == 1) => {
                    Some(unified(&shown, &text, &text.replace(old, new)))
                }
                _ => from_input(name, input),
            }
        }
        _ => None,
    }
}

/// A diff built from the call's arguments alone, without reading the file: the
/// edited snippet, or a written file as all additions. Line numbers are relative
/// to the snippet. Used for saved transcripts, where the file has since changed.
pub fn from_input(name: &str, input: &Value) -> Option<String> {
    let path = input["path"].as_str()?;
    match name {
        "write" => Some(unified(path, "", input["content"].as_str()?)),
        "edit" => {
            let (old, new) = (input["old_string"].as_str()?, input["new_string"].as_str()?);
            // Line diffs need a trailing newline on both sides to pair the last lines.
            let nl = |s: &str| {
                if s.ends_with('\n') {
                    s.to_string()
                } else {
                    format!("{s}\n")
                }
            };
            Some(unified(path, &nl(old), &nl(new)))
        }
        _ => None,
    }
}

fn display_path(path: &Path, cwd: &Path) -> String {
    path.strip_prefix(cwd).unwrap_or(path).display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn edit_diff_has_context_and_line_numbers() {
        let dir = std::env::temp_dir().join(format!("agentex-diff-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        std::fs::write(dir.join("f.txt"), &text).unwrap();
        let input = json!({"path": "f.txt", "old_string": "line 10\n", "new_string": "ten\n"});
        let d = for_call("edit", &input, &dir).unwrap();
        assert!(d.starts_with("--- a/f.txt\n+++ b/f.txt\n"), "{d}");
        assert!(d.contains("@@ -7,7 +7,7 @@"), "{d}");
        assert!(d.contains("-line 10\n+ten\n"), "{d}");
        assert!(d.contains(" line 9\n") && !d.contains("line 2\n"), "{d}");

        // Ambiguous match: fall back to the snippet.
        let input = json!({"path": "f.txt", "old_string": "line 1", "new_string": "x"});
        let d = for_call("edit", &input, &dir).unwrap();
        assert!(d.contains("@@ -1 +1 @@\n-line 1\n+x\n"), "{d}");

        // New file: all additions from /dev/null.
        let input = json!({"path": "new.txt", "content": "a\nb\n"});
        let d = for_call("write", &input, &dir).unwrap();
        assert!(
            d.starts_with("--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1,2 @@\n+a\n+b\n"),
            "{d}"
        );

        // Overwrite with the same content: empty diff.
        let input = json!({"path": "f.txt", "content": text});
        assert_eq!(for_call("write", &input, &dir).unwrap(), "");
        assert!(for_call("bash", &json!({"command": "ls"}), &dir).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
