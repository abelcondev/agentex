//! Which results of worktree tasks the user has gone over, so the Worktrees
//! card (see [`crate::worktrees_card`]) keeps the new ones in sight and folds
//! the rest away. A result is reviewed when its chat is seen, or dismissed
//! from the card. It says nothing about decisions: a question, a plan, a
//! failure or a pull request ready to merge waits whether it was seen or not.
//!
//! Saved in the data directory, so a restart brings nothing back.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Reviews kept, the newest: enough for any project, and the file stays
/// small without following every deleted task.
const MAX_KEPT: usize = 500;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Review {
    /// When, in milliseconds since the epoch.
    at: u64,
    /// Whether its pull request was merged by then: a merge that comes later
    /// is news.
    merged: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    /// When this was first kept: what ended before is history, not news.
    since: u64,
    #[serde(default)]
    tasks: BTreeMap<String, Review>,
}

fn read(file: &PathBuf) -> Option<Saved> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

pub(crate) struct Reviewed {
    file: PathBuf,
    saved: Saved,
    revision: u64,
}

impl Reviewed {
    pub(crate) fn load(file: PathBuf, now: u64) -> Self {
        let found = read(&file);
        let fresh = found.is_none();
        let mut this = Self {
            file,
            saved: found.unwrap_or(Saved {
                since: now,
                ..Default::default()
            }),
            revision: 0,
        };
        if fresh {
            this.save();
        }
        this
    }

    /// Changes with every review.
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether a result last updated at `updated_at`, with its pull request
    /// `merged` or not, is one the user hasn't gone over.
    pub(crate) fn is_new(&self, id: &str, updated_at: u64, merged: bool) -> bool {
        match self.saved.tasks.get(id) {
            Some(r) => updated_at > r.at || (merged && !r.merged),
            None => updated_at > self.saved.since,
        }
    }

    /// The results `tasks` (each id, and whether it is merged) were gone over
    /// at `now`.
    pub(crate) fn review<'a>(
        &mut self,
        tasks: impl IntoIterator<Item = (&'a str, bool)>,
        now: u64,
    ) {
        // Another window of the app may have saved its own since.
        if let Some(found) = read(&self.file) {
            for (id, theirs) in found.tasks {
                let ours = self.saved.tasks.entry(id).or_default();
                if theirs.at > ours.at {
                    *ours = theirs;
                }
            }
        }
        for (id, merged) in tasks {
            let r = self.saved.tasks.entry(id.to_string()).or_default();
            // Not read yet isn't "not merged any more".
            r.merged |= merged;
            r.at = now;
        }
        while self.saved.tasks.len() > MAX_KEPT {
            let oldest = self.saved.tasks.iter().min_by_key(|(_, r)| r.at);
            let Some(id) = oldest.map(|(id, _)| id.clone()) else {
                break;
            };
            self.saved.tasks.remove(&id);
        }
        self.revision += 1;
        self.save();
    }

    fn save(&mut self) {
        let saved = serde_json::to_vec(&self.saved)
            .map_err(std::io::Error::other)
            .and_then(|json| {
                if let Some(dir) = self.file.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                // Whole or not at all: a cut file would bring it all back.
                let tmp = self
                    .file
                    .with_extension(format!("{}.tmp", agentex_core::session::new_id()));
                std::fs::write(&tmp, json)?;
                std::fs::rename(&tmp, &self.file)
            });
        if let Err(e) = saved {
            eprintln!("could not save the reviewed results: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_KEPT, Reviewed};

    fn file() -> std::path::PathBuf {
        std::env::temp_dir()
            .join(format!(
                "agentex-reviewed-{}",
                agentex_core::session::new_id()
            ))
            .join("reviewed.json")
    }

    #[test]
    fn a_result_is_new_until_reviewed_and_again_when_it_changes() {
        let mut r = Reviewed::load(file(), 100);
        assert!(!r.is_new("a", 90, true), "it ended before this was kept");
        assert!(r.is_new("a", 110, false));
        r.review([("a", false)], 120);
        assert!(!r.is_new("a", 110, false));
        // Another turn, or its merge.
        assert!(r.is_new("a", 130, false));
        assert!(r.is_new("a", 110, true));
        r.review([("a", true)], 140);
        assert!(!r.is_new("a", 110, true));
        // Seen again before its pull request is read after a restart.
        r.review([("a", false)], 150);
        assert!(!r.is_new("a", 110, true));
    }

    #[test]
    fn reviews_outlive_a_restart_and_a_second_window() {
        let file = file();
        let mut one = Reviewed::load(file.clone(), 100);
        let mut two = Reviewed::load(file.clone(), 200);
        one.review([("a", false)], 210);
        two.review([("b", false)], 220);
        let again = Reviewed::load(file, 300);
        for id in ["a", "b"] {
            assert!(!again.is_new(id, 150, false));
        }
        assert!(again.is_new("c", 150, false), "since the first start");
    }

    #[test]
    fn only_the_newest_reviews_are_kept() {
        let mut r = Reviewed::load(file(), 0);
        let ids: Vec<String> = (0..=MAX_KEPT).map(|n| format!("t{n}")).collect();
        for (n, id) in ids.iter().enumerate().take(3) {
            r.review([(id.as_str(), false)], 10 + n as u64);
        }
        r.review(ids[3..].iter().map(|id| (id.as_str(), false)), 50);
        assert_eq!(r.saved.tasks.len(), MAX_KEPT);
        assert!(r.is_new("t0", 5, false) && !r.is_new("t1", 5, false));
    }
}
