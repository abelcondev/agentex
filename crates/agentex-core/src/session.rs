//! Session persistence: one JSON file per conversation under
//! `~/.local/share/agentex/sessions/` (or `$AGENTEX_DATA_DIR/sessions/`).
//!
//! History is stored exactly as it was sent, including thinking blocks and
//! their signatures, so a resumed conversation replays byte-for-byte.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::checkpoint::Checkpoint;
use crate::message::{Block, Message, Role, Usage};
use crate::tools::Todo;

/// A restrictive permission mode from an older agentex release, kept only to
/// surface a visible migration notice when reopening an old session or loading
/// an old `default_mode` config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyMode {
    Ask,
    AcceptEdits,
    Plan,
}

impl LegacyMode {
    /// Parses a legacy mode name from either session JSON (`default`,
    /// `accept_edits`, `plan`) or config `default_mode` (`ask`, `edits`,
    /// `plan`, ZCode aliases). Returns `None` for `bypass`/`yolo` or unknown
    /// values (no access expansion).
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "ask" | "default" | "build" | "guarded" => Some(Self::Ask),
            "edits" | "edit" | "accept-edits" | "accept_edits" => Some(Self::AcceptEdits),
            "plan" => Some(Self::Plan),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ask => "Ask before changes",
            Self::AcceptEdits => "Accept edits",
            Self::Plan => "Plan mode",
        }
    }

    /// Notice shown when an old session migrates to Full access.
    pub fn session_notice(self) -> String {
        format!(
            "Session migrated from {} to Full access: agentex now automatically approves permitted tool calls. Project checkout protection and provider sandbox limits still apply.",
            self.label()
        )
    }

    /// Notice shown when an old config `default_mode` migrates to Full access.
    pub fn config_notice(self) -> String {
        format!(
            "Config default_mode ({}) migrated to Full access: agentex now automatically approves permitted tool calls. Project checkout protection and provider sandbox limits still apply.",
            self.label()
        )
    }
}

fn deserialize_legacy_mode<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<LegacyMode>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.as_deref().and_then(LegacyMode::parse))
}

fn serialize_full_access<S>(
    _: &Option<LegacyMode>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str("bypass")
}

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
    /// Legacy restrictive mode read from an older session file; always
    /// serialized back as `"bypass"` (Full access).
    #[serde(
        default,
        rename = "mode",
        deserialize_with = "deserialize_legacy_mode",
        serialize_with = "serialize_full_access"
    )]
    pub migrated_from: Option<LegacyMode>,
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

/// Borrowed view of a [`Session`] for zero-copy serialization during saves.
///
/// Field names, order, and `skip_serializing_if` attributes must match
/// [`Session`] so both serialize to identical JSON.
#[derive(Debug, Serialize)]
pub(crate) struct SessionRef<'a> {
    pub id: &'a str,
    pub cwd: &'a Path,
    pub title: Cow<'a, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_title: Option<&'a str>,
    pub provider: &'a str,
    pub model: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<&'a str>,
    pub mode: &'static str,
    pub created_at: u64,
    pub updated_at: u64,
    pub usage: Usage,
    pub history: &'a [Message],
    pub checkpoints: &'a [Checkpoint],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub rewind_notices: &'a [String],
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    pub todos: &'a [Todo],
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_session: Option<&'a str>,
}

/// A session without its history, for listings.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct SessionMeta {
    #[serde(default)]
    pub usage: Usage,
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
    derived_title_cow(history, before).into_owned()
}

pub(crate) fn derived_title_cow<'a>(history: &[Message], before: &'a str) -> Cow<'a, str> {
    if is_compacted(history) && !before.is_empty() {
        Cow::Borrowed(before)
    } else {
        Cow::Owned(title_from(history))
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
    let mut out = String::new();
    let mut chars = 0usize;
    for word in text.split_whitespace() {
        if chars > 0 {
            if chars == 80 {
                out.push('…');
                return out;
            }
            out.push(' ');
            chars += 1;
        }
        for ch in word.chars() {
            if chars == 80 {
                out.push('…');
                return out;
            }
            out.push(ch);
            chars += 1;
        }
    }
    out
}

const SAVE_BUFFER_BYTES: usize = 64 * 1024;

impl SessionRef<'_> {
    /// Writes the session atomically (temp file + rename) without cloning
    /// history/checkpoints or buffering the entire JSON in memory.
    pub(crate) fn save(&self) -> Result<()> {
        let path = path_for(self.id)?;
        self.save_to_path(&path)
    }

    fn save_to_path(&self, path: &Path) -> Result<()> {
        let dir = path.parent().expect("sessions dir");
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        // Unique per write, so two saves at once never share a temp file.
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = path.with_extension(format!("json.{}-{n}.tmp", std::process::id()));
        let write_result = (|| -> Result<()> {
            let file = std::fs::File::create(&tmp)
                .with_context(|| format!("creating {}", tmp.display()))?;
            let mut writer = std::io::BufWriter::with_capacity(SAVE_BUFFER_BYTES, file);
            serde_json::to_writer(&mut writer, self)
                .with_context(|| format!("serializing {}", path.display()))?;
            writer
                .flush()
                .with_context(|| format!("writing {}", tmp.display()))?;
            Ok(())
        })();
        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        if let Err(err) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err).with_context(|| format!("writing {}", path.display()));
        }
        Ok(())
    }
}

impl Session {
    /// Migration notice when this session was loaded from a more restrictive
    /// legacy permission mode.
    pub fn migration_notice(&self) -> Option<String> {
        self.migrated_from.map(LegacyMode::session_notice)
    }

    pub(crate) fn as_ref(&self) -> SessionRef<'_> {
        SessionRef {
            id: &self.id,
            cwd: &self.cwd,
            title: Cow::Borrowed(&self.title),
            custom_title: self.custom_title.as_deref(),
            provider: &self.provider,
            model: &self.model,
            effort: self.effort.as_deref(),
            mode: "bypass",
            created_at: self.created_at,
            updated_at: self.updated_at,
            usage: self.usage,
            history: &self.history,
            checkpoints: &self.checkpoints,
            rewind_notices: &self.rewind_notices,
            todos: &self.todos,
            engine_session: self.engine_session.as_deref(),
        }
    }

    /// Writes the session atomically (temp file + rename).
    pub fn save(&self) -> Result<()> {
        self.as_ref().save()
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
    newest_first(&mut out);
    out
}

/// Ties go by id, so a list from disk and one from memory agree.
fn newest_first(list: &mut [SessionMeta]) {
    list.sort_by(|a, b| (b.updated_at, &b.id).cmp(&(a.updated_at, &a.id)));
}

/// What one `stat` says of a file or folder: equal stamps mean it was not
/// written, replaced or (for a folder) given or relieved of an entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileStamp {
    len: u64,
    modified: SystemTime,
    // Rename can preserve size and mtime. ctime also catches in-place
    // edits by tools that restore the original mtime.
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
    #[cfg(not(unix))]
    created: SystemTime,
}

/// Two changes closer than this may share a timestamp.
const TIMESTAMP_GRAIN: Duration = Duration::from_millis(50);

impl FileStamp {
    /// None when `path` can't be read, or isn't there.
    pub fn for_path(path: &Path) -> Option<Self> {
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

    /// Whether both are the same file or folder, whatever was written in it.
    pub fn same_file(&self, other: &Self) -> bool {
        #[cfg(unix)]
        return (self.identity.0, self.identity.1) == (other.identity.0, other.identity.1);
        #[cfg(not(unix))]
        return self.created == other.created;
    }

    /// Whether a later change is sure to give another stamp, for one taken
    /// now.
    fn settled(&self) -> bool {
        self.modified
            .elapsed()
            .is_ok_and(|age| age > TIMESTAMP_GRAIN)
    }
}

/// Reusable metadata for all saved sessions. Keep one per listing worker.
#[derive(Default)]
pub struct SessionIndex {
    entries: HashMap<PathBuf, (FileStamp, SessionMeta)>,
    /// Files the last scan could not parse, maybe half written.
    unreadable: Vec<(PathBuf, Option<FileStamp>)>,
    /// The folder as the last scan found it; None when that scan can't be
    /// told from a later change.
    scanned: Option<(PathBuf, Option<FileStamp>)>,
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

    /// The sessions of the last [`Self::refresh`], from memory.
    pub fn sessions(&self) -> Vec<SessionMeta> {
        let mut out: Vec<_> = self.entries.values().map(|(_, m)| m.clone()).collect();
        newest_first(&mut out);
        out
    }

    /// Whether [`Self::sessions`] is still what is on disk, without listing
    /// the folder. Sessions are saved by renaming a temporary file (see
    /// [`Session::save`]), so any process adding, saving or deleting one
    /// changes the folder's own stamp. The exception is a file that something
    /// else overwrites in place, which only a refresh finds.
    pub fn is_current(&self) -> bool {
        self.is_current_in(&sessions_dir())
    }

    fn is_current_in(&self, dir: &Path) -> bool {
        self.scanned
            .as_ref()
            .is_some_and(|(path, stamp)| path == dir && *stamp == FileStamp::for_path(dir))
            && self
                .unreadable
                .iter()
                .all(|(path, stamp)| *stamp == FileStamp::for_path(path))
    }

    fn refresh_in(&mut self, dir: &Path) -> Vec<SessionMeta> {
        // Taken before listing: what changes meanwhile shows as a change.
        let stamp = FileStamp::for_path(dir);
        self.scanned = stamp
            .as_ref()
            .is_none_or(FileStamp::settled)
            .then(|| (dir.to_path_buf(), stamp));
        self.unreadable.clear();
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
                    let Some(meta) = read_meta(&path) else {
                        self.unreadable.push((path, stamp));
                        return None;
                    };
                    meta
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
        let rows = check_scan_rows(index, dir);
        assert_eq!(index.reads, reads);
        rows
    }

    fn check_scan_rows(index: &mut SessionIndex, dir: &Path) -> Vec<SessionMeta> {
        let rows = index.refresh_in(dir);
        assert_eq!(rows, scan(dir, None, |path| read_meta(&path)));
        assert_eq!(rows, index.sessions());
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
    fn is_current_until_a_session_is_added_saved_or_deleted() {
        use std::fs;

        let dir = test_data_dir().join(new_id());
        let mut index = SessionIndex::new();
        assert!(!index.is_current_in(&dir), "never scanned");
        // As if the last change were old: stamps settle with time.
        let refresh = |index: &mut SessionIndex| {
            fs::File::open(&dir)
                .unwrap()
                .set_modified(UNIX_EPOCH)
                .unwrap();
            let rows = check_scan_rows(index, &dir);
            assert!(index.is_current_in(&dir));
            rows
        };
        let save = |id: &str, updated: u64| {
            let tmp = dir.join(format!("{id}.json.tmp"));
            fs::write(&tmp, fixture(id, updated)).unwrap();
            fs::rename(&tmp, dir.join(format!("{id}.json"))).unwrap();
        };

        // The folder itself: missing, then made.
        index.refresh_in(&dir);
        assert!(index.is_current_in(&dir));
        fs::create_dir_all(&dir).unwrap();
        assert!(!index.is_current_in(&dir));

        // Added, saved again, renamed, deleted; also by another process.
        for change in [
            &(|| save("a", 1)) as &dyn Fn(),
            &|| save("b", 1),
            &|| save("a", 2),
            &|| fs::rename(dir.join("b.json"), dir.join("c.json")).unwrap(),
            &|| fs::remove_file(dir.join("c.json")).unwrap(),
        ] {
            change();
            assert!(!index.is_current_in(&dir));
            refresh(&mut index);
        }
        assert!(!index.is_current_in(&dir.join("elsewhere")));

        // A file still being copied in is looked at until it can be read.
        fs::write(dir.join("d.json"), "{").unwrap();
        assert_eq!(refresh(&mut index).len(), 1);
        fs::write(dir.join("d.json"), fixture("d", 3)).unwrap();
        assert!(!index.is_current_in(&dir));
        assert_eq!(refresh(&mut index).len(), 2);

        // Overwritten in place by something else: the refresh finds it.
        fs::write(dir.join("d.json"), fixture("d", 40)).unwrap();
        assert!(index.is_current_in(&dir));
        assert_eq!(refresh(&mut index)[0].updated_at, 40);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A session saved in the same tick as the scan could leave the folder
    /// with the stamp the scan saw.
    #[test]
    fn a_folder_changed_just_now_is_scanned_again() {
        let dir = test_data_dir().join(new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let mut index = SessionIndex::new();
        let future = SystemTime::now() + Duration::from_secs(60);
        let set = |time| {
            let folder = std::fs::File::open(&dir).unwrap();
            folder.set_modified(time).unwrap();
        };
        set(future);
        index.refresh_in(&dir);
        assert!(!index.is_current_in(&dir));
        set(UNIX_EPOCH);
        index.refresh_in(&dir);
        assert!(index.is_current_in(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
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
            migrated_from: None,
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
        assert_eq!(back.migrated_from, None);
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

    #[test]
    fn old_minimal_session_loads_and_round_trips() {
        test_data_dir();
        let id = new_id();
        let path = path_for(&id).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // Minimal legacy payload: omits title, custom_title, effort,
        // pre_plan_mode, usage, rewind_notices, todos, engine_session, and
        // optional checkpoint arrays.
        let legacy = serde_json::json!({
            "id": id,
            "cwd": "/tmp/legacy",
            "provider": "anthropic",
            "model": "claude-3",
            "mode": "default",
            "created_at": 100,
            "updated_at": 200,
            "history": [{"role": "user", "content": [{"type": "text", "text": "hello"}]}],
            "checkpoints": [{"id": 1, "prompt": "hello", "created_at": 100, "message_index": 0}]
        });
        std::fs::write(&path, legacy.to_string()).unwrap();

        let loaded = Session::load(&id).unwrap();
        assert_eq!(loaded.id, id);
        assert_eq!(loaded.title, "");
        assert_eq!(loaded.custom_title, None);
        assert_eq!(loaded.effort, None);
        assert_eq!(loaded.migrated_from, Some(LegacyMode::Ask));
        assert!(
            loaded
                .migration_notice()
                .unwrap()
                .contains("Ask before changes")
        );
        assert_eq!(loaded.history.len(), 1);
        assert_eq!(loaded.checkpoints.len(), 1);
        assert!(loaded.checkpoints[0].files.is_empty());
        assert!(loaded.checkpoints[0].untracked.is_empty());

        loaded.save().unwrap();
        let reloaded = Session::load(&id).unwrap();
        assert_eq!(reloaded.migrated_from, None);
        assert_eq!(
            serde_json::to_value(&reloaded).unwrap(),
            serde_json::to_value(&loaded).unwrap()
        );
    }

    #[test]
    fn legacy_modes_migrate_to_full_access_and_preserve_history() {
        test_data_dir();
        for (raw, expected) in [
            ("default", Some(LegacyMode::Ask)),
            ("accept_edits", Some(LegacyMode::AcceptEdits)),
            ("plan", Some(LegacyMode::Plan)),
            ("bypass", None),
        ] {
            let id = new_id();
            let path = path_for(&id).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            let payload = serde_json::json!({
                "id": id,
                "cwd": "/tmp/legacy-mode",
                "provider": "anthropic",
                "model": "claude",
                "mode": raw,
                "pre_plan_mode": "accept_edits",
                "created_at": 1,
                "updated_at": 2,
                "history": [
                    {"role": "user", "content": [{"type": "text", "text": "plan it"}]},
                    {"role": "assistant", "content": [
                        {"type": "tool_use", "id": "t1", "name": "enter_plan_mode", "input": {}},
                        {"type": "tool_use", "id": "t2", "name": "exit_plan_mode", "input": {"plan": "1. step"}}
                    ]}
                ]
            });
            std::fs::write(&path, payload.to_string()).unwrap();

            let loaded = Session::load(&id).unwrap();
            assert_eq!(loaded.migrated_from, expected, "mode {raw}");
            assert_eq!(loaded.history.len(), 2);
            if let Some(old) = expected {
                let notice = loaded.migration_notice().unwrap();
                assert!(
                    notice.contains(old.label()) && notice.contains("Full access"),
                    "{notice}"
                );
            } else {
                assert!(loaded.migration_notice().is_none());
            }

            loaded.save().unwrap();
            let saved_text = std::fs::read_to_string(&path).unwrap();
            assert!(!saved_text.contains("pre_plan_mode"), "{saved_text}");
            assert!(saved_text.contains("\"mode\":\"bypass\""), "{saved_text}");
            let reloaded = Session::load(&id).unwrap();
            assert_eq!(reloaded.migrated_from, None);
            assert_eq!(reloaded.history.len(), 2);
        }
    }

    #[test]
    fn session_ref_serializes_identically_to_session() {
        use crate::checkpoint::{Before, FileSnapshot};
        use crate::tools::Todo;

        let mut cp = Checkpoint::new(1, "fix bug", 0);
        cp.files.push(FileSnapshot {
            path: PathBuf::from("/tmp/proj/a.rs"),
            before: Before::Missing,
        });
        cp.files.push(FileSnapshot {
            path: PathBuf::from("/tmp/proj/b.rs"),
            before: Before::Content("old".into()),
        });
        cp.files.push(FileSnapshot {
            path: PathBuf::from("/tmp/proj/c.bin"),
            before: Before::Unavailable("binary".into()),
        });
        cp.untracked.push("bash: cargo test".into());

        let full = Session {
            id: "s-full".into(),
            cwd: PathBuf::from("/tmp/proj"),
            title: "Custom".into(),
            custom_title: Some("Custom".into()),
            provider: "anthropic".into(),
            model: "claude".into(),
            effort: Some("high".into()),
            migrated_from: Some(LegacyMode::Plan),
            created_at: 10,
            updated_at: 20,
            usage: Usage {
                input_tokens: 100,
                output_tokens: 50,
                cache_read_tokens: 25,
            },
            history: vec![
                Message::user_text("fix bug"),
                Message {
                    role: Role::Assistant,
                    content: vec![
                        Block::Thinking {
                            thinking: "plan".into(),
                            signature: Some("sig".into()),
                        },
                        Block::Text {
                            text: "done".into(),
                        },
                    ],
                },
            ],
            checkpoints: vec![cp],
            rewind_notices: vec!["rewound".into()],
            todos: vec![Todo {
                content: "ship it".into(),
                status: "in_progress".into(),
            }],
            engine_session: Some("eng-1".into()),
        };
        assert_eq!(
            serde_json::to_vec(&full.as_ref()).unwrap(),
            serde_json::to_vec(&full).unwrap()
        );

        let minimal = Session {
            id: "s-min".into(),
            cwd: PathBuf::from("/tmp/proj"),
            title: String::new(),
            custom_title: None,
            provider: "openai".into(),
            model: "gpt".into(),
            effort: None,
            migrated_from: None,
            created_at: 1,
            updated_at: 2,
            usage: Usage::default(),
            history: Vec::new(),
            checkpoints: Vec::new(),
            rewind_notices: Vec::new(),
            todos: Vec::new(),
            engine_session: None,
        };
        let min_bytes = serde_json::to_vec(&minimal.as_ref()).unwrap();
        assert_eq!(min_bytes, serde_json::to_vec(&minimal).unwrap());
        let min_str = String::from_utf8(min_bytes).unwrap();
        for omitted in [
            "custom_title",
            "effort",
            "pre_plan_mode",
            "rewind_notices",
            "todos",
            "engine_session",
        ] {
            assert!(!min_str.contains(omitted), "unexpected key {omitted}");
        }
    }

    #[test]
    fn title_from_truncates_at_80_chars_and_collapses_whitespace() {
        let exact_80 = "a".repeat(80);
        assert_eq!(title_from(&[Message::user_text(&exact_80)]), exact_80);

        let over_80 = format!("{}b", "a".repeat(80));
        assert_eq!(
            title_from(&[Message::user_text(&over_80)]),
            format!("{}…", "a".repeat(80))
        );

        // 80 chars followed by whitespace and another word must truncate with ellipsis.
        let space_at_80 = format!("{} next", "a".repeat(80));
        assert_eq!(
            title_from(&[Message::user_text(&space_at_80)]),
            format!("{}…", "a".repeat(80))
        );

        // Multi-byte UTF-8 characters are counted by char, not byte.
        let multibyte = "é".repeat(81);
        assert_eq!(
            title_from(&[Message::user_text(&multibyte)]),
            format!("{}…", "é".repeat(80))
        );

        // Large prompt with excess whitespace.
        let huge = format!("  hello\n\tworld  {}", "x ".repeat(10_000));
        let title = title_from(&[Message::user_text(&huge)]);
        assert_eq!(title.chars().count(), 81);
        assert!(title.starts_with("hello world x "));
        assert!(title.ends_with('…'));
    }

    #[test]
    fn interrupted_write_preserves_previous_session_and_cleans_up_temp_file() {
        let dir = test_data_dir().join(format!("interrupted-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s1.json");

        let mut s = Session {
            id: "s1".into(),
            cwd: PathBuf::from("/tmp/proj"),
            title: "v1".into(),
            custom_title: None,
            provider: "mock".into(),
            model: "m".into(),
            effort: None,
            migrated_from: None,
            created_at: 1,
            updated_at: 10,
            usage: Usage::default(),
            history: vec![Message::user_text("v1")],
            checkpoints: Vec::new(),
            rewind_notices: Vec::new(),
            todos: Vec::new(),
            engine_session: None,
        };
        s.as_ref().save_to_path(&path).unwrap();

        // Simulate a crashed writer that left a half-written temp file next to s1.json.
        let partial_tmp = dir.join("s1.json.9999-0.tmp");
        std::fs::write(&partial_tmp, r#"{"id":"s1","history":[{"role":"us"#).unwrap();

        let mut index = SessionIndex::new();
        let metas = index.refresh_in(&dir);
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].title, "v1");
        let loaded: Session =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(loaded.title, "v1");

        // A subsequent atomic save replaces s1.json cleanly.
        s.title = "v2".into();
        s.updated_at = 20;
        s.as_ref().save_to_path(&path).unwrap();
        let metas = index.refresh_in(&dir);
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].title, "v2");

        // A failed rename (destination is a directory) removes its temp file.
        let blocked = dir.join("blocked.json");
        std::fs::create_dir_all(&blocked).unwrap();
        s.id = "blocked".into();
        assert!(s.as_ref().save_to_path(&blocked).is_err());
        let leftover_blocked_tmps: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("blocked.json."))
            .collect();
        assert!(
            leftover_blocked_tmps.is_empty(),
            "failed save left temp files behind: {leftover_blocked_tmps:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
