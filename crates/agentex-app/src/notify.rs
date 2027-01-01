//! What the app tells the user about tasks they aren't looking at: the
//! notification inbox behind the bell, the unread mark in the sidebar, and
//! the sounds.
//!
//! Like ZCode, a task notifies when it finishes or starts needing the user
//! (see [`crate::attention`]), and only when the user isn't looking at it:
//! another task is open, or the window isn't active. Unlike ZCode, the
//! notices stay in the app (the bell), not in macOS's Notification Center.
//!
//! A turn that ends is not always the end of the task: work in the background
//! may wake the agent again, many times. Each end updates the notice, but the
//! sound waits until nothing is left to run and plays once. Requests for the
//! user sound as they arrive.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agentex_core::config::Sounds;

use crate::attention::{HOLD_MAX, Pr, PrCache, Status, TurnEnd};

/// Notices kept in the inbox; older ones drop off.
const MAX_NOTICES: usize = 50;
/// Sounds closer than this play once.
const SOUND_GAP: Duration = Duration::from_secs(1);
const SYSTEM_SOUNDS: &str = "/System/Library/Sounds";

/// A finished turn, or a task that started needing the user, in the inbox.
#[derive(Clone, Debug)]
pub(crate) struct Notice {
    pub(crate) session_id: String,
    /// The state it reached: Done, or one that needs the user.
    pub(crate) status: Status,
    /// Milliseconds since the epoch, like `SessionMeta::updated_at`.
    pub(crate) at: u64,
    pub(crate) read: bool,
}

/// The notices, newest first: one per session, the latest.
#[derive(Default)]
pub(crate) struct Inbox {
    notices: Vec<Notice>,
}

impl Inbox {
    pub(crate) fn notices(&self) -> &[Notice] {
        &self.notices
    }

    /// Adds an unread notice for `session_id`, replacing its older one.
    pub(crate) fn push(&mut self, session_id: &str, status: Status, at: u64) {
        self.notices.retain(|n| n.session_id != session_id);
        self.notices.insert(
            0,
            Notice {
                session_id: session_id.to_string(),
                status,
                at,
                read: false,
            },
        );
        self.notices.truncate(MAX_NOTICES);
    }

    /// The state the user hasn't seen yet for `session_id`.
    pub(crate) fn unread(&self, session_id: &str) -> Option<Status> {
        self.notices
            .iter()
            .find(|n| n.session_id == session_id && !n.read)
            .map(|n| n.status)
    }

    #[cfg(test)]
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
    /// A permission or question waits.
    Attention,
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
    /// Every cue asked for, for the tests.
    #[cfg(test)]
    asked: Vec<Cue>,
}

impl Player {
    pub(crate) fn play(&mut self, sounds: &Sounds, cue: Cue) {
        let Some(path) = sound_path(sounds, cue) else {
            return;
        };
        #[cfg(test)]
        self.asked.push(cue);
        let now = Instant::now();
        if self.last.is_some_and(|t| now.duration_since(t) < SOUND_GAP) {
            return;
        }
        self.last = Some(now);
        play_file(&path);
    }
}

/// Plays `path` with `afplay`, without waiting for it. Silent in tests: each
/// one that ends a turn would be heard by whoever runs them.
pub(crate) fn play_file(path: &Path) {
    if cfg!(test) {
        return;
    }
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

/// Outcome of handling a turn that finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FinishNotice {
    /// Already visible to the user, or already waiting on them.
    Ignored,
    /// Held until the branch's pull request is re-read (or [`HOLD_MAX`] elapses).
    Held,
    /// Added to the inbox.
    Notified,
}

/// Notification, unread, and attention state kept behind a focused interface.
/// GPUI timers, window activation hooks, and rendering remain in `AgentexApp`.
pub(crate) struct Notifications {
    /// Finished turns and waiting transitions the user wasn't looking at, behind the bell.
    inbox: Inbox,
    sounds: Player,
    /// Tasks with a notice whose sound waits for the task to have nothing
    /// left to run.
    unsounded: HashSet<String>,
    /// What was last told of the branch of each task with work in the
    /// background, and whether for a conflict with main (else its pull
    /// request), until that work ends or the cause is gone.
    branch_told: HashMap<String, (Status, bool)>,
    /// How each task's last turn ended, until its next one starts.
    turn_ends: HashMap<String, TurnEnd>,
    /// The state each task was last seen in, to notice when one starts
    /// needing the user.
    attention: HashMap<String, Option<Status>>,
    /// The pull requests of task branches.
    prs: PrCache,
    /// Finished turns whose notice waits for their branch's pull request to
    /// be read again, and since when.
    held: HashMap<String, Instant>,
    /// The tasks that need the user, computed once per frame for the
    /// sidebar and the bell.
    needing: Vec<(String, Status)>,
    /// Whether the window is the active one, so the user can see it.
    window_active: bool,
    /// Grows when what a task's state is derived from here may have changed:
    /// unread notices, turn ends, pull requests.
    revision: u64,
}

impl Default for Notifications {
    fn default() -> Self {
        Self {
            inbox: Inbox::default(),
            sounds: Player::default(),
            unsounded: HashSet::new(),
            branch_told: HashMap::new(),
            turn_ends: HashMap::new(),
            attention: HashMap::new(),
            prs: PrCache::default(),
            held: HashMap::new(),
            needing: Vec::new(),
            window_active: true,
            revision: 0,
        }
    }
}

impl Notifications {
    pub(crate) fn set_window_active(&mut self, active: bool) {
        self.window_active = active;
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn window_active(&self) -> bool {
        self.window_active
    }

    /// Whether the user sees the conversation an event is for: it is the open
    /// one, shown (not Settings), in the active window.
    pub(crate) fn seen(&self, open: bool, settings_open: bool) -> bool {
        open && self.window_active && !settings_open
    }

    pub(crate) fn notices(&self) -> &[Notice] {
        self.inbox.notices()
    }

    pub(crate) fn unread(&self, session_id: &str) -> Option<Status> {
        self.inbox.unread(session_id)
    }

    pub(crate) fn mark_read(&mut self, session_id: &str) -> bool {
        let changed = self.inbox.mark_read(session_id);
        self.revision += u64::from(changed);
        changed
    }

    pub(crate) fn mark_all_read(&mut self) {
        self.revision += 1;
        self.inbox.mark_all_read();
    }

    pub(crate) fn clear_inbox(&mut self) {
        self.revision += 1;
        self.inbox.clear();
    }

    /// Only a visible conversation consumes a held or unread notice.
    pub(crate) fn mark_open_read(&mut self, session_id: &str, settings_open: bool) -> bool {
        if !self.seen(true, settings_open) {
            return false;
        }
        self.held.remove(session_id);
        self.mark_read(session_id)
    }

    pub(crate) fn turn_end(&self, id: &str) -> Option<TurnEnd> {
        self.turn_ends.get(id).copied()
    }

    pub(crate) fn record_turn_started(&mut self, id: &str) {
        self.revision += 1;
        self.turn_ends.remove(id);
        // This turn's end says how the task stands.
        self.unsounded.remove(id);
    }

    pub(crate) fn record_turn_ended(
        &mut self,
        id: String,
        end: TurnEnd,
        branch: Option<(&Path, &str)>,
        now: Instant,
    ) {
        self.revision += 1;
        if let Some((repo, branch)) = branch {
            self.prs.mark_stale(repo, branch, now);
        }
        self.turn_ends.insert(id, end);
    }

    pub(crate) fn pr(&self, repo: &Path, branch: &str) -> Option<&Pr> {
        self.prs.get(repo, branch)
    }

    pub(crate) fn prs(&self) -> &PrCache {
        &self.prs
    }

    pub(crate) fn prs_mut(&mut self) -> &mut PrCache {
        self.revision += 1;
        &mut self.prs
    }

    pub(crate) fn needing(&self) -> &[(String, Status)] {
        &self.needing
    }

    pub(crate) fn set_needing(&mut self, needing: Vec<(String, Status)>) {
        self.needing = needing;
    }

    pub(crate) fn held_ids(&self) -> Vec<String> {
        self.held.keys().cloned().collect()
    }

    /// A new request can have the same status as its predecessor.
    /// Only actual arrivals reset deduplication, never a PR refresh.
    pub(crate) fn new_request(&mut self, id: &str) {
        self.attention.remove(id);
    }

    /// Adds a notice and plays its cue, or leaves the cue for
    /// [`Self::sound_settled`] while the task `goes_on`.
    fn notify(&mut self, id: &str, status: Status, goes_on: bool, sounds: &Sounds, now_ms: u64) {
        self.revision += 1;
        self.inbox.push(id, status, now_ms);
        if goes_on {
            self.unsounded.insert(id.to_string());
        } else {
            self.unsounded.remove(id);
            self.sounds.play(sounds, status.cue());
        }
    }

    /// The task has nothing left to run, or waits for an answer: plays the
    /// cue its notice left waiting, for how the task stands now, unless the
    /// user saw the notice meanwhile.
    pub(crate) fn sound_settled(&mut self, id: &str, status: Option<Status>, sounds: &Sounds) {
        if self.unsounded.remove(id) && self.unread(id).is_some() {
            let status = status.filter(|s| s.needs_user()).unwrap_or(Status::Done);
            self.sounds.play(sounds, status.cue());
        }
    }

    /// Whether `status`, which the task's branch gave it, needs the user and
    /// differs from the last one told, or has another cause: a `conflict`
    /// with main or the pull request. Notes it as told.
    pub(crate) fn branch_news(&mut self, id: &str, status: Option<Status>, conflict: bool) -> bool {
        status.filter(|s| s.needs_user()).is_some_and(|s| {
            let told = (s, conflict);
            self.branch_told.insert(id.to_string(), told) != Some(told)
        })
    }

    /// Forgets what was told once its cause is gone, so that it is news if it
    /// comes back. `pr_waits`: the pull request was read and needs nobody; one
    /// not read since the last turn says nothing.
    pub(crate) fn branch_changed(&mut self, id: &str, conflict: bool, pr_waits: bool) {
        if let Some(&(_, of_conflict)) = self.branch_told.get(id)
            && (if of_conflict { !conflict } else { pr_waits })
        {
            self.branch_told.remove(id);
        }
    }

    pub(crate) fn forget_branch_news(&mut self, id: &str) {
        self.branch_told.remove(id);
    }

    /// The cues asked for so far.
    #[cfg(test)]
    pub(crate) fn cues(&self) -> &[Cue] {
        &self.sounds.asked
    }

    /// Notes a task's current status. When it transitions into a state that
    /// needs the user while unseen (and not `quiet`), pushes a notice and plays
    /// its cue ([`Self::sound_settled`] does, if the task `goes_on`). Returns
    /// whether a notice was pushed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn note_status(
        &mut self,
        id: &str,
        now: Option<Status>,
        open: bool,
        settings_open: bool,
        quiet: bool,
        goes_on: bool,
        sounds: &Sounds,
        now_ms: u64,
    ) -> bool {
        let before = self.attention.insert(id.to_string(), now).flatten();
        if now != before && before == Some(Status::Question) {
            // A request can be resolved without opening this conversation.
            self.mark_read(id);
        }
        if now == before || quiet {
            return false;
        }
        if let Some(s) = now.filter(|s| s.needs_user())
            && !self.seen(open, settings_open)
        {
            self.notify(id, s, goes_on, sounds, now_ms);
            return true;
        }
        false
    }

    /// Handles a turn that just finished. If unseen and not already needing the
    /// user, either holds the notice while its branch's PR is re-read or pushes
    /// a `Done` notice immediately.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn notify_turn_finished(
        &mut self,
        id: &str,
        status: Option<Status>,
        open: bool,
        settings_open: bool,
        branch: Option<(&Path, &str)>,
        goes_on: bool,
        sounds: &Sounds,
        now: Instant,
        now_ms: u64,
    ) -> FinishNotice {
        if self.seen(open, settings_open) || status.is_some_and(Status::needs_user) {
            return FinishNotice::Ignored;
        }
        if let Some((repo, branch)) = branch
            && self.prs.had_pr(repo, branch)
        {
            self.held.insert(id.to_string(), now);
            return FinishNotice::Held;
        }
        self.notify(id, Status::Done, goes_on, sounds, now_ms);
        FinishNotice::Notified
    }

    /// Releases a held "finished" notice once its branch's PR was re-read (or
    /// when `force` is true / [`HOLD_MAX`] elapsed), unless the task is now
    /// seen, working, or needing the user. Returns whether a notice was pushed.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn release_held(
        &mut self,
        id: &str,
        status: Option<Status>,
        open: bool,
        settings_open: bool,
        branch: Option<(&Path, &str)>,
        force: bool,
        goes_on: bool,
        sounds: &Sounds,
        now: Instant,
        now_ms: u64,
    ) -> bool {
        let Some(&since) = self.held.get(id) else {
            return false;
        };
        let stale = branch.is_some_and(|(repo, branch)| self.prs.is_stale(repo, branch));
        if stale && !force && now.saturating_duration_since(since) < HOLD_MAX {
            return false;
        }
        self.held.remove(id);
        if self.seen(open, settings_open)
            || status.is_some_and(|s| s.needs_user() || s == Status::Working)
        {
            return false;
        }
        self.notify(id, Status::Done, goes_on, sounds, now_ms);
        true
    }

    /// Drops everything remembered for a deleted task.
    pub(crate) fn forget(&mut self, id: &str) {
        self.revision += 1;
        self.inbox.forget(id);
        self.held.remove(id);
        self.unsounded.remove(id);
        self.branch_told.remove(id);
        self.turn_ends.remove(id);
        self.attention.remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_notice_per_session_newest_first() {
        let mut inbox = Inbox::default();
        inbox.push("a", Status::Done, 1);
        inbox.push("b", Status::Blocked, 2);
        inbox.push("a", Status::Blocked, 3);
        let ids: Vec<_> = inbox
            .notices()
            .iter()
            .map(|n| n.session_id.as_str())
            .collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(inbox.unread("a"), Some(Status::Blocked));
        assert_eq!(inbox.unread_count(), 2);
    }

    #[test]
    fn reading_clears_the_mark_but_keeps_the_notice() {
        let mut inbox = Inbox::default();
        inbox.push("a", Status::Done, 1);
        inbox.push("b", Status::Done, 2);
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
            inbox.push(&i.to_string(), Status::Done, i as u64);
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

    fn silent_sounds() -> Sounds {
        Sounds {
            enabled: false,
            ..Sounds::default()
        }
    }

    #[test]
    fn unread_indicators_follow_window_focus_and_settings_visibility() {
        let mut n = Notifications::default();
        let sounds = silent_sounds();
        let now = Instant::now();

        // Active chat in an active window without Settings is seen: no unread mark.
        assert_eq!(
            n.notify_turn_finished("a", None, true, false, None, false, &sounds, now, 1),
            FinishNotice::Ignored
        );
        assert_eq!(n.unread("a"), None);

        // Background chat completion creates an unread Done indicator.
        assert_eq!(
            n.notify_turn_finished("b", None, false, false, None, false, &sounds, now, 2),
            FinishNotice::Notified
        );
        assert_eq!(n.unread("b"), Some(Status::Done));

        // Active chat finishing while the window is inactive creates an unread mark.
        n.set_window_active(false);
        assert_eq!(
            n.notify_turn_finished("a", None, true, false, None, false, &sounds, now, 3),
            FinishNotice::Notified
        );
        assert_eq!(n.unread("a"), Some(Status::Done));

        assert!(!n.mark_open_read("a", false));
        // While Settings covers the conversation, mark_open_read leaves it unread.
        n.set_window_active(true);
        assert!(!n.mark_open_read("a", true));
        assert_eq!(n.unread("a"), Some(Status::Done));

        // Closing Settings and viewing the conversation clears its unread mark.
        assert!(n.mark_open_read("a", false));
        assert_eq!(n.unread("a"), None);
        assert_eq!(n.unread("b"), Some(Status::Done));

        n.mark_all_read();
        assert_eq!(n.unread("b"), None);
        assert_eq!(n.notices().len(), 2);

        n.clear_inbox();
        assert!(n.notices().is_empty());
    }

    #[test]
    fn background_completion_holds_for_pr_reread_and_releases_once_settled() {
        let mut n = Notifications::default();
        let sounds = silent_sounds();
        let repo = Path::new("/repo");
        let branch = "feat/x";
        let t0 = Instant::now();

        let open_pr = crate::attention::parse_prs(
            br#"[{"number":12,"state":"OPEN","headRefName":"feat/x","statusCheckRollup":[]}]"#,
        )
        .unwrap();
        n.prs_mut().start(repo);
        assert!(n.prs_mut().finish(repo, Ok(open_pr.clone()), t0));

        // Turn finishes in background on a branch that already had a PR:
        // mark PR stale and hold the Done notice until PR is re-read.
        let t1 = t0 + Duration::from_secs(5);
        n.record_turn_ended("s1".into(), TurnEnd::Done, Some((repo, branch)), t1);
        assert_eq!(
            n.notify_turn_finished(
                "s1",
                None,
                false,
                false,
                Some((repo, branch)),
                false,
                &sounds,
                t1,
                10
            ),
            FinishNotice::Held
        );
        assert_eq!(n.unread("s1"), None);

        // Before the PR re-read completes (and before HOLD_MAX), release_held keeps holding.
        assert!(!n.release_held(
            "s1",
            None,
            false,
            false,
            Some((repo, branch)),
            false,
            false,
            &sounds,
            t1 + Duration::from_secs(10),
            20,
        ));
        assert_eq!(n.unread("s1"), None);

        // A PR re-read started after t1 lands with the PR still Open (not needing user).
        let t2 = t1 + Duration::from_secs(15);
        n.prs_mut().start(repo);
        assert!(!n.prs_mut().finish(repo, Ok(open_pr), t2));
        assert!(n.release_held(
            "s1",
            None,
            false,
            false,
            Some((repo, branch)),
            false,
            false,
            &sounds,
            t2,
            30,
        ));
        assert_eq!(n.unread("s1"), Some(Status::Done));

        // If the task now needs the user when released, do not emit a Done notice.
        let t3 = t2 + Duration::from_secs(5);
        n.record_turn_ended("s2".into(), TurnEnd::Done, Some((repo, branch)), t3);
        assert_eq!(
            n.notify_turn_finished(
                "s2",
                None,
                false,
                false,
                Some((repo, branch)),
                false,
                &sounds,
                t3,
                40
            ),
            FinishNotice::Held
        );
        assert!(!n.release_held(
            "s2",
            Some(Status::PrReady),
            false,
            false,
            Some((repo, branch)),
            true,
            false,
            &sounds,
            t3 + HOLD_MAX,
            50,
        ));
        assert_eq!(n.unread("s2"), None);
    }

    #[test]
    fn attention_transitions_notify_once_when_unseen_and_forget_clears_all() {
        let mut n = Notifications::default();
        let sounds = silent_sounds();

        // Quiet reads (initial PR fetch) record state without pushing to inbox.
        assert!(!n.note_status(
            "a",
            Some(Status::PrReady),
            false,
            false,
            true,
            false,
            &sounds,
            1
        ));
        assert_eq!(n.unread("a"), None);

        // Transitioning into Question while unseen notifies once.
        assert!(n.note_status(
            "a",
            Some(Status::Question),
            false,
            false,
            false,
            false,
            &sounds,
            2
        ));
        assert_eq!(n.unread("a"), Some(Status::Question));

        // Repeating the same status does not notify again.
        assert!(!n.note_status(
            "a",
            Some(Status::Question),
            false,
            false,
            false,
            false,
            &sounds,
            3
        ));

        // Transitioning while visible does not notify.
        assert!(!n.note_status(
            "b",
            Some(Status::Blocked),
            true,
            false,
            false,
            false,
            &sounds,
            4
        ));
        assert_eq!(n.unread("b"), None);

        // Forgetting clears inbox, turn_ends, held, and attention history.
        n.record_turn_ended("a".into(), TurnEnd::Question, None, Instant::now());
        n.forget("a");
        assert_eq!(n.unread("a"), None);
        assert_eq!(n.turn_end("a"), None);
        assert!(n.note_status(
            "a",
            Some(Status::Question),
            false,
            false,
            false,
            false,
            &sounds,
            5
        ));
    }

    #[test]
    fn branch_news_is_told_again_only_after_its_cause_went() {
        let mut n = Notifications::default();
        let blocked = Some(Status::Blocked);
        assert!(!n.branch_news("a", None, false));
        assert!(n.branch_news("a", blocked, true));
        // The conflict stands, whatever its pull request does.
        n.branch_changed("a", true, true);
        assert!(!n.branch_news("a", blocked, true));
        // Failing checks are something else, and stay told until read anew.
        assert!(n.branch_news("a", blocked, false));
        n.branch_changed("a", false, false);
        assert!(!n.branch_news("a", blocked, false));
        n.branch_changed("a", false, true);
        assert!(n.branch_news("a", blocked, false));
    }
}
