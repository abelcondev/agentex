//! Session persistence: one JSON file per conversation under
//! `~/.local/share/agentex/sessions/` (or `$AGENTEX_DATA_DIR/sessions/`).
//!
//! History is stored exactly as it was sent, including thinking blocks and
//! their signatures, so a resumed conversation replays byte-for-byte.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};

use crate::agent::Mode;
use crate::checkpoint::Checkpoint;
use crate::message::{Block, Message, Role, Usage};
use crate::tools::Todo;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub cwd: PathBuf,
    /// Short label: the custom title if set, else the first user prompt.
    #[serde(default)]
    pub title: String,
    /// The title the user set, kept over the derived one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_title: Option<String>,
    pub provider: String,
    pub model: String,
    /// The reasoning effort picked for the chat; `None` (and sessions saved
    /// before it was kept) takes the provider's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub mode: Mode,
    /// In plan mode: the mode an approved plan goes back to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_plan_mode: Option<Mode>,
    /// Unix milliseconds.
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub history: Vec<Message>,
    /// One per prompt, for rewind.
    #[serde(default)]
    pub checkpoints: Vec<Checkpoint>,
    /// Code-only rewinds the model has not been told about yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rewind_notices: Vec<String>,
    /// The todo list, which compaction removes from the history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub todos: Vec<Todo>,
    /// The engine's own conversation id (Claude Code's session id), for a
    /// session that runs on one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_session: Option<String>,
}

/// A session without its history, for listings.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct SessionMeta {
    pub id: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub title: String,
    pub provider: String,
    pub model: String,
    pub created_at: u64,
    pub updated_at: u64,
}

/// `$AGENTEX_DATA_DIR`, or `~/.local/share/agentex`.
pub fn data_dir() -> PathBuf {
    std::env::var_os("AGENTEX_DATA_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".local")
                .join("share")
                .join("agentex")
        })
}

/// One data directory for every test of this crate: tests run in
/// parallel, so they must not each set `AGENTEX_DATA_DIR`.
#[cfg(test)]
pub(crate) fn test_data_dir() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("agentex-test-{}", new_id()));
        // SAFETY: set once, before any test reads it.
        unsafe { std::env::set_var("AGENTEX_DATA_DIR", &dir) };
        dir
    })
    .clone()
}

pub fn sessions_dir() -> PathBuf {
    data_dir().join("sessions")
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// A sortable, filename-safe id such as `20261205-143012-3f9a`. The suffix
/// starts at a random value per process and counts up, so ids made by one
/// process in the same second never collide.
pub fn new_id() -> String {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: OnceLock<AtomicU32> = OnceLock::new();
    let next = NEXT.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        AtomicU32::new(nanos ^ std::process::id())
    });
    let suffix = next.fetch_add(1, Ordering::Relaxed) & 0xffff;
    format!(
        "{}-{suffix:04x}",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    )
}

fn path_for(id: &str) -> Result<PathBuf> {
    if id.is_empty() || id.contains(['/', '\\']) || id.starts_with('.') {
        return Err(anyhow!("invalid session id '{id}'"));
    }
    Ok(sessions_dir().join(format!("{id}.json")))
}

/// Whether `history` starts with a compaction summary.
pub fn is_compacted(history: &[Message]) -> bool {
    history.first().is_some_and(|m| {
        m.role == Role::User
            && m.content.iter().any(|b| {
                matches!(b, Block::Text { text } if text.starts_with(crate::compact::SUMMARY_MARKER))
            })
    })
}

/// The title of `history`: after compaction the first prompt is gone, so it
/// is `before` (the title the session had), when there is one.
pub fn derived_title(history: &[Message], before: &str) -> String {
    if is_compacted(history) && !before.is_empty() {
        before.to_string()
    } else {
        title_from(history)
    }
}

/// First user text in the history (not a summary or a hidden text), on one
/// line, at most 80 chars.
pub fn title_from(history: &[Message]) -> String {
    let text = history
        .iter()
        .filter(|m| m.role == Role::User)
        .flat_map(|m| &m.content)
        .find_map(|b| match b {
            Block::Text { text }
                if !text.starts_with(crate::compact::SUMMARY_MARKER) && !is_hidden(text) =>
            {
                Some(text.as_str())
            }
            _ => None,
        })
        .unwrap_or_default();
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(80) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line,
    }
}

impl Session {
    /// Writes the session atomically (temp file + rename).
    pub fn save(&self) -> Result<()> {
        let path = path_for(&self.id)?;
        let dir = path.parent().expect("sessions dir");
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        // Unique per write, so two saves at once never share a temp file.
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = path.with_extension(format!("json.{}-{n}.tmp", std::process::id()));
        std::fs::write(&tmp, serde_json::to_vec(self)?)
            .with_context(|| format!("writing {}", tmp.display()))?;
        std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    pub fn load(id: &str) -> Result<Self> {
        let path = path_for(id)?;
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("no session '{id}' ({})", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }
}

/// Deletes a saved session; a missing one is not an error.
pub fn remove(id: &str) -> Result<()> {
    crate::tools::output::remove_session(id);
    match std::fs::remove_file(path_for(id)?) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Saved sessions, most recently updated first; only those for `cwd` if given.
/// Unreadable files are skipped.
pub fn list(cwd: Option<&Path>) -> Vec<SessionMeta> {
    scan(&sessions_dir(), cwd, |path| read_meta(&path))
}

fn read_meta(path: &Path) -> Option<SessionMeta> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

fn scan(
    dir: &Path,
    cwd: Option<&Path>,
    read: impl FnMut(PathBuf) -> Option<SessionMeta>,
) -> Vec<SessionMeta> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|path| path.extension().is_some_and(|x| x == "json"))
        .filter_map(read)
        .filter(|m| cwd.is_none_or(|c| m.cwd == c))
        .collect();
    out.sort_by_key(|m| std::cmp::Reverse(m.updated_at));
    out
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: SystemTime,
    // Rename can preserve size and mtime. ctime also catches in-place
    // edits by tools that restore the original mtime.
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(not(unix))]
    created: SystemTime,
}

impl FileStamp {
    fn for_path(path: &Path) -> Option<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;

        let m = path.metadata().ok()?;
        Some(Self {
            len: m.len(),
            modified: m.modified().ok()?,
            #[cfg(unix)]
            identity: (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()),
            #[cfg(not(unix))]
            created: m.created().ok()?,
        })
    }
}

/// Reusable metadata for all saved sessions. Keep one per listing worker.
#[derive(Default)]
pub struct SessionIndex {
    entries: HashMap<PathBuf, (FileStamp, SessionMeta)>,
    #[cfg(test)]
    reads: usize,
}

impl SessionIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Like `list(None)`, reusing metadata for unchanged files.
    pub fn refresh(&mut self) -> Vec<SessionMeta> {
        self.refresh_in(&sessions_dir())
    }

    fn refresh_in(&mut self, dir: &Path) -> Vec<SessionMeta> {
        // Rebuild from current paths so deletions and directory switches
        // evict old entries even when the directory disappears.
        let mut previous = std::mem::take(&mut self.entries);
        scan(dir, None, |path| {
            let stamp = FileStamp::for_path(&path);
            let cached = previous
                .remove(&path)
                .filter(|(old, _)| Some(old) == stamp.as_ref());
            let meta = match cached {
                Some((_, meta)) => meta,
                None => {
                    #[cfg(test)]
                    {
                        self.reads += 1;
                    }
                    read_meta(&path)?
                }
            };
            if let Some(stamp) = stamp {
                self.entries.insert(path, (stamp, meta.clone()));
            }
            Some(meta)
        })
    }
}

/// The most recently updated session for `cwd`.
pub fn latest(cwd: &Path) -> Option<SessionMeta> {
    list(Some(cwd)).into_iter().next()
}

const FORK_PREFIX: &str = "This session was forked from a previous session.";

/// What the model is told in a forked session, as ZCode words it. `prompt`
/// is the prompt the fork went back to before, if it did.
pub fn fork_notice(parent: &str, prompt: Option<&str>) -> String {
    let point = match prompt {
        Some(p) => format!(
            "The fork point is just before the prompt \u{201c}{}\u{201d}.",
            crate::checkpoint::short_prompt(p)
        ),
        None => "The fork point is the end of that conversation.".into(),
    };
    [
        FORK_PREFIX,
        &format!("parentSessionId: {parent}"),
        &point,
        "No workspace checkpoint was restored for this fork.",
        "Continue from this fork. Do not assume messages after the fork point happened in this session.",
    ]
    .join("\n")
}

/// Whether a user text block is for the model only: hook context, a rewind
/// or fork notice, what a /command or skill added to the prompt, or a
/// background task's notification.
pub fn is_hidden(text: &str) -> bool {
    crate::tasks::is_notification(text)
        || crate::hooks::is_context(text)
        || crate::checkpoint::is_notice(text)
        || text.starts_with(FORK_PREFIX)
        || text.starts_with(crate::prompt::COMMAND_TAG)
        || text.starts_with(crate::prompt::REMINDER_TAG)
}

/// "just now", "5m ago", "3h ago", "2d ago", or a date.
pub fn ago(ms: u64) -> String {
    let secs = now_ms().saturating_sub(ms) / 1000;
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{}m ago", secs / 60),
        3600..86_400 => format!("{}h ago", secs / 3600),
        86_400..604_800 => format!("{}d ago", secs / 86_400),
        _ => chrono::DateTime::from_timestamp_millis(ms as i64)
            .map(|d| {
                d.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d")
                    .to_string()
            })
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Block;

    fn fixture(id: &str, updated: u64) -> String {
        serde_json::json!({
            "id": id, "cwd": format!("/{id}"), "provider": "test", "model": "m",
            "created_at": 1, "updated_at": updated, "history": [], "legacy": true
        })
        .to_string()
    }

    fn check_scan(index: &mut SessionIndex, dir: &Path, reads: usize) -> Vec<SessionMeta> {
        index.reads = 0;
        let rows = index.refresh_in(dir);
        assert_eq!(index.reads, reads);
        assert_eq!(rows, scan(dir, None, |path| read_meta(&path)));
        rows
    }

    #[test]
    fn index_only_reads_new_or_changed_sessions() {
        use std::fs;

        let dir = test_data_dir().join(new_id());
        fs::create_dir_all(&dir).unwrap();
        let mut index = SessionIndex::new();
        let a = dir.join("a.json");
        let b = dir.join("b.json");
        let tmp = dir.join("a.json.tmp");
        fs::write(&a, fixture("a", 1)).unwrap();
        fs::write(&b, fixture("b", 2)).unwrap();
        fs::write(&tmp, fixture("a", 4)).unwrap();
        assert_eq!(check_scan(&mut index, &dir, 2)[0].id, "b");
        check_scan(&mut index, &dir, 0);

        fs::write(&a, fixture("a", 3)).unwrap();
        // Make the timestamp change deterministic even on coarse filesystems.
        fs::File::options()
            .write(true)
            .open(&a)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        assert_eq!(check_scan(&mut index, &dir, 1)[0].id, "a");
        fs::File::options()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_modified(UNIX_EPOCH)
            .unwrap();
        fs::rename(&tmp, &a).unwrap();
        assert_eq!(check_scan(&mut index, &dir, 1)[0].updated_at, 4);
        fs::remove_file(&b).unwrap();
        assert_eq!(check_scan(&mut index, &dir, 0).len(), 1);
        fs::write(&b, fixture("b", 4)).unwrap();
        check_scan(&mut index, &dir, 1);
        check_scan(&mut index, &dir, 0);
        fs::remove_dir_all(&dir).unwrap();
        assert!(check_scan(&mut index, &dir, 0).is_empty());
        assert!(index.entries.is_empty());
    }

    #[test]
    fn index_retries_bad_json_and_forgets_previous_directory() {
        use std::fs;

        let root = test_data_dir().join(new_id());
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        let mut index = SessionIndex::new();
        let path = first.join("s.json");
        fs::write(&path, fixture("s", 1)).unwrap();
        check_scan(&mut index, &first, 1);
        fs::write(&path, "{").unwrap();
        assert!(check_scan(&mut index, &first, 1).is_empty());
        check_scan(&mut index, &first, 1);
        fs::write(&path, fixture("s", 2)).unwrap();
        assert_eq!(check_scan(&mut index, &first, 1)[0].updated_at, 2);
        fs::write(second.join("s.json"), fixture("s", 3)).unwrap();
        assert_eq!(check_scan(&mut index, &second, 1)[0].updated_at, 3);
        check_scan(&mut index, &first, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn title_skips_the_compaction_summary() {
        let history = vec![
            Message::user_text(format!(
                "{}\n\nearlier stuff",
                crate::compact::SUMMARY_MARKER
            )),
            Message::user_text("next prompt"),
        ];
        assert!(is_compacted(&history));
        assert_eq!(title_from(&history), "next prompt");
        assert_eq!(derived_title(&history, "first prompt"), "first prompt");
        assert_eq!(derived_title(&history[1..], "first prompt"), "next prompt");
    }

    #[test]
    fn round_trip_keeps_thinking_and_lists_by_cwd() {
        let dir = test_data_dir();

        let history = vec![
            Message::user_text("  fix the\nbug  "),
            Message {
                role: Role::Assistant,
                content: vec![
                    Block::Thinking {
                        thinking: "hmm".into(),
                        signature: Some("sig==".into()),
                    },
                    Block::RedactedThinking { data: "xyz".into() },
                    Block::Text {
                        text: "done".into(),
                    },
                ],
            },
        ];
        let s = Session {
            custom_title: None,
            id: new_id(),
            cwd: PathBuf::from("/tmp/proj"),
            title: title_from(&history),
            provider: "anthropic".into(),
            model: "m".into(),
            effort: Some("high".into()),
            mode: Mode::Plan,
            pre_plan_mode: Some(Mode::AcceptEdits),
            created_at: 1,
            updated_at: now_ms(),
            usage: Usage {
                input_tokens: 5,
                output_tokens: 7,
                cache_read_tokens: 0,
            },
            history,
            checkpoints: vec![Checkpoint::new(1, "fix the bug", 0)],
            rewind_notices: Vec::new(),
            todos: Vec::new(),
            engine_session: None,
        };
        assert_eq!(s.title, "fix the bug");
        s.save().unwrap();

        let back = Session::load(&s.id).unwrap();
        assert_eq!(
            serde_json::to_value(&back.history).unwrap(),
            serde_json::to_value(&s.history).unwrap()
        );
        assert_eq!(back.mode, Mode::Plan);
        assert_eq!(back.pre_plan_mode, Some(Mode::AcceptEdits));
        assert_eq!(back.usage.output_tokens, 7);
        assert_eq!(back.checkpoints[0].message_index, Some(0));

        assert_eq!(list(Some(Path::new("/tmp/proj"))).len(), 1);
        assert!(list(Some(Path::new("/elsewhere"))).is_empty());
        assert_eq!(latest(Path::new("/tmp/proj")).unwrap().id, s.id);
        assert!(Session::load("../etc").is_err());

        assert!(dir.join("sessions").is_dir());
        assert!(SessionIndex::new().refresh().iter().any(|m| m.id == s.id));
    }

    /// Sessions saved while the coordination board existed (#228) carry a
    /// `coordinated` flag, and those create_session started in a worktree
    /// (before #269) a `workspace`; they still load, and both are dropped
    /// on save.
    #[test]
    fn a_session_saved_with_old_orchestration_keys_loads() {
        let json = r#"{"id":"s1","cwd":"/tmp/proj","provider":"deepseek","model":"m",
            "mode":"default","created_at":1,"updated_at":2,"coordinated":true,
            "workspace":"/tmp/other"}"#;
        let s: Session = serde_json::from_str(json).unwrap();
        assert_eq!(s.id, "s1");
        let saved = serde_json::to_string(&s).unwrap();
        assert!(!saved.contains("coordinated") && !saved.contains("workspace"));
        let meta: SessionMeta = serde_json::from_str(json).unwrap();
        assert_eq!(meta.id, "s1");
    }
}
