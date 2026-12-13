//! Session persistence: one JSON file per conversation under
//! `~/.local/share/agentex/sessions/` (or `$AGENTEX_DATA_DIR/sessions/`).
//!
//! History is stored exactly as it was sent, including thinking blocks and
//! their signatures, so a resumed conversation replays byte-for-byte.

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
    /// The title rename_session set, kept over the derived one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_title: Option<String>,
    pub provider: String,
    pub model: String,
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
    /// For a session `create_session` started in a task worktree of its own
    /// (`isolation: "worktree"`): the folder of the session that created
    /// it. Its `cwd` is the worktree, so this is what keeps it one of that
    /// workspace's sessions for the session control tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
}

/// A session without its history, for listings.
#[derive(Clone, Debug, Deserialize)]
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
    let mut out: Vec<SessionMeta> = read_all()
        .into_iter()
        .filter(|m: &SessionMeta| cwd.is_none_or(|c| m.cwd == c))
        .collect();
    out.sort_by_key(|m| std::cmp::Reverse(m.updated_at));
    out
}

/// The saved sessions of the workspace `cwd`, as the session control tools
/// see it: those in `cwd`, and those a session there created in a worktree
/// of their own (see [`Session::workspace`]). Most recently updated first.
pub fn list_workspace(cwd: &Path) -> Vec<SessionMeta> {
    #[derive(Deserialize)]
    struct Entry {
        #[serde(flatten)]
        meta: SessionMeta,
        #[serde(default)]
        workspace: Option<PathBuf>,
    }
    let mut out: Vec<SessionMeta> = read_all()
        .into_iter()
        .filter(|e: &Entry| e.meta.cwd == cwd || e.workspace.as_deref() == Some(cwd))
        .map(|e| e.meta)
        .collect();
    out.sort_by_key(|m| std::cmp::Reverse(m.updated_at));
    out
}

/// Every saved session as `T`; unreadable files are skipped.
fn read_all<T: serde::de::DeserializeOwned>() -> Vec<T> {
    let Ok(entries) = std::fs::read_dir(sessions_dir()) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
        .collect()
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

/// What the model is told in a session fork_session made at message `at`
/// (an id from read_session).
pub fn fork_notice_at(parent: &str, at: &str) -> String {
    [
        FORK_PREFIX,
        &format!("parentSessionId: {parent}"),
        &format!("The fork point is just after message {at} of that session."),
        "No workspace checkpoint was restored for this fork.",
        "Continue from this fork. Do not assume messages after the fork point happened in this session.",
    ]
    .join("\n")
}

/// Whether a user text block is for the model only: hook context, a rewind
/// or fork notice, what a /command or skill added to the prompt, or a
/// background agent's notification.
pub fn is_hidden(text: &str) -> bool {
    crate::subagents::is_notification(text)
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
            workspace: None,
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

        // A session created in a worktree of its own stays one of its
        // creator's workspace, and keeps that across a save.
        let mut t = s.clone();
        t.id = new_id();
        t.cwd = PathBuf::from("/tmp/proj-fix-it");
        t.workspace = Some(PathBuf::from("/tmp/proj"));
        t.save().unwrap();
        let back = Session::load(&t.id).unwrap();
        assert_eq!(back.workspace.as_deref(), Some(Path::new("/tmp/proj")));
        let ids: Vec<String> = list_workspace(Path::new("/tmp/proj"))
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert!(ids.contains(&s.id) && ids.contains(&t.id), "{ids:?}");
        assert_eq!(list(Some(Path::new("/tmp/proj"))).len(), 1);
        assert_eq!(list_workspace(Path::new("/tmp/proj-fix-it")).len(), 1);
        assert!(list_workspace(Path::new("/elsewhere")).is_empty());
        assert!(dir.join("sessions").is_dir());
    }

    /// Sessions saved while the coordination board existed (#228) carry a
    /// `coordinated` flag; they still load, and it is dropped on save.
    #[test]
    fn a_session_saved_with_the_old_coordinated_flag_loads() {
        let json = r#"{"id":"s1","cwd":"/tmp/proj","provider":"deepseek","model":"m",
            "mode":"default","created_at":1,"updated_at":2,"coordinated":true}"#;
        let s: Session = serde_json::from_str(json).unwrap();
        assert_eq!(s.id, "s1");
        assert!(!serde_json::to_string(&s).unwrap().contains("coordinated"));
        let meta: SessionMeta = serde_json::from_str(json).unwrap();
        assert_eq!(meta.id, "s1");
    }
}
