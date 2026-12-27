//! What Project chat does after a task it handed off, on the app's side: it
//! registers the continuation, sees the task's request end, and sends
//! Project chat its message once that chat is free. The rules and the
//! records are [`agentex_core::continuation`]'s.
//!
//! Everything here follows an event: [`AgentEvent::Settled`] says a chat has
//! nothing left to run, and work in the background says when it ends.
//! Nothing is asked of the model or of GitHub meanwhile.
//!
//! A tool that hands work to a chat calls [`AgentexApp::check_plan`] before it
//! does anything, and [`AgentexApp::register_continuation`] once the request
//! is on its way: start_worktree with the new chat's first prompt,
//! follow_up_worktree with the message it queued.

use std::collections::HashSet;

use agentex_core::continuation::{
    self as core, Continuation, Continuations, Ended, New, Outcome, Plan, Request, State,
};

use super::*;
use crate::attention::{Status, turn_asks};
use crate::icons::Lucide;

pub(crate) struct ContinuationState {
    pub(crate) store: Continuations,
    /// Project chats being read from disk to go on.
    loading: HashSet<String>,
}

impl ContinuationState {
    pub(crate) fn open(dir: &std::path::Path) -> Self {
        Self {
            store: Continuations::open(dir),
            loading: HashSet::new(),
        }
    }
}

/// The task as the user knows it: its issue, else its branch.
fn task_name(c: &Continuation) -> String {
    c.issue
        .map_or_else(|| c.branch.clone(), |n| format!("#{n}"))
}

impl AgentexApp {
    /// Whether chat `token` may hand off work with `plan` after it; why not,
    /// for the model. `task`: the chat it goes to, if it exists.
    pub(crate) fn check_plan(
        &self,
        token: u64,
        plan: &Plan,
        task: Option<&str>,
    ) -> Result<(), String> {
        let conv = self.conversations.get(&token).ok_or("the chat is closed")?;
        let said = conv.items.iter().filter_map(|i| match i {
            Item::User { text, .. } => Some(text.as_ref()),
            _ => None,
        });
        if !core::said_by_user(&plan.authorization, said) {
            return Err(core::NOT_SAID.into());
        }
        self.continuations
            .store
            .check(&conv.session_id, task)
            .map_err(|e| format!("{e:#}"))
    }

    /// Registers what chat `token` does once `task` ends `request`; the id,
    /// or `None` when it couldn't be saved.
    pub(crate) fn register_continuation(
        &mut self,
        token: u64,
        plan: Plan,
        task: &str,
        (issue, branch): (Option<u64>, &str),
        request: Request,
    ) -> Option<String> {
        let conv = self.conversations.get(&token)?;
        let (_, project) = self.chat_project_for(&conv.cwd);
        let new = New {
            project,
            origin: conv.session_id.clone(),
            task: task.into(),
            issue,
            branch: branch.into(),
            plan,
            request,
        };
        match self.continuations.store.register(new) {
            Ok(id) => Some(id),
            Err(e) => {
                eprintln!("could not register the continuation: {e:#}");
                None
            }
        }
    }

    /// Chat `token` has nothing left to run. If it worked on a request
    /// something waits for, that may be its end; and it is free for what
    /// waits for it.
    pub(crate) fn chat_settled(&mut self, token: u64, outcome: Outcome, cx: &mut Context<Self>) {
        let Some(conv) = self.conversations.get(&token) else {
            return;
        };
        let id = conv.session_id.clone();
        if self.continuations.store.runs(&id) {
            match outcome {
                // The user just sent it something else to do first.
                Outcome::Finished if conv.turn_active() => {}
                // An error its turn didn't recover from, as the sidebar
                // shows it.
                Outcome::Finished if conv.turn_failed => {
                    self.task_ended(&id, Outcome::Failed, cx);
                }
                // A CI watch, say: its end starts another turn.
                Outcome::Finished
                    if conv.session.has_running_tasks() || conv.session.background_busy() =>
                {
                    self.watch_task_background(token, cx);
                }
                // It asks the user something: the answer goes on with it.
                Outcome::Finished if turn_asks(&conv.items) => {}
                outcome => self.task_ended(&id, outcome, cx),
            }
        }
        self.continue_chat(&id, cx);
    }

    fn task_ended(&mut self, task: &str, outcome: Outcome, cx: &mut Context<Self>) {
        let origins: Vec<String> = self
            .continuations
            .store
            .all()
            .iter()
            .filter(|c| c.task == task && c.pending())
            .map(|c| c.origin.clone())
            .collect();
        if self.continuations.store.settled(task, outcome) {
            for origin in origins {
                self.continue_chat(&origin, cx);
            }
            cx.notify();
        }
    }

    /// Once nothing of chat `token` runs in the background, has its session
    /// say again that it settled: a task that ends without a turn (one the
    /// user stopped) says nothing by itself. The answer comes after every
    /// event before it.
    fn watch_task_background(&mut self, token: u64, cx: &mut Context<Self>) {
        let Some(conv) = self.conversations.get_mut(&token) else {
            return;
        };
        let session = conv.session.clone();
        let mut tasks = session.tasks_changes();
        let mut background = session.background_changes();
        conv.background_watch = Some(cx.background_executor().spawn(async move {
            while session.has_running_tasks() || session.background_busy() {
                let changed = tokio::select! {
                    changed = tasks.changed() => changed,
                    changed = background.changed() => changed,
                };
                if changed.is_err() {
                    return;
                }
            }
            session.send(Command::RunPending);
        }));
    }

    /// A message left the queue of chat `token` unsent. One kept there while
    /// the user edited it holds back the end of a run that is over, so the
    /// session says again that it settled.
    pub(crate) fn queue_shrank(&self, token: u64) {
        let Some(conv) = self.conversations.get(&token) else {
            return;
        };
        let store = &self.continuations.store;
        if store.runs(&conv.session_id) || store.ready(&conv.session_id).is_some() {
            conv.session.send(Command::RunPending);
        }
    }

    /// Sends Project chat `origin` the oldest message ready for it, if it is
    /// free: it doesn't run, wait on a card, or wait for an answer.
    pub(crate) fn continue_chat(&mut self, origin: &str, cx: &mut Context<Self>) {
        let Some(id) = self.continuations.store.ready(origin).map(|c| c.id.clone()) else {
            return;
        };
        // Not `in_history`: the empty chat a window opens with takes the
        // project's place there, and says nothing about this one.
        let past = self.workspace.in_history(origin, &self.conv().cwd, None);
        if past || self.workspace.is_deleting(origin) {
            self.end_continuations(origin);
            return;
        }
        let Some(conv) = self.conversation(origin) else {
            self.load_chat_to_continue(origin, cx);
            return;
        };
        if conv.turn_active() || conv.stopping || conv.has_card() || turn_asks(&conv.items) {
            return;
        }
        let token = conv.token;
        // Saved as sent before it is: a crash in between must not send it
        // twice.
        let Some(c) = self.continuations.store.send(&id) else {
            return;
        };
        let pr = self
            .workspace
            .session(&c.task)
            .and_then(|m| self.task_branch(&m.cwd))
            .and_then(|t| self.notifications.prs().last_known(&t.repo, &t.branch))
            .map(|pr| pr.number);
        let text = c.message(pr);
        if let Some(conv) = self.conversations.get_mut(&token) {
            conv.items.push(Item::user(text.clone(), Vec::new()));
            conv.turn_started = Some(std::time::Instant::now());
            conv.rewind_menu = None;
            conv.running = true;
            conv.idle_seq = None;
            conv.session.send(Command::Prompt(text.into()));
        }
        if self.is_active(token) {
            self.sync_active_transcript();
        }
        self.refresh_sessions(cx);
        cx.notify();
    }

    /// Opens `origin` from disk in the background, as a chat left while it
    /// works, to go on.
    fn load_chat_to_continue(&mut self, origin: &str, cx: &mut Context<Self>) {
        if !self.continuations.loading.insert(origin.to_string()) {
            return;
        }
        let id = origin.to_string();
        let task = cx.background_executor().spawn(async move {
            let saved = Session::load(&id);
            (id, saved)
        });
        cx.spawn(async move |this, cx| {
            let (id, saved) = task.await;
            let _ = this.update(cx, |this, cx| {
                this.continuations.loading.remove(&id);
                // Cancelled, or the chat was opened meanwhile.
                if this.continuations.store.ready(&id).is_none() {
                    return;
                }
                if this.conversation(&id).is_none() {
                    match saved {
                        Ok(saved) => {
                            this.resume_saved(saved, cx);
                        }
                        Err(e) => {
                            eprintln!("could not open the chat to continue: {e:#}");
                            this.end_continuations(&id);
                            return;
                        }
                    }
                }
                this.continue_chat(&id, cx);
                this.reclaim_idle_conversations(cx);
            });
        })
        .detach();
    }

    /// After the first read of the saved chats: what was ready when agentex
    /// closed goes on.
    pub(crate) fn continue_after_launch(&mut self, cx: &mut Context<Self>) {
        let origins: HashSet<String> = self
            .continuations
            .store
            .all()
            .iter()
            .filter(|c| c.state == State::Ready)
            .map(|c| c.origin.clone())
            .collect();
        for origin in origins {
            self.continue_chat(&origin, cx);
        }
    }

    /// Chat `id` is gone (deleted, cleared or forked): nothing waits for it
    /// or goes on in it.
    pub(crate) fn end_continuations(&mut self, id: &str) {
        let gone = |c: &Continuation| c.origin == id || c.task == id;
        self.continuations.store.end_where(Ended::ChatGone, gone);
    }

    /// Chat `token` went back to before a prompt: what it handed off after
    /// it, or was asked, no longer holds.
    pub(crate) fn end_rewound_continuations(&mut self, token: u64, cx: &mut Context<Self>) {
        let Some(conv) = self.conversations.get(&token) else {
            return;
        };
        let handed_off = |id: &str| {
            conv.items.iter().any(
                |i| matches!(i, Item::Tool { output: Some((text, _)), .. } if text.contains(id)),
            )
        };
        let gone = |c: &Continuation| {
            c.task == conv.session_id || (c.origin == conv.session_id && !handed_off(&c.id))
        };
        if self.continuations.store.end_where(Ended::ChatGone, gone) {
            cx.notify();
        }
    }

    /// The user stopped the open chat: it doesn't go on by itself either.
    pub(crate) fn stop_continuations(&mut self) {
        let id = self.conv().session_id.clone();
        self.continuations
            .store
            .end_where(Ended::ChatStopped, |c| c.origin == id);
    }

    /// Where a continuation stands, in a few words.
    pub(crate) fn continuation_status(&self, c: &Continuation) -> String {
        let task = task_name(c);
        match c.state {
            State::Waiting(Request::Queued(_)) => format!("Waits for {task} to take the request"),
            State::Waiting(Request::Running) => match self.status(&c.task) {
                Some(Status::Question | Status::Plan) => {
                    format!("Waits for your answer in {task}")
                }
                Some(Status::Working) => format!("After {task}"),
                _ if self.conversation(&c.task).is_some_and(|c| {
                    c.session.has_running_tasks() || c.session.background_busy()
                }) =>
                {
                    format!("After {task}'s background work")
                }
                _ => format!("After {task}"),
            },
            State::Ready => match self.conversation(&c.origin) {
                Some(conv) if !conv.running && turn_asks(&conv.items) => {
                    format!("{task} is done; waits for your answer in Project chat")
                }
                _ => format!("{task} is done; next in Project chat"),
            },
            State::Sent => format!("Continued after {task}"),
            State::Ended(why) => format!("Won't continue: {}", why.describe()),
        }
    }

    /// Over the composer: what Project chat still does after its tasks, in
    /// that chat and in each task's.
    pub(crate) fn render_continuations(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = self.conv().session_id.as_str();
        let p = style::palette(cx);
        let rows: Vec<AnyElement> = self
            .continuations
            .store
            .all()
            .iter()
            .filter(|c| c.pending() && (c.origin == id || c.task == id))
            .map(|c| {
                let id = c.id.clone();
                h_flex()
                    .flex_none()
                    .gap_2()
                    .child(
                        div()
                            .flex_none()
                            .text_color(p.muted)
                            .child(self.continuation_status(c)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(c.plan.then.clone()),
                    )
                    .child(
                        Button::new(SharedString::from(format!("cancel-{id}")))
                            .small()
                            .ghost()
                            .label("Cancel")
                            .tooltip("Project chat won't go on by itself; the task keeps working")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.continuations.store.cancel(&id);
                                cx.notify();
                            })),
                    )
                    .into_any_element()
            })
            .collect();
        (!rows.is_empty()).then(|| {
            v_flex()
                .id("continuations")
                .debug_selector(|| "continuations".into())
                .min_h(crate::composer_stack::LEAST_ROW)
                .max_h(px(120.))
                .overflow_y_scroll()
                .gap_1()
                .text_sm()
                .children(rows)
                .into_any_element()
        })
    }

    /// The card's lines about what comes after its task: what it is, the
    /// user's words it rests on, and where it stands.
    pub(crate) fn render_card_continuation(
        &self,
        id: &str,
        p: &style::Palette,
    ) -> Option<AnyElement> {
        let c = self.continuations.store.get(id)?;
        // One line each, whatever they say: the card's height is measured
        // once.
        let line = |text: String| div().w_full().min_w_0().truncate().child(text);
        Some(
            v_flex()
                .w_full()
                .min_w_0()
                .gap_0p5()
                .text_xs()
                .text_color(p.muted)
                .child(line(format!("Then: {}", c.plan.then)))
                .child(line(format!("You asked: “{}”", c.plan.authorization)))
                .child(line(self.continuation_status(c)).text_color(p.faint))
                .into_any_element(),
        )
    }
}

/// A continuation's message in the transcript: agentex sent it, so it
/// doesn't look like something the user wrote.
pub(crate) fn render_message(task: String, then: String, p: &style::Palette) -> AnyElement {
    h_flex()
        .w_full()
        .min_w_0()
        .items_start()
        .gap_2()
        .text_sm()
        .text_color(p.muted)
        .child(Icon::new(Lucide::CornerDownRight).small())
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(format!("{task} is done, so agentex resumed this chat"))
                .child(div().text_color(p.ink_2).child(then)),
        )
        .into_any_element()
}
