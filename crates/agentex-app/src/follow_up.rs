//! The local chat's follow_up_worktree tool, on the app's side: it finds the
//! one worktree chat the call names, in the asking chat's project, and puts
//! the instruction in that chat's message queue, as a message the user typed
//! there would wait. A chat that isn't open is resumed from its saved
//! session, parked, with its own model, mode and conversation. Nothing it
//! waits on (a permission, a question, a plan) is answered.
//!
//! Each delivery has an id and a [`Record`]: which chat asked, which task it
//! went to and its [`State`]. Records outlive the app, so both chats show
//! the state after a restart; the instruction itself is only in the chats.
//! The queue doesn't outlive it, so what was still queued then was not
//! delivered.
//!
//! What the user decides in the worktree chat wins over what they asked in
//! the local chat before that: once they stop it, or take a follow-up out of
//! its queue, nothing more is delivered for that earlier request
//! ([`FollowUps::held`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use agentex_core::Unfinished;
use agentex_core::continuation::{Plan, Request as Awaited};
use agentex_core::follow_up_worktree::{self as follow, Delivery, Request, State, Target};
use serde::{Deserialize, Serialize};

use super::*;
use crate::attention::Status;
use crate::draft::{Draft, DraftKey};
use crate::icons::Lucide;
use crate::project_activity::short;

/// Where a call waits for its answer.
pub(crate) type FollowUpReply = oneshot::Sender<Result<Delivery, String>>;

/// Records kept, the newest.
const MAX_RECORDS: usize = 200;
/// Tasks an error lists at most.
const MAX_LISTED: usize = 20;
/// Characters of a task's title in a result.
const MAX_TITLE: usize = 80;

/// One delivery, as saved.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Record {
    pub(crate) id: String,
    /// The local chat that asked, by its session's id then.
    pub(crate) origin: String,
    /// The project of both chats: its main checkout's identity.
    pub(crate) project: PathBuf,
    /// The worktree chat it goes to, by its session's id.
    pub(crate) task: String,
    pub(crate) branch: String,
    #[serde(default)]
    pub(crate) issue: Option<u64>,
    pub(crate) state: State,
    /// Milliseconds since the epoch.
    pub(crate) created_at: u64,
    pub(crate) updated_at: u64,
    /// The rest tells a repeated call, in this run of the app only.
    #[serde(skip)]
    instruction: String,
    /// The user's message the call answers ([`Conversation::asked`]).
    #[serde(skip)]
    asked: Option<Instant>,
}

/// The deliveries the app knows, oldest first.
#[derive(Default)]
pub(crate) struct FollowUps {
    records: Vec<Record>,
    /// When the user last stopped a chat or took a follow-up out of its
    /// queue, by session.
    holds: HashMap<String, Instant>,
    file: PathBuf,
    /// Grows when a state changes.
    revision: u64,
}

/// The records saved in `file`; none if it is missing or unreadable.
fn read(file: &Path) -> Vec<Record> {
    std::fs::read(file)
        .ok()
        .and_then(|json| serde_json::from_slice(&json).ok())
        .unwrap_or_default()
}

/// Saves `record` in `file`, over what it had for it. The file is read
/// again first: another window of the app may have added its own.
fn write(file: &Path, record: &Record) -> std::io::Result<()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _one = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut all = read(file);
    match all.iter_mut().find(|r| r.id == record.id) {
        Some(r) => *r = record.clone(),
        None => all.push(record.clone()),
    }
    let extra = all.len().saturating_sub(MAX_RECORDS);
    all.drain(..extra);
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(&all)?)?;
    std::fs::rename(&tmp, file)
}

impl FollowUps {
    pub(crate) fn load() -> Self {
        Self::load_from(session::data_dir().join("follow-ups.json"))
    }

    fn load_from(file: PathBuf) -> Self {
        let mut records = read(&file);
        for r in &mut records {
            if r.state == State::Queued {
                r.state = State::Closed;
            }
        }
        Self {
            records,
            file,
            ..Self::default()
        }
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn get(&self, id: &str) -> Option<&Record> {
        self.records.iter().rev().find(|r| r.id == id)
    }

    /// The last delivery to chat `task`.
    pub(crate) fn last_to(&self, task: &str) -> Option<&Record> {
        self.records.iter().rev().find(|r| r.task == task)
    }

    fn save(&mut self, record: &Record) {
        self.revision += 1;
        if let Err(e) = write(&self.file, record) {
            eprintln!("could not save a follow-up's state: {e}");
        }
    }

    fn add(&mut self, record: Record) {
        self.save(&record);
        self.records.push(record);
        let extra = self.records.len().saturating_sub(MAX_RECORDS);
        self.records.drain(..extra);
    }

    /// Notes how a queued delivery ended. The first end stands.
    fn settle(&mut self, id: &str, state: State) {
        self.change(id, State::Queued, state);
    }

    fn change(&mut self, id: &str, from: State, state: State) {
        let Some(r) = self
            .records
            .iter_mut()
            .find(|r| r.id == id && r.state == from)
        else {
            return;
        };
        r.state = state;
        r.updated_at = session::now_ms();
        let r = r.clone();
        self.save(&r);
    }

    /// Chat `task` is being deleted, and its queue with it.
    pub(crate) fn forget_task(&mut self, task: &str) {
        self.holds.remove(task);
        let queued: Vec<String> = self
            .records
            .iter()
            .filter(|r| r.task == task && r.state == State::Queued)
            .map(|r| r.id.clone())
            .collect();
        for id in queued {
            self.settle(&id, State::Deleted);
        }
    }

    /// The user stopped chat `task`, or refused what waited there.
    pub(crate) fn hold(&mut self, task: &str) {
        self.holds.insert(task.to_string(), Instant::now());
    }

    /// Chat `from` goes on as session `to`, with its deliveries and the
    /// user's stop.
    pub(crate) fn forked(&mut self, from: &str, to: &str) {
        self.carry_hold(from, to);
        let mut moved = Vec::new();
        for r in self.records.iter_mut().filter(|r| r.task == from) {
            r.task = to.to_string();
            moved.push(r.clone());
        }
        for r in moved {
            self.save(&r);
        }
    }

    /// The user's stop of chat `from` holds for `to`, which takes its place.
    pub(crate) fn carry_hold(&mut self, from: &str, to: &str) {
        if let Some(at) = self.holds.get(from).copied() {
            self.holds.insert(to.to_string(), at);
        }
    }

    /// Delivery `id` ended because the user stopped its chat, which holds
    /// it. A stop already noted keeps its time: they may have asked for this
    /// again since.
    fn stopped(&mut self, id: &str) {
        let Some(r) = self.get(id) else { return };
        if !self.held(&r.task, r.asked) {
            let task = r.task.clone();
            self.hold(&task);
        }
    }

    /// Whether the user held chat `task` after `since`.
    fn held(&self, task: &str, since: Option<Instant>) -> bool {
        self.holds
            .get(task)
            .is_some_and(|at| since.is_none_or(|since| *at > since))
    }

    /// The delivery `ask` would repeat: the same instruction to the same
    /// chat, still queued, or taken already for the same message of the
    /// user. Asked again later, it is a new one.
    fn repeated(&self, ask: &Ask, task: &str) -> Option<&Record> {
        self.records.iter().rev().find(|r| {
            r.task == task
                && r.instruction == ask.instruction
                && match r.state {
                    State::Queued => true,
                    State::Delivered => r.asked == ask.asked,
                    _ => false,
                }
        })
    }
}

/// A call, and the message of the user it answers.
struct Ask {
    /// The asking conversation, and when it called.
    token: u64,
    called: Instant,
    origin: String,
    /// The asking chat's folder: its project is where tasks are looked for.
    cwd: PathBuf,
    asked: Option<Instant>,
    instruction: String,
    /// What the user asked for after it.
    then: Option<Plan>,
}

/// A chat a call may name.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Task {
    id: String,
    title: String,
    branch: String,
    cwd: PathBuf,
    /// Only unmarked worktrees can have multiple candidate issues.
    issues: Vec<u64>,
    explicit: bool,
}

impl Task {
    /// The issue to show in the task list and record with the delivery.
    fn issue(&self) -> Option<u64> {
        match self.issues.as_slice() {
            [number] => Some(*number),
            _ => None,
        }
    }

    /// The issues it may work on: one when that is sure. A branch ends with
    /// its issue, and with a number more when that name was taken
    /// (`login-12-2`).
    fn legacy_issues(title: &str, branch: &str) -> Vec<u64> {
        let mut found: Vec<u64> = if branch.contains('-') {
            branch
                .rsplit('-')
                .map_while(|part| part.parse().ok().filter(|&n| n > 0))
                .collect()
        } else {
            Vec::new()
        };
        let mut from_title = Vec::new();
        for rest in title.split('#').skip(1) {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if let Ok(n) = digits.parse::<u64>()
                && n > 0
                && !from_title.contains(&n)
            {
                from_title.push(n);
            }
        }
        if let [n] = from_title[..]
            && found.contains(&n)
        {
            return vec![n];
        }
        for n in from_title {
            if !found.contains(&n) {
                found.push(n);
            }
        }
        found
    }

    /// Whether what the call gives is true of this chat; `None` when it may
    /// be: its branch and title name several issues, and nothing else in the
    /// call tells.
    fn fits(&self, target: &Target) -> Option<bool> {
        if target.task.as_ref().is_some_and(|t| *t != self.id)
            || target.branch.as_ref().is_some_and(|b| *b != self.branch)
        {
            return Some(false);
        }
        let Some(n) = target.issue else {
            return Some(true);
        };
        if !self.issues.contains(&n) {
            return Some(false);
        }
        let pinned = target.task.is_some() || target.branch.is_some();
        (pinned || self.issues.len() == 1).then_some(true)
    }

    fn describe(&self) -> String {
        let issue = self
            .issue()
            .map(|n| format!("issue #{n}, "))
            .unwrap_or_default();
        format!("- task {}: {issue}branch {}", self.id, self.branch)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Miss {
    Unknown,
    Several,
    Archived,
}

/// The one of `tasks` that `target` names. `archived` are the project's
/// worktree chats in History, which can't go on.
fn pick<'a>(target: &Target, tasks: &'a [Task], archived: &[Task]) -> Result<&'a Task, Miss> {
    let mut found: Vec<&Task> = tasks
        .iter()
        .filter(|t| t.fits(target) != Some(false))
        .collect();
    // A legacy guess must not shadow a recorded owner. More than one
    // recorded owner still needs an id or branch to disambiguate.
    if target.issue.is_some() && found.iter().any(|t| t.explicit) {
        found.retain(|t| t.explicit);
    }
    match found[..] {
        [one] if one.fits(target) == Some(true) => Ok(one),
        [] if archived.iter().any(|t| t.fits(target) != Some(false)) => Err(Miss::Archived),
        [] => Err(Miss::Unknown),
        _ => Err(Miss::Several),
    }
}

/// What a call names, for an error.
fn describe(target: &Target) -> String {
    let parts = [
        target.task.as_ref().map(|t| format!("task {t}")),
        target.issue.map(|n| format!("issue #{n}")),
        target.branch.as_ref().map(|b| format!("branch {b}")),
    ];
    parts.into_iter().flatten().collect::<Vec<_>>().join(", ")
}

const STOPPED: &str = "the user stopped Project chat, so nothing was sent";
const HELD: &str = "the user stopped that chat, or removed a follow-up from its queue, after asking for this. Don't send it again unless they ask for it in a new message here; an answer on a card doesn't count";

/// The delivery a follow_up_worktree call made, from its result.
pub(crate) fn sent_by(item: &Item) -> Option<Delivery> {
    match item {
        Item::Tool {
            name,
            output: Some((output, false)),
            ..
        } if name == follow::TOOL => follow::parse_result(output),
        _ => None,
    }
}

/// The delivery's id and the instruction of a message waiting in a queue,
/// when it is a follow-up from the local chat.
fn queued(draft: &Draft) -> Option<(String, String)> {
    let content = draft.content.as_ref()?;
    let text = content.text().to_string();
    follow::parse_message(&text).map(|(id, text)| (id.into(), text.into()))
}

/// A rewound prompt for the composer: of a follow-up, just the instruction,
/// as what the user sends again is theirs.
pub(crate) fn own_words(prompt: String) -> String {
    match follow::parse_message(&prompt) {
        Some((_, instruction)) => instruction.to_string(),
        None => prompt,
    }
}

/// The instruction of a follow-up waiting in a queue.
pub(crate) fn queued_instruction(draft: &Draft) -> Option<String> {
    queued(draft).map(|(_, instruction)| instruction)
}

impl AgentexApp {
    /// Answers a follow_up_worktree call of conversation `token`.
    pub(crate) fn follow_up_worktree(
        &mut self,
        token: u64,
        request: Request,
        reply: FollowUpReply,
        cx: &mut Context<Self>,
    ) {
        let Some(origin) = self.conversations.get(&token) else {
            let _ = reply.send(Err(STOPPED.into()));
            return;
        };
        let ask = Ask {
            token,
            called: Instant::now(),
            origin: origin.session_id.clone(),
            cwd: origin.cwd.clone(),
            asked: origin.asked,
            instruction: request.instruction,
            then: request.then,
        };
        // Stopped since: the call is over.
        if self.follow_up_over(&ask, &reply) {
            let _ = reply.send(Err(STOPPED.into()));
            return;
        }
        // Without the user's words for what comes after it, nothing is sent.
        if let Some(Err(e)) = ask.then.as_ref().map(|t| self.check_plan(token, t, None)) {
            let _ = reply.send(Err(e));
            return;
        }
        let found = self
            .follow_up_target(&ask.cwd, &request.target)
            .and_then(|task| {
                // Before a chat is resumed for nothing.
                let known = self.follow_up_known(&ask, &task)?;
                Ok((task, known))
            });
        match found {
            Err(e) => {
                let _ = reply.send(Err(e));
            }
            Ok((_, Some(known))) => {
                let _ = reply.send(Ok(known));
            }
            Ok((task, None)) if self.conversation(&task.id).is_some() => {
                self.deliver(&ask, &task, reply, cx)
            }
            Ok((task, None)) => self.resume_and_deliver(ask, task.id, reply, cx),
        }
    }

    /// The chat `target` names in the project of `cwd`, or why there isn't
    /// one to send to.
    fn follow_up_target(&self, cwd: &Path, target: &Target) -> Result<Task, String> {
        let worktrees = self.workspace.worktrees();
        // The core only offers the tool to the local chat; a worktree's
        // never gets here.
        if worktrees.info(cwd).is_some_and(|f| f.linked.is_some()) {
            return Err(follow::NOT_LOCAL.into());
        }
        let (_, key) = self.chat_project_for(cwd);
        let task = |m: &SessionMeta| {
            let folder = worktrees.info(&m.cwd)?;
            let linked = folder.linked.as_ref()?;
            (folder.project_key == key).then(|| Task {
                id: m.id.clone(),
                title: m.title.clone(),
                issues: match &linked.source {
                    worktree::TaskSource::Legacy => Task::legacy_issues(&m.title, &linked.branch),
                    _ => self.task_issue(m).into_iter().collect(),
                },
                explicit: matches!(linked.source, worktree::TaskSource::Issue(_)),
                branch: linked.branch.clone(),
                cwd: m.cwd.clone(),
            })
        };
        let (tasks, archived) = self.with_all_sections(false, |s| {
            let tasks: Vec<Task> = s
                .worktrees
                .iter()
                .flat_map(|g| &g.rows)
                .filter(|r| !r.placeholder)
                .filter_map(|r| task(r.meta))
                .collect();
            let archived: Vec<Task> = s.history.iter().filter_map(|m| task(m)).collect();
            (tasks, archived)
        });
        let why = match pick(target, &tasks, &archived) {
            Ok(t) if self.ending.contains(&t.cwd) || self.workspace.is_deleting(&t.id) => {
                return Err("that task is being deleted".into());
            }
            Ok(t) => return Ok(t.clone()),
            Err(miss) => miss,
        };
        let what = describe(target);
        let elsewhere = target.task.as_ref().is_some_and(|id| {
            self.workspace
                .session(id)
                .is_some_and(|m| self.chat_project_for(&m.cwd).1 != key)
        });
        let mut error = match why {
            Miss::Archived => format!(
                "the chat for {what} is archived in History, where chats are only read. The user can hand the work off again with start_worktree"
            ),
            Miss::Unknown if elsewhere => {
                format!("{what} belongs to another project; Project chat only reaches its own")
            }
            Miss::Unknown => format!("no task of this project fits {what}"),
            Miss::Several => format!("{what} doesn't tell this project's tasks apart"),
        };
        if tasks.is_empty() {
            error.push_str(". This project has no tasks in worktrees.");
        } else {
            let list: Vec<String> = tasks.iter().take(MAX_LISTED).map(Task::describe).collect();
            error.push_str(&format!(". This project's tasks:\n{}", list.join("\n")));
        }
        Err(error)
    }

    /// What is known of `ask` before sending it: the delivery it repeats, or
    /// that the user doesn't want it any more.
    fn follow_up_known(&self, ask: &Ask, task: &Task) -> Result<Option<Delivery>, String> {
        let stopping = self.conversation(&task.id).is_some_and(|c| c.stopping);
        if stopping || self.follow_ups.held(&task.id, ask.asked) {
            return Err(HELD.into());
        }
        if let Some(known) = self.follow_ups.repeated(ask, &task.id) {
            return Ok(Some(self.delivery(&ask.origin, known, task, true)));
        }
        if ask.then.is_some() {
            let store = &self.continuations.store;
            store
                .check(&ask.origin, Some(&task.id))
                .map_err(|e| format!("{e:#}"))?;
        }
        Ok(None)
    }

    /// `record` as the answer to a call of chat `origin`, which may not be
    /// the one that sent it: that one was cleared or forked.
    fn delivery(&self, origin: &str, record: &Record, task: &Task, duplicate: bool) -> Delivery {
        let waiting_on = self
            .status_at(&task.id, Some(&task.cwd))
            .filter(|s| matches!(s, Status::Question | Status::Plan))
            .map(|s| self.status_detail(&task.id, s));
        Delivery {
            delivery_id: record.id.clone(),
            task: task.id.clone(),
            issue: record.issue,
            branch: task.branch.clone(),
            title: short(&task.title, MAX_TITLE),
            instruction: record.instruction.clone(),
            state: record.state,
            busy: self.conversation(&task.id).is_some_and(|c| c.running)
                || self.updating_from_main(&task.cwd),
            duplicate,
            waiting_on,
            continuation: self
                .continuations
                .store
                .pending_after(origin, &task.id)
                .map(|c| c.id.clone()),
        }
    }

    /// Whether `ask` ended before it was sent. An engine's call can outlive
    /// the turn that made it, so its closed reply isn't enough.
    fn follow_up_over(&self, ask: &Ask, reply: &FollowUpReply) -> bool {
        reply.is_closed() || self.call_over(ask.token, &ask.origin, ask.asked, ask.called)
    }

    /// Whether what chat `origin`, on conversation `token`, `called` for is
    /// over: its turn ended, or the user stopped or left the chat since they
    /// `asked`.
    pub(crate) fn call_over(
        &self,
        token: u64,
        origin: &str,
        asked: Option<Instant>,
        called: Instant,
    ) -> bool {
        self.conversations
            .get(&token)
            .is_none_or(|c| !c.running || c.stopping || c.session_id != origin)
            || self.follow_ups.held(origin, asked.or(Some(called)))
    }

    /// Reads chat `id`'s saved session and parks it, then delivers `ask`.
    /// Whatever changed while it was read is looked at again.
    fn resume_and_deliver(
        &mut self,
        ask: Ask,
        id: String,
        reply: FollowUpReply,
        cx: &mut Context<Self>,
    ) {
        let revision = self.workspace.title_revision();
        let load = id.clone();
        let read = cx
            .background_executor()
            .spawn(async move { Session::load(&load) });
        cx.spawn(async move |this, cx| {
            let saved = read.await;
            let _ = this.update(cx, |this, cx| {
                // Stopped meanwhile: nothing was sent, and nothing is.
                if this.follow_up_over(&ask, &reply) {
                    let _ = reply.send(Err(STOPPED.into()));
                    return;
                }
                let target = Target {
                    task: Some(id.clone()),
                    ..Target::default()
                };
                let task = match this.follow_up_target(&ask.cwd, &target) {
                    Ok(task) => task,
                    Err(e) => {
                        let _ = reply.send(Err(e));
                        return;
                    }
                };
                // The user may have opened it: one agent per chat.
                if this.conversation(&id).is_none() {
                    // A rename can replace the file during the read.
                    if revision != this.workspace.title_revision() {
                        return this.resume_and_deliver(ask, id, reply, cx);
                    }
                    let parked = saved
                        .map_err(|e| format!("could not open that chat: {e:#}"))
                        .and_then(|saved| this.park_saved(saved, cx));
                    if let Err(e) = parked {
                        let _ = reply.send(Err(e));
                        return;
                    }
                }
                this.deliver(&ask, &task, reply, cx);
            });
        })
        .detach();
    }

    /// Opens a saved chat without showing it, as it was left: its model,
    /// mode, conversation and unsent draft.
    fn park_saved(&mut self, saved: Session, cx: &mut Context<Self>) -> Result<(), String> {
        // As for a new worktree chat: the file may have changed.
        let config = Config::load()
            .ok()
            .filter(|c| c.provider(Some(&saved.provider)).is_ok())
            .unwrap_or_else(|| self.config.clone());
        let provider = config
            .provider(Some(&saved.provider))
            .map_err(|_| {
                format!(
                    "that chat runs on {}, which isn't set up any more; the user can open it and pick a model",
                    saved.provider
                )
            })?;
        let provider = slash::resumed_provider(&config, &saved, &provider);
        let agent = Agent::resume(saved, provider.clone());
        let items = items_from_history(&agent.history, &agent.checkpoint_marks(), &agent.cwd, cx);
        let (todos, usage, context_tokens) =
            (agent.todos().to_vec(), agent.usage, agent.context_tokens);
        let id = agent.session_id.clone();
        let token = self.park(agent, provider, items, cx);
        let draft = self.drafts.remove(&DraftKey::Chat(id)).unwrap_or_default();
        if let Some(conv) = self.conversations.get_mut(&token) {
            conv.todos = todos;
            conv.usage = usage;
            conv.context_tokens = context_tokens;
            conv.restore_input = draft.content;
            conv.attachments = draft.images;
        }
        Ok(())
    }

    /// Puts `ask` in the queue of `task`'s live chat, once.
    fn deliver(&mut self, ask: &Ask, task: &Task, reply: FollowUpReply, cx: &mut Context<Self>) {
        // The call was stopped: it must not act after that.
        if self.follow_up_over(ask, &reply) {
            let _ = reply.send(Err(STOPPED.into()));
            return;
        }
        match self.follow_up_known(ask, task) {
            Err(e) => {
                let _ = reply.send(Err(e));
                return;
            }
            Ok(Some(known)) => {
                let _ = reply.send(Ok(known));
                return;
            }
            Ok(None) => {}
        }
        let now = session::now_ms();
        let record = Record {
            id: follow::new_id(),
            origin: ask.origin.clone(),
            project: self.chat_project_for(&ask.cwd).1,
            task: task.id.clone(),
            branch: task.branch.clone(),
            issue: task.issue(),
            state: State::Queued,
            created_at: now,
            updated_at: now,
            instruction: ask.instruction.clone(),
            asked: ask.asked,
        };
        // As for a message of the user's: not while main is merged into the
        // branch.
        let merging = self.updating_from_main(&task.cwd);
        let Some(conv) = self
            .conversations
            .values_mut()
            .find(|c| c.session_id == task.id)
        else {
            let _ = reply.send(Err("that chat was closed meanwhile".into()));
            return;
        };
        let text = follow::message(&record.id, &record.instruction);
        let prompt = Prompt::from(text.as_str());
        let pending = if merging {
            conv.session.follow_up_held(prompt)
        } else {
            // A turn of its own: it never joins the running one.
            conv.session.follow_up(prompt, Followup::Queue)
        };
        let draft = Draft::background(Some(text.into()), Vec::new());
        conv.pending_attachments.push((pending.id, draft));
        if let Some(then) = ask.then.clone() {
            // Before the app hears that the message was taken.
            let request = Awaited::Queued(pending.id);
            let names = (record.issue, record.branch.as_str());
            self.register_continuation(ask.token, then, &task.id, names, request);
        }
        let answer = self.delivery(&ask.origin, &record, task, false);
        self.follow_ups.add(record);
        let _ = reply.send(Ok(answer));
        self.unhide_project(&task.cwd, cx);
        self.refresh_sessions(cx);
        cx.notify();
    }

    /// Main was merged into the worktree `key`: what waited for that goes.
    pub(crate) fn release_follow_ups(&self, key: &Path) {
        for c in self.conversations() {
            if self.workspace.cached_folder_key(&c.cwd) == key {
                for (id, _) in c
                    .pending_attachments
                    .iter()
                    .filter(|(_, d)| queued(d).is_some())
                {
                    c.session.release_pending(*id);
                }
            }
        }
    }

    /// A message went to conversation `token`'s agent: if it was a
    /// follow-up, it is delivered.
    pub(crate) fn follow_up_sent(&mut self, text: &str) {
        if let Some((id, _)) = follow::parse_message(text) {
            self.follow_ups.settle(id, State::Delivered);
        }
    }

    /// The turn of a message of conversation `token` didn't finish: with no
    /// answer at all, no agent has taken a follow-up.
    pub(crate) fn follow_up_unfinished(&mut self, token: u64, text: &str, why: Unfinished) {
        let Some((id, _)) = follow::parse_message(text) else {
            return;
        };
        if why == Unfinished::Stopped {
            self.follow_ups.stopped(id);
        }
        if self.conversations.get(&token).is_some_and(|c| c.answering) {
            return;
        }
        let state = match why {
            Unfinished::Blocked => State::Blocked,
            Unfinished::Stopped | Unfinished::Failed => State::Unanswered,
        };
        self.follow_ups.change(id, State::Delivered, state);
    }

    /// A message of conversation `token` was given back unsent, because its
    /// turn was stopped or failed. Whether it was a follow-up: the chat says
    /// so, instead of offering it back as the user's own words.
    pub(crate) fn follow_up_dropped(&mut self, token: u64, text: &str) -> bool {
        let Some((id, instruction)) = follow::parse_message(text) else {
            return false;
        };
        let Some(conv) = self.conversations.get_mut(&token) else {
            return true;
        };
        let deleting = self.ending.contains(&conv.cwd);
        let state = if conv.stopping || deleting {
            State::Stopped
        } else {
            State::Failed
        };
        conv.items.push(Item::Notice(format!(
            "Follow-up from Project chat. {}.\n{instruction}",
            state.label()
        )));
        if state == State::Stopped {
            self.follow_ups.stopped(id);
        }
        self.follow_ups.settle(id, state);
        true
    }

    /// The user took `draft` out of chat `task`'s queue.
    pub(crate) fn follow_up_removed(&mut self, task: &str, draft: &Draft) {
        if let Some((id, _)) = queued(draft) {
            self.follow_ups.hold(task);
            self.follow_ups.settle(&id, State::Removed);
        }
    }

    /// The user wrote in the open chat. What its agent does answers that
    /// once it has it: at once, or when it takes message `queued`.
    pub(crate) fn note_asked(&mut self, queued: Option<u64>) {
        let (conv, now) = (self.conv_mut(), Instant::now());
        match queued {
            Some(id) => {
                conv.asked_queued.insert(id, now);
            }
            None => conv.asked = Some(now),
        }
        let id = conv.session_id.clone();
        self.continuations.store.user_wrote(&id);
    }

    /// The caption over a follow-up in the worktree chat: who sent it, and
    /// where it is.
    pub(crate) fn follow_up_caption(&self, delivery_id: &str, p: &Palette) -> AnyElement {
        let state = self
            .follow_ups
            .get(delivery_id)
            .map_or(State::Delivered, |r| r.state);
        h_flex()
            .gap_1()
            .text_xs()
            .text_color(p.faint)
            .child(Icon::new(Lucide::CornerDownRight).xsmall())
            .child(format!("From Project chat · {}", state.label()))
            .into_any_element()
    }

    /// The card under a follow_up_worktree call (item `ix`): the task, the
    /// instruction as sent, where it is now, and a button that opens the
    /// chat.
    pub(crate) fn render_follow_up_card(
        &self,
        ix: usize,
        sent: Delivery,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = style::palette(cx);
        let record = self.follow_ups.get(&sent.delivery_id);
        // The chat may go on as a fork since.
        let id = record.map_or(&sent.task, |r| &r.task).clone();
        let live = self.workspace.is_saved(&id);
        let name = if sent.title.is_empty() {
            sent.branch.clone()
        } else {
            sent.title.clone()
        };
        // An old one may not be on record any more: then nothing is claimed.
        let state = record.map(|r| r.state);
        v_flex()
            .id(("follow-up-card", ix))
            .w_full()
            .gap_2()
            .py(px(10.))
            .pl(px(14.))
            .pr(px(10.))
            .rounded(style::RADIUS_LG)
            .bg(p.raised)
            .shadow(p.raised_shadow())
            .child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .text_color(p.faint)
                    .child(Icon::new(Lucide::CornerDownRight).small())
                    .child("Follow-up to a worktree chat")
                    .when_some(state, |d, s| d.child(format!("· {}", s.label()))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .text_sm()
                    .when_some(sent.issue, |d, n| {
                        d.child(div().flex_none().text_color(p.muted).child(format!("#{n}")))
                    })
                    .child(div().min_w_0().truncate().child(name)),
            )
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_sm()
                    .text_color(p.ink_2)
                    .child(sent.instruction),
            )
            .children(
                sent.continuation
                    .as_ref()
                    .and_then(|id| self.render_card_continuation(id, &p)),
            )
            .child(
                h_flex().child(
                    Button::new(("follow-up-open", ix))
                        .outline()
                        .small()
                        .icon(Lucide::FolderGit)
                        .label(if live {
                            "Open its worktree"
                        } else {
                            "Worktree removed"
                        })
                        .disabled(!live)
                        .when(live, |b| {
                            b.on_click(
                                cx.listener(move |this, _, _, cx| this.open_from_list(&id, cx)),
                            )
                        }),
                ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FollowUps, Instant, MAX_RECORDS, Miss, PathBuf, Record, State, Target, Task, pick, read,
        session,
    };

    fn task(id: &str, title: &str, branch: &str) -> Task {
        Task {
            id: id.into(),
            title: title.into(),
            issues: Task::legacy_issues(title, branch),
            explicit: false,
            branch: branch.into(),
            cwd: PathBuf::from("/w").join(branch),
        }
    }

    fn issue(n: u64) -> Target {
        Target {
            issue: Some(n),
            ..Target::default()
        }
    }

    #[test]
    fn a_target_names_one_task_or_none() {
        let tasks = [
            task("a", "Fix the login", "login-12"),
            task("b", "Speed up #13", "cache"),
            task("c", "Like #12, but for docs", "docs-14"),
            task("d", "One try", "twice-15"),
            task("e", "Another try", "again-15"),
            // The branch's name was taken.
            task("g", "Fix the cache (#17)", "cache-17-2"),
            task("h", "No number", "menu-18-3"),
            task("i", "Port #19 to #20", "port-20"),
        ];
        let old = [task("f", "Old", "old-16")];
        let by = |t: &Target| pick(t, &tasks, &old).map(|t| t.id.as_str());
        assert_eq!(by(&issue(13)), Ok("b"));
        // A title that mentions another issue leaves both unsure.
        assert_eq!(by(&issue(12)), Err(Miss::Several));
        assert_eq!(by(&issue(14)), Err(Miss::Several));
        assert_eq!(by(&issue(15)), Err(Miss::Several));
        assert_eq!(by(&issue(17)), Ok("g"));
        assert_eq!(tasks[5].issue(), Some(17));
        assert_eq!(by(&issue(2)), Err(Miss::Unknown));
        assert_eq!(by(&issue(18)), Err(Miss::Several));
        assert_eq!(by(&issue(3)), Err(Miss::Several));
        assert_eq!(by(&issue(19)), Err(Miss::Several));
        assert_eq!(by(&issue(20)), Err(Miss::Several));
        assert_eq!(by(&issue(16)), Err(Miss::Archived));
        assert_eq!(by(&issue(99)), Err(Miss::Unknown));
        let branch = |b: &str| Target {
            branch: Some(b.into()),
            ..Target::default()
        };
        assert_eq!(by(&branch("login-12")), Ok("a"));
        assert_eq!(by(&branch("login")), Err(Miss::Unknown));
        // Together, they all have to hold.
        let both = |id: &str, n| Target {
            task: Some(id.into()),
            ..issue(n)
        };
        assert_eq!(by(&both("c", 14)), Ok("c"));
        assert_eq!(by(&both("d", 15)), Ok("d"));
        assert_eq!(by(&both("d", 12)), Err(Miss::Unknown));
    }

    #[test]
    fn records_outlive_the_app_but_a_queue_does_not() {
        let dir = std::env::temp_dir().join(format!("follow-ups-{}", session::new_id()));
        let file = dir.join("f.json");
        let record = |id: &str| Record {
            id: id.into(),
            origin: "o".into(),
            project: "/p".into(),
            task: "t".into(),
            branch: "b".into(),
            issue: Some(1),
            state: State::Queued,
            created_at: 1,
            updated_at: 1,
            instruction: "private words".into(),
            asked: None,
        };
        let mut all = FollowUps::load_from(file.clone());
        for id in ["a", "b", "c"] {
            all.add(record(id));
        }
        all.settle("a", State::Delivered);
        // The first end stands.
        all.settle("a", State::Stopped);
        all.settle("b", State::Removed);
        assert!(!std::fs::read_to_string(&file).unwrap().contains("private"));

        let mut again = FollowUps::load_from(file.clone());
        let state = |f: &FollowUps, id: &str| f.get(id).unwrap().state;
        assert_eq!(state(&again, "a"), State::Delivered);
        assert_eq!(state(&again, "b"), State::Removed);
        assert_eq!(state(&again, "c"), State::Closed);
        assert_eq!(again.last_to("t").unwrap().id, "c");

        // A chat that is forked takes them along, and the user's stop.
        again.hold("t");
        again.forked("t", "t2");
        assert!(again.held("t2", None) && again.last_to("t").is_none());
        assert_eq!(read(&file).last().unwrap().task, "t2");
        // A stop noted already keeps its time.
        let asked = Some(Instant::now());
        again.stopped("c");
        assert!(!again.held("t2", asked));

        for n in 0..MAX_RECORDS {
            again.add(record(&n.to_string()));
        }
        assert_eq!(again.records.len(), MAX_RECORDS);
        assert_eq!(read(&file).len(), MAX_RECORDS);
        again.forget_task("t");
        assert!(again.records.iter().all(|r| r.state == State::Deleted));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
