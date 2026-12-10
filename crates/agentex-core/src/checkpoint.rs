//! Checkpoints for rewind, like ZCode's: every prompt starts one, and the
//! first time write or edit changes a file during that turn, the file's
//! previous content is kept in it. Rewinding to a checkpoint can truncate the
//! conversation there, put those files back, or both. Shell commands and MCP
//! tools are not tracked: their effects stay, and the rewind says so.
//!
//! Checkpoints are saved with the session.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::message::{Block, Message};

/// Files larger than this are not kept; rewind reports them as not restored.
const MAX_SNAPSHOT_BYTES: u64 = 2 * 1024 * 1024;
/// Leading line of the notice the model gets after a code-only rewind,
/// worded as ZCode's.
pub const NOTICE_PREFIX: &str = "Workspace rewind applied.";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Checkpoint {
    /// Counts up from 1 within a session.
    pub id: u32,
    /// The prompt that started the turn.
    pub prompt: String,
    /// Unix milliseconds.
    pub created_at: u64,
    /// Index of the prompt's message in the history; `None` once compaction
    /// summarized it, which leaves only its code to restore.
    pub message_index: Option<usize>,
    /// Files write/edit changed in this turn, as they were before the first
    /// change.
    #[serde(default)]
    pub files: Vec<FileSnapshot>,
    /// Calls in this turn whose effects rewind cannot undo, like
    /// `bash: npm install`.
    #[serde(default)]
    pub untracked: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileSnapshot {
    pub path: PathBuf,
    pub before: Before,
    /// When it was taken, in unix microseconds, strictly increasing within
    /// the process ([`stamp`]); 0 in sessions saved before it existed. Orders
    /// the snapshots subagents hand back, which can arrive out of order.
    #[serde(default)]
    pub taken_at: u64,
}

/// A strictly increasing unix-microseconds timestamp.
fn stamp() -> u64 {
    static LAST: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    *last = now.max(*last + 1);
    *last
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum Before {
    /// The file did not exist: restoring deletes it.
    Missing,
    Content(String),
    /// Not kept (too large, not UTF-8, unreadable); cannot be restored.
    Unavailable(String),
}

/// What a rewind goes back to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// The conversation and the files.
    Both,
    /// Only the conversation; files stay as they are.
    Conversation,
    /// Only the files; the conversation goes on.
    Code,
}

impl Scope {
    /// Parses ZCode's words for it: `both`, `conversation` (or `message`),
    /// `code` (or `workspace`).
    pub fn parse(s: &str) -> Option<Scope> {
        match s {
            "both" => Some(Scope::Both),
            "conversation" | "message" => Some(Scope::Conversation),
            "code" | "workspace" => Some(Scope::Code),
            _ => None,
        }
    }

    pub fn conversation(self) -> bool {
        self != Scope::Code
    }

    pub fn code(self) -> bool {
        self != Scope::Conversation
    }
}

/// A checkpoint without its file contents, for pickers.
#[derive(Clone, Debug)]
pub struct Summary {
    pub id: u32,
    pub prompt: String,
    pub created_at: u64,
    /// Whether the conversation can still be rewound to it.
    pub conversation: bool,
    /// Files restoring the code to it would put back (changed in this turn or
    /// later).
    pub files: usize,
    /// Untracked calls in this turn or later.
    pub untracked: usize,
}

/// What happened to one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Restored {
    pub path: PathBuf,
    pub action: Action,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Restored,
    Deleted,
    /// Already as it was.
    Unchanged,
    Failed(String),
}

impl Checkpoint {
    pub fn new(id: u32, prompt: &str, message_index: usize) -> Self {
        Self {
            id,
            prompt: prompt.to_string(),
            created_at: crate::session::now_ms(),
            message_index: Some(message_index),
            files: Vec::new(),
            untracked: Vec::new(),
        }
    }

    /// Keeps `path`'s current content unless this turn already did. Returns
    /// whether it was added, so a call that changed nothing can
    /// [`forget`](Self::forget) it.
    pub fn snapshot(&mut self, path: &Path) -> bool {
        if self.files.iter().any(|f| f.path == path) {
            return false;
        }
        self.files.push(FileSnapshot {
            path: path.to_path_buf(),
            before: read_before(path),
            taken_at: stamp(),
        });
        true
    }

    /// Adds `file` unless an older snapshot of its path is already here; a
    /// newer one is replaced, since the older content is what came first.
    fn keep(&mut self, file: FileSnapshot) {
        keep_oldest(&mut self.files, file);
    }

    pub fn forget(&mut self, path: &Path) {
        self.files.retain(|f| f.path != path);
    }
}

fn read_before(path: &Path) -> Before {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Before::Missing,
        Err(e) => return Before::Unavailable(e.to_string()),
    };
    if meta.len() > MAX_SNAPSHOT_BYTES {
        return Before::Unavailable(format!(
            "larger than {} MiB",
            MAX_SNAPSHOT_BYTES / 1024 / 1024
        ));
    }
    match std::fs::read(path) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => Before::Content(text),
            Err(_) => Before::Unavailable("not UTF-8 text".into()),
        },
        Err(e) => Before::Unavailable(e.to_string()),
    }
}

/// Adds `file` to `files` unless an older snapshot of its path is there;
/// replaces a newer one.
pub fn keep_oldest(files: &mut Vec<FileSnapshot>, file: FileSnapshot) {
    match files.iter_mut().find(|f| f.path == file.path) {
        Some(f) if file.taken_at < f.taken_at => *f = file,
        Some(_) => {}
        None => files.push(file),
    }
}

/// Takes in the file changes and untracked calls a subagent, workflow or
/// background agent made. Each snapshot joins the checkpoint of the turn it
/// was taken in (a background agent can finish turns later), keeping the
/// oldest per file, so rewinding restores what was there first whatever
/// order the changes come back in. Untracked calls join the last checkpoint.
pub fn adopt(checkpoints: &mut [Checkpoint], files: Vec<FileSnapshot>, untracked: Vec<String>) {
    let Some(last) = checkpoints.len().checked_sub(1) else {
        return;
    };
    for f in files {
        let at = if f.taken_at == 0 {
            last
        } else {
            checkpoints
                .iter()
                .rposition(|c| c.created_at.saturating_mul(1000) <= f.taken_at)
                .unwrap_or(0)
        };
        checkpoints[at].keep(f);
    }
    checkpoints[last].untracked.extend(untracked);
}

/// Every file write/edit changed in the session, as it was before its
/// first change, in the order they were first changed.
pub fn session_files(checkpoints: &[Checkpoint]) -> Vec<FileSnapshot> {
    let mut files: Vec<FileSnapshot> = Vec::new();
    for f in checkpoints.iter().flat_map(|c| &c.files) {
        if !files.iter().any(|x| x.path == f.path) {
            files.push(f.clone());
        }
    }
    files
}

/// Summaries of `checkpoints`, oldest first.
pub fn summaries(checkpoints: &[Checkpoint]) -> Vec<Summary> {
    (0..checkpoints.len())
        .map(|i| {
            let c = &checkpoints[i];
            let later = &checkpoints[i..];
            Summary {
                id: c.id,
                prompt: c.prompt.clone(),
                created_at: c.created_at,
                conversation: c.message_index.is_some(),
                files: earliest_snapshots(later).len(),
                untracked: later.iter().map(|c| c.untracked.len()).sum(),
            }
        })
        .collect()
}

/// For every file changed in `checkpoints`, its oldest snapshot: the content
/// before the first of them. In first-change order.
fn earliest_snapshots(checkpoints: &[Checkpoint]) -> Vec<&FileSnapshot> {
    let mut seen = HashSet::new();
    checkpoints
        .iter()
        .flat_map(|c| &c.files)
        .filter(|f| seen.insert(&f.path))
        .collect()
}

/// Puts the files changed in `checkpoints` back as they were before the
/// first of them.
pub fn restore(checkpoints: &[Checkpoint]) -> Vec<Restored> {
    earliest_snapshots(checkpoints)
        .into_iter()
        .map(|f| Restored {
            path: f.path.clone(),
            action: restore_file(&f.path, &f.before),
        })
        .collect()
}

fn restore_file(path: &Path, before: &Before) -> Action {
    match before {
        Before::Unavailable(why) => {
            Action::Failed(format!("its earlier content was not kept ({why})"))
        }
        Before::Missing => match std::fs::remove_file(path) {
            Ok(()) => Action::Deleted,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Action::Unchanged,
            Err(e) => Action::Failed(e.to_string()),
        },
        Before::Content(text) => {
            if std::fs::read(path).is_ok_and(|b| b == text.as_bytes()) {
                return Action::Unchanged;
            }
            let write = || -> std::io::Result<()> {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(path, text)
            };
            match write() {
                Ok(()) => Action::Restored,
                Err(e) => Action::Failed(e.to_string()),
            }
        }
    }
}

/// Position of checkpoint `id` in `checkpoints`, checking it can be rewound
/// with `scope`.
pub fn find(checkpoints: &[Checkpoint], id: u32, scope: Scope) -> Result<usize> {
    let Some(pos) = checkpoints.iter().position(|c| c.id == id) else {
        bail!("no checkpoint {id}");
    };
    if scope.conversation() && checkpoints[pos].message_index.is_none() {
        bail!(
            "checkpoint {id} is covered by a compaction summary: its conversation cannot be \
             rewound, only its code"
        );
    }
    Ok(pos)
}

/// Updates message indexes after compaction rewrote the history: `new_index`
/// maps each old index to its new one, `None` if it was summarized.
pub fn remap(checkpoints: &mut [Checkpoint], new_index: &[Option<usize>]) {
    for c in checkpoints {
        c.message_index = c
            .message_index
            .and_then(|i| new_index.get(i).copied().flatten());
    }
}

/// Paths read, written or edited by successful calls in `history`: what the
/// model has seen, so write/edit may change it.
pub fn files_seen(history: &[Message], cwd: &Path) -> HashSet<PathBuf> {
    let mut calls: HashMap<&str, PathBuf> = HashMap::new();
    let mut seen = HashSet::new();
    for b in history.iter().flat_map(|m| &m.content) {
        match b {
            Block::ToolUse { id, name, input }
                if matches!(name.as_str(), "read" | "write" | "edit") =>
            {
                if let Some(p) = input["path"].as_str() {
                    calls.insert(id, crate::tools::resolve(cwd, p));
                }
            }
            Block::ToolResult {
                tool_use_id,
                is_error: false,
                ..
            } => {
                if let Some(p) = calls.remove(tool_use_id.as_str()) {
                    seen.insert(p);
                }
            }
            _ => {}
        }
    }
    seen
}

fn shown(path: &Path, cwd: &Path) -> String {
    path.strip_prefix(cwd).unwrap_or(path).display().to_string()
}

/// One line for the prompt in reports, at most 60 chars.
pub fn short_prompt(prompt: &str) -> String {
    let line = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(60) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line,
    }
}

/// The report for the user.
pub fn report(
    prompt: &str,
    scope: Scope,
    restored: &[Restored],
    untracked: &[String],
    cwd: &Path,
) -> String {
    let what = match scope {
        Scope::Both => "conversation and code",
        Scope::Conversation => "conversation",
        Scope::Code => "code",
    };
    let mut out = format!(
        "Rewound the {what} to before \u{201c}{}\u{201d}.",
        short_prompt(prompt)
    );
    if scope.code() {
        let changed: Vec<String> = restored
            .iter()
            .filter_map(|r| match &r.action {
                Action::Restored => Some(format!("restored {}", shown(&r.path, cwd))),
                Action::Deleted => Some(format!("deleted {}", shown(&r.path, cwd))),
                Action::Unchanged => None,
                Action::Failed(e) => {
                    Some(format!("could not restore {}: {e}", shown(&r.path, cwd)))
                }
            })
            .collect();
        if changed.is_empty() {
            out.push_str(" No files needed restoring.");
        } else {
            out.push_str(&format!("\n{}", changed.join("\n")));
        }
        if !untracked.is_empty() {
            out.push_str(&format!(
                "\nNot undone: {} shell command or MCP call{} ({}).",
                untracked.len(),
                if untracked.len() == 1 { "" } else { "s" },
                list_some(untracked)
            ));
        }
    } else {
        out.push_str(" Files were left as they are.");
    }
    out
}

fn list_some(items: &[String]) -> String {
    let mut shown: Vec<String> = items.iter().take(3).map(|s| short_prompt(s)).collect();
    if items.len() > 3 {
        shown.push(format!("{} more", items.len() - 3));
    }
    shown.join("; ")
}

/// What the model is told after a code-only rewind, as ZCode words it.
pub fn notice(prompt: &str, restored: &[Restored], untracked: &[String], cwd: &Path) -> String {
    let mut lines = vec![
        NOTICE_PREFIX.to_string(),
        format!(
            "The user restored the workspace files to their state before the prompt \u{201c}{}\u{201d}.",
            short_prompt(prompt)
        ),
    ];
    for r in restored {
        let p = shown(&r.path, cwd);
        lines.push(match &r.action {
            Action::Restored => format!("restored {p}"),
            Action::Deleted => format!("deleted {p}"),
            Action::Unchanged => continue,
            Action::Failed(e) => format!("not restored {p}: {e}"),
        });
    }
    if !untracked.is_empty() {
        lines.push(format!(
            "Effects of {} shell command(s) and MCP call(s) were not undone.",
            untracked.len()
        ));
    }
    lines.push(
        "Conversation history was not rewritten by this file restore; read files again before editing them."
            .into(),
    );
    lines.join("\n")
}

/// Whether a user text block is a rewind notice (hidden in transcripts).
pub fn is_notice(text: &str) -> bool {
    text.starts_with(NOTICE_PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmp() -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("agentex-cp-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn session_files_keep_each_file_as_it_first_was() {
        let dir = tmp();
        let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
        std::fs::write(&a, "a0").unwrap();
        let mut cps = vec![Checkpoint::new(1, "one", 0), Checkpoint::new(2, "two", 2)];
        cps[0].snapshot(&a);
        std::fs::write(&a, "a1").unwrap();
        cps[1].snapshot(&a);
        cps[1].snapshot(&b);
        let files = session_files(&cps);
        let got: Vec<_> = files
            .iter()
            .map(|f| (f.path.clone(), f.before.clone()))
            .collect();
        assert_eq!(
            got,
            [(a, Before::Content("a0".into())), (b, Before::Missing)]
        );
    }

    #[test]
    fn adopted_snapshots_join_their_turn_and_keep_the_oldest() {
        let dir = tmp();
        let f = dir.join("f.txt");
        std::fs::write(&f, "O").unwrap();
        let mut cps = vec![Checkpoint::new(1, "first", 0)];
        // A background agent started in turn 1 edits F.
        let mut bg = Checkpoint::new(0, "", 0);
        bg.snapshot(&f);
        std::fs::write(&f, "B").unwrap();
        // Turn 2 starts later; the parent edits F (snapshot B) before the
        // background agent's changes come back.
        std::thread::sleep(std::time::Duration::from_millis(3));
        cps.push(Checkpoint::new(2, "second", 2));
        cps[1].snapshot(&f);
        std::fs::write(&f, "P").unwrap();
        adopt(
            &mut cps,
            std::mem::take(&mut bg.files),
            vec!["bash: x".into()],
        );
        assert!(
            cps[0]
                .files
                .iter()
                .any(|s| s.before == Before::Content("O".into()))
        );
        assert_eq!(cps[1].files[0].before, Before::Content("B".into()));
        assert_eq!(cps[1].untracked, vec!["bash: x".to_string()]);
        // Rewinding turn 2 goes back to B; turn 1, to O.
        restore(&cps[1..]);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "B");
        restore(&cps);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "O");

        // Parallel subagents handing back snapshots out of order: the
        // older one wins.
        let mut first = Checkpoint::new(0, "", 0);
        first.snapshot(&f);
        std::fs::write(&f, "X").unwrap();
        let mut second = Checkpoint::new(0, "", 0);
        second.snapshot(&f);
        let mut cps = vec![Checkpoint::new(1, "p", 0)];
        adopt(&mut cps, second.files, Vec::new());
        adopt(&mut cps, first.files, Vec::new());
        assert_eq!(cps[0].files.len(), 1);
        assert_eq!(cps[0].files[0].before, Before::Content("O".into()));
    }

    #[test]
    fn restores_the_oldest_snapshot_and_deletes_new_files() {
        let dir = tmp();
        let a = dir.join("a.txt");
        let b = dir.join("sub/b.txt");
        std::fs::write(&a, "one").unwrap();

        let mut c1 = Checkpoint::new(1, "first", 0);
        assert!(c1.snapshot(&a));
        assert!(!c1.snapshot(&a), "kept once per turn");
        std::fs::write(&a, "two").unwrap();
        let mut c2 = Checkpoint::new(2, "second", 2);
        c2.snapshot(&a);
        c2.snapshot(&b);
        c2.untracked.push("bash: make".into());
        std::fs::write(&a, "three").unwrap();
        std::fs::create_dir_all(b.parent().unwrap()).unwrap();
        std::fs::write(&b, "new").unwrap();
        let cps = vec![c1, c2];

        let s = summaries(&cps);
        assert_eq!((s[0].files, s[0].untracked), (2, 1));
        assert_eq!((s[1].files, s[1].untracked), (2, 1));

        // To before the second prompt: a as after the first, b gone.
        let r = restore(&cps[1..]);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "two");
        assert!(!b.exists());
        assert_eq!(r[1].action, Action::Deleted);

        // To before the first: a's original content.
        let r = restore(&cps);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "one");
        assert_eq!(r[1].action, Action::Unchanged);

        let text = report("second", Scope::Both, &r, &cps[1].untracked, &dir);
        assert!(text.contains("restored a.txt"), "{text}");
        assert!(text.contains("Not undone: 1 shell command"), "{text}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn find_refuses_conversation_rewind_of_summarized_prompts() {
        let mut cps = vec![Checkpoint::new(1, "a", 0), Checkpoint::new(2, "b", 4)];
        // Compaction summarized messages 0..3 into one and kept 3.. after it.
        remap(&mut cps, &[None, None, None, Some(1), Some(2)]);
        assert_eq!(cps[0].message_index, None);
        assert_eq!(cps[1].message_index, Some(2));
        assert!(find(&cps, 1, Scope::Both).is_err());
        assert_eq!(find(&cps, 1, Scope::Code).unwrap(), 0);
        assert_eq!(find(&cps, 2, Scope::Conversation).unwrap(), 1);
        assert!(find(&cps, 9, Scope::Code).is_err());
    }

    #[test]
    fn files_seen_counts_only_successful_calls() {
        let cwd = Path::new("/p");
        let history = vec![
            Message {
                role: crate::message::Role::Assistant,
                content: vec![
                    Block::ToolUse {
                        id: "1".into(),
                        name: "read".into(),
                        input: json!({"path": "a.rs"}),
                    },
                    Block::ToolUse {
                        id: "2".into(),
                        name: "edit".into(),
                        input: json!({"path": "/q/b.rs"}),
                    },
                ],
            },
            Message {
                role: crate::message::Role::User,
                content: vec![
                    Block::ToolResult {
                        tool_use_id: "1".into(),
                        content: "x".into(),
                        is_error: false,
                        images: Vec::new(),
                        output: None,
                    },
                    Block::ToolResult {
                        tool_use_id: "2".into(),
                        content: "Error".into(),
                        is_error: true,
                        images: Vec::new(),
                        output: None,
                    },
                ],
            },
        ];
        let seen = files_seen(&history, cwd);
        assert_eq!(seen, HashSet::from([PathBuf::from("/p/a.rs")]));
    }

    #[test]
    fn unavailable_snapshots_are_reported_not_restored() {
        let dir = tmp();
        let f = dir.join("bin");
        std::fs::write(&f, [0xff, 0xfe]).unwrap();
        let mut c = Checkpoint::new(1, "p", 0);
        c.snapshot(&f);
        assert!(matches!(c.files[0].before, Before::Unavailable(_)));
        let r = restore(&[c]);
        assert!(matches!(r[0].action, Action::Failed(_)));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
