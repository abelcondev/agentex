//! What the app tells the user about tasks they aren't looking at: the
//! notification inbox behind the bell, the unread mark in the sidebar, and
//! the sounds.
//!
//! Like ZCode, a task notifies when it finishes, fails, or waits on a
//! permission, question or plan, and only when the user isn't looking at it:
//! another task is open, or the window isn't active. Unlike ZCode, the
//! notices stay in the app (the bell), not in macOS's Notification Center.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agentex_core::config::Sounds;

/// Notices kept in the inbox; older ones drop off.
const MAX_NOTICES: usize = 50;
/// Sounds closer than this play once.
const SOUND_GAP: Duration = Duration::from_secs(1);
const SYSTEM_SOUNDS: &str = "/System/Library/Sounds";

/// How a turn the user didn't see ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Done,
    Failed,
}

/// A finished turn, in the inbox.
#[derive(Clone, Debug)]
pub(crate) struct Notice {
    pub(crate) session_id: String,
    pub(crate) outcome: Outcome,
    /// Milliseconds since the epoch, like `SessionMeta::updated_at`.
    pub(crate) at: u64,
    pub(crate) read: bool,
}

/// The finished turns, newest first: one per session, the latest.
#[derive(Default)]
pub(crate) struct Inbox {
    notices: Vec<Notice>,
}

impl Inbox {
    pub(crate) fn notices(&self) -> &[Notice] {
        &self.notices
    }

    /// Adds an unread notice for `session_id`, replacing its older one.
    pub(crate) fn push(&mut self, session_id: &str, outcome: Outcome, at: u64) {
        self.notices.retain(|n| n.session_id != session_id);
        self.notices.insert(
            0,
            Notice {
                session_id: session_id.to_string(),
                outcome,
                at,
                read: false,
            },
        );
        self.notices.truncate(MAX_NOTICES);
    }

    /// The outcome the user hasn't seen yet for `session_id`.
    pub(crate) fn unread(&self, session_id: &str) -> Option<Outcome> {
        self.notices
            .iter()
            .find(|n| n.session_id == session_id && !n.read)
            .map(|n| n.outcome)
    }

    pub(crate) fn unread_count(&self) -> usize {
        self.notices.iter().filter(|n| !n.read).count()
    }

    /// Returns whether anything changed.
    pub(crate) fn mark_read(&mut self, session_id: &str) -> bool {
        let mut changed = false;
        for n in &mut self.notices {
            if n.session_id == session_id && !n.read {
                n.read = true;
                changed = true;
            }
        }
        changed
    }

    pub(crate) fn mark_all_read(&mut self) {
        for n in &mut self.notices {
            n.read = true;
        }
    }

    /// Drops a deleted session's notices.
    pub(crate) fn forget(&mut self, session_id: &str) {
        self.notices.retain(|n| n.session_id != session_id);
    }

    pub(crate) fn clear(&mut self) {
        self.notices.clear();
    }
}

/// What a sound is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cue {
    Done,
    Failed,
    /// A permission, question or plan waits.
    Attention,
}

impl From<Outcome> for Cue {
    fn from(o: Outcome) -> Self {
        match o {
            Outcome::Done => Cue::Done,
            Outcome::Failed => Cue::Failed,
        }
    }
}

/// The file `cue` plays with `sounds`, if any.
pub(crate) fn sound_path(sounds: &Sounds, cue: Cue) -> Option<PathBuf> {
    if !sounds.enabled {
        return None;
    }
    let name = match cue {
        Cue::Done => &sounds.done,
        Cue::Failed => &sounds.failed,
        Cue::Attention => &sounds.attention,
    };
    resolve(name)
}

/// A sound setting's file: a system sound's name, a path, or none.
pub(crate) fn resolve(name: &str) -> Option<PathBuf> {
    let name = name.trim();
    if name.is_empty() || name.eq_ignore_ascii_case("none") {
        return None;
    }
    if name.contains('/') {
        return Some(expand_home(name));
    }
    Some(Path::new(SYSTEM_SOUNDS).join(format!("{name}.aiff")))
}

fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

/// The macOS system sounds' names, sorted.
pub(crate) fn system_sounds() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(SYSTEM_SOUNDS)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            (path.extension()? == "aiff").then(|| path.file_stem()?.to_str().map(String::from))?
        })
        .collect();
    names.sort();
    names
}

/// Plays sounds, at most one per [`SOUND_GAP`].
#[derive(Default)]
pub(crate) struct Player {
    last: Option<Instant>,
}

impl Player {
    pub(crate) fn play(&mut self, sounds: &Sounds, cue: Cue) {
        let Some(path) = sound_path(sounds, cue) else {
            return;
        };
        let now = Instant::now();
        if self.last.is_some_and(|t| now.duration_since(t) < SOUND_GAP) {
            return;
        }
        self.last = Some(now);
        play_file(&path);
    }
}

/// Plays `path` with `afplay`, without waiting for it.
pub(crate) fn play_file(path: &Path) {
    let child = Command::new("/usr/bin/afplay")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = child {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_notice_per_session_newest_first() {
        let mut inbox = Inbox::default();
        inbox.push("a", Outcome::Done, 1);
        inbox.push("b", Outcome::Failed, 2);
        inbox.push("a", Outcome::Failed, 3);
        let ids: Vec<_> = inbox
            .notices()
            .iter()
            .map(|n| n.session_id.as_str())
            .collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(inbox.unread("a"), Some(Outcome::Failed));
        assert_eq!(inbox.unread_count(), 2);
    }

    #[test]
    fn reading_clears_the_mark_but_keeps_the_notice() {
        let mut inbox = Inbox::default();
        inbox.push("a", Outcome::Done, 1);
        inbox.push("b", Outcome::Done, 2);
        assert!(inbox.mark_read("a"));
        assert!(!inbox.mark_read("a"));
        assert_eq!(inbox.unread("a"), None);
        assert_eq!(inbox.notices().len(), 2);
        inbox.mark_all_read();
        assert_eq!(inbox.unread_count(), 0);
        inbox.forget("b");
        assert_eq!(inbox.notices().len(), 1);
    }

    #[test]
    fn the_inbox_is_capped() {
        let mut inbox = Inbox::default();
        for i in 0..(MAX_NOTICES + 5) {
            inbox.push(&i.to_string(), Outcome::Done, i as u64);
        }
        assert_eq!(inbox.notices().len(), MAX_NOTICES);
        assert_eq!(inbox.notices()[0].session_id, (MAX_NOTICES + 4).to_string());
    }

    #[test]
    fn sounds_resolve_by_name_path_or_none() {
        let mut sounds = Sounds::default();
        assert_eq!(
            sound_path(&sounds, Cue::Done),
            Some(PathBuf::from("/System/Library/Sounds/Glass.aiff"))
        );
        sounds.failed = "none".into();
        assert_eq!(sound_path(&sounds, Cue::Failed), None);
        sounds.attention = "/tmp/ding.wav".into();
        assert_eq!(
            sound_path(&sounds, Cue::Attention),
            Some(PathBuf::from("/tmp/ding.wav"))
        );
        sounds.enabled = false;
        assert_eq!(sound_path(&sounds, Cue::Done), None);
    }
}
