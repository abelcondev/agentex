//! The local chat's follow_up_worktree tool, in the real window, on
//! repositories and sessions made for the test. The last test runs both
//! chats' agents against a scripted model.
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use agentex_core::follow_up_worktree::{self as follow, Delivery, Request, State, Target};
use agentex_core::{Agent, AgentEvent, Command, SessionHandle, session};
use gpui_kit::{TestAppContext, VisualTestContext};
use tokio::sync::oneshot;

use super::Fixture;
use super::project_activity::{Project, permission};
use crate::Item;
use crate::attention::parse_prs;
use crate::worktree::fixtures::git;

type Answer = oneshot::Receiver<Result<Delivery, String>>;

fn issue(n: u64) -> Target {
    Target {
        issue: Some(n),
        ..Target::default()
    }
}

fn chat(id: &str) -> Target {
    Target {
        task: Some(id.into()),
        ..Target::default()
    }
}

/// A runtime that only runs when a test drives it: the chats on it stay as
/// they are until then.
pub(super) fn frozen() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

impl Fixture {
    /// The user writes in chat `token`.
    fn says(&self, token: u64, cx: &mut VisualTestContext) {
        std::thread::sleep(Duration::from_millis(2));
        self.app.update(cx, |app, _| {
            app.conversations.get_mut(&token).unwrap().asked = Some(std::time::Instant::now());
        });
    }

    fn call(
        &self,
        token: u64,
        target: Target,
        instruction: &str,
        cx: &mut VisualTestContext,
    ) -> Answer {
        let (reply, rx) = oneshot::channel();
        let request = Request {
            target,
            instruction: instruction.into(),
            then: None,
        };
        self.app.update(cx, |app, cx| {
            let ev = AgentEvent::FollowUpWorktree {
                id: "call".into(),
                request,
                reply,
            };
            app.dispatch(token, ev, cx)
        });
        rx
    }

    fn send(
        &self,
        token: u64,
        target: Target,
        instruction: &str,
        cx: &mut VisualTestContext,
    ) -> Result<Delivery, String> {
        let mut rx = self.call(token, target, instruction, cx);
        self.wait("an answer", cx, |_, _| !rx.is_empty());
        rx.try_recv().unwrap()
    }

    fn wait(
        &self,
        what: &str,
        cx: &mut VisualTestContext,
        mut until: impl FnMut(&crate::AgentexApp, &gpui_kit::App) -> bool,
    ) {
        for _ in 0..1000 {
            cx.run_until_parked();
            if self.app.read_with(cx, |app, cx| until(app, cx)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out waiting for {what}");
    }

    /// Chat `id` works, on a session that does nothing until `rt` runs.
    pub(super) fn busy(
        &self,
        id: &str,
        rt: &tokio::runtime::Runtime,
        cx: &mut VisualTestContext,
    ) -> (u64, tokio::sync::mpsc::UnboundedReceiver<AgentEvent>) {
        let token = self.turn(id, cx);
        let events = self.app.update(cx, |app, _| {
            let conv = app.conv_mut();
            let agent = Agent::new(conv.provider.clone(), conv.cwd.clone());
            let (session, events) = SessionHandle::spawn(rt.handle(), agent);
            conv.session = session;
            events
        });
        (token, events)
    }

    fn state(&self, delivery: &str, cx: &mut VisualTestContext) -> State {
        self.app
            .read_with(cx, |app, _| app.follow_ups.get(delivery).unwrap().state)
    }

    /// The texts waiting in chat `token`'s queue.
    fn queue(&self, token: u64, cx: &mut VisualTestContext) -> Vec<String> {
        self.app.read_with(cx, |app, _| {
            let pending = app.conversations[&token].session.pending();
            pending.into_iter().map(|p| p.prompt.text).collect()
        })
    }

    /// The project's local chat, opened and working, as one that calls a
    /// tool is; the others are parked.
    fn local(&self, p: &Project, cx: &mut VisualTestContext) -> u64 {
        let token = self.turn(&p.local, cx);
        self.says(token, cx);
        token
    }
}

#[gpui_kit::test]
fn follow_ups_use_the_recorded_issue_even_after_a_rename(cx: &mut TestAppContext) {
    use crate::worktree::{IssueKey, TaskSource, path_key};

    let (t, cx) = Fixture::open(cx);
    let a = Project::new(
        &t.home,
        &["renamed-99", "other-13-2", "legacy-12", "notes-14"],
    );
    let project = path_key(&a.main);
    for (index, number, title) in [(0, 12, "Depends on #13"), (1, 13, "See #12")] {
        let mut saved = session::Session::load(&a.tasks[index]).unwrap();
        TaskSource::Issue(IssueKey {
            project: project.clone(),
            number,
        })
        .record(&saved.cwd)
        .unwrap();
        saved.title = title.into();
        saved.custom_title = Some(title.into());
        saved.save().unwrap();
    }
    TaskSource::Prompt
        .record(&session::Session::load(&a.tasks[3]).unwrap().cwd)
        .unwrap();
    t.list(&[&a], cx);
    let rt = frozen();
    let (first, _first_events) = t.busy(&a.tasks[0], &rt, cx);
    let (second, _second_events) = t.busy(&a.tasks[1], &rt, cx);
    let local = t.local(&a, cx);
    for n in [99, 2, 14] {
        assert!(t.send(local, issue(n), "Wrong branch suffix", cx).is_err());
    }
    let mismatch = Target {
        issue: Some(13),
        ..chat(&a.tasks[0])
    };
    assert!(t.send(local, mismatch, "Wrong task", cx).is_err());
    for (number, token, id) in [(12, first, &a.tasks[0]), (13, second, &a.tasks[1])] {
        let sent = t.send(local, issue(number), "Update tests", cx).unwrap();
        assert_eq!((&sent.task, sent.issue), (id, Some(number)));
        assert_eq!(
            t.queue(token, cx),
            [follow::message(&sent.delivery_id, "Update tests")]
        );
    }
}

#[gpui_kit::test]
fn a_busy_chat_queues_it_and_what_it_waits_on_stays(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12", "cache-13"]);
    t.list(&[&a], cx);
    let rt = frozen();
    let (task, _events) = t.busy(&a.tasks[0], &rt, cx);
    let (ask, mut answer) = permission("bash");
    t.app.update(cx, |app, cx| app.dispatch(task, ask, cx));
    let local = t.local(&a, cx);

    let sent = t.send(local, issue(12), "Merge main", cx).unwrap();
    assert!(sent.busy && !sent.duplicate);
    assert_eq!((sent.state, sent.issue), (State::Queued, Some(12)));
    assert_eq!(
        (&sent.task, sent.branch.as_str()),
        (&a.tasks[0], "login-12")
    );
    assert_eq!(sent.waiting_on.as_deref(), Some("Permission to use bash"));
    // Only the instruction, attributed, behind the turn.
    let text = follow::message(&sent.delivery_id, "Merge main");
    assert_eq!(t.queue(task, cx), [text.as_str()]);
    // The permission still waits for the user.
    assert!(answer.try_recv().is_err());
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.conversations[&task].pending.len(), 1);
        assert_eq!(app.conv().token, local, "the local chat stays open");
    });

    // Sent again, by a retry or in the user's next message: still one.
    for _ in 0..2 {
        let again = t.send(local, chat(&a.tasks[0]), "Merge main", cx).unwrap();
        assert!(again.duplicate);
        assert_eq!(again.delivery_id, sent.delivery_id);
        t.says(local, cx);
    }
    assert_eq!(t.queue(task, cx).len(), 1);
    let status = t.ask(local, cx);
    let line = format!(
        "last follow-up {}: Queued; task {}",
        sent.delivery_id, sent.task
    );
    assert!(status.contains(&line), "{status}");

    // Its queue shows whose it is, drawn, and the agent takes it.
    t.go(&a.tasks[0], cx);
    t.app.update(cx, |app, cx| {
        let id = app.conv().pending_attachments[0].0;
        let ev = AgentEvent::FollowupSent {
            reply_language: None,
            id,
            text: text.clone(),
            guided: false,
        };
        app.dispatch(task, ev, cx);
        assert!(app.conv().pending_attachments.is_empty());
        assert!(matches!(app.conv().items.last(), Some(Item::User { text: t, .. }) if *t == text));
    });
    t.draw(cx);
    assert_eq!(t.state(&sent.delivery_id, cx), State::Delivered);

    // A retry for the same message finds it; a new request is a new one.
    let (local, _held) = t.busy(&a.local, &rt, cx);
    t.says(local, cx);
    let b = t.send(local, issue(12), "Merge main", cx).unwrap();
    assert!(!b.duplicate && b.delivery_id != sent.delivery_id);
}

#[gpui_kit::test]
fn a_stop_or_a_removal_ends_that_request(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12", "cache-13"]);
    t.list(&[&a], cx);
    let rt = frozen();
    let (task, mut events) = t.busy(&a.tasks[0], &rt, cx);
    let (other, _other_events) = t.busy(&a.tasks[1], &rt, cx);
    let local = t.local(&a, cx);
    let sent = t.send(local, issue(12), "Merge main", cx).unwrap();

    t.go(&a.tasks[0], cx);
    t.app.update(cx, |app, cx| app.stop(cx));
    let refused = |r: Result<Delivery, String>| {
        let e = r.unwrap_err();
        assert!(e.contains("the user stopped that chat"), "{e}");
    };
    // While it stops, and after.
    refused(t.send(local, issue(12), "Merge main", cx));
    let batch = rt.block_on(async {
        let mut batch = Vec::new();
        loop {
            let ev = events.recv().await.unwrap();
            let done = matches!(ev, AgentEvent::CancelConfirmed);
            batch.push(ev);
            if done {
                return batch;
            }
        }
    });
    t.app.update(cx, |app, cx| {
        app.dispatch(task, AgentEvent::TurnEnded, cx);
        app.dispatch_batch(task, batch, cx);
        let conv = app.conv();
        // Said, not offered as a message of the user's.
        assert!(conv.recovered.is_empty() && conv.pending_attachments.is_empty());
        assert!(conv.items.iter().any(
            |i| matches!(i, Item::Notice(n) if n.contains("stopped") && n.contains("Merge main"))
        ));
    });
    assert_eq!(t.state(&sent.delivery_id, cx), State::Stopped);
    refused(t.send(local, issue(12), "Merge main", cx));
    refused(t.send(local, issue(12), "Merge main, please", cx));

    // Taken out of the other's queue: the same.
    let sent = t.send(local, issue(13), "Merge main", cx).unwrap();
    t.go(&a.tasks[1], cx);
    t.app.update(cx, |app, cx| {
        let id = app.conv().pending_attachments[0].0;
        app.remove_queued(id, cx);
    });
    assert_eq!(t.state(&sent.delivery_id, cx), State::Removed);
    assert!(t.queue(other, cx).is_empty());
    refused(t.send(local, issue(13), "Merge main", cx));

    // The user asks again: their newer word counts.
    t.says(local, cx);
    let again = t.send(local, issue(13), "Merge main", cx).unwrap();
    assert!(!again.duplicate);
    assert_eq!(t.queue(other, cx).len(), 1);
    // Deleting the chat takes its queue.
    t.app
        .update(cx, |app, cx| app.remove_session(&a.tasks[1], None, cx));
    assert_eq!(t.state(&again.delivery_id, cx), State::Deleted);
}

#[gpui_kit::test]
fn only_a_newer_word_in_the_project_chat_undoes_a_stop(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12"]);
    t.list(&[&a], cx);
    let rt = frozen();
    let (task, _events) = t.busy(&a.tasks[0], &rt, cx);
    let (local, _local_events) = t.busy(&a.local, &rt, cx);
    t.says(local, cx);
    let submit = |text: &str, cx: &mut VisualTestContext| {
        t.write(text, cx);
        t.app
            .update_in(cx, |app, window, cx| app.submit(window, cx));
    };
    let refused = |cx: &mut VisualTestContext| {
        let e = t.send(local, issue(12), "Merge main", cx).unwrap_err();
        assert!(e.contains("the user stopped that chat"), "{e}");
    };
    // The agent of `token` takes the last message the user queued there.
    let takes = |token: u64, cx: &mut VisualTestContext| {
        t.app.update(cx, |app, cx| {
            let p = app.conversations[&token].session.pending();
            let p = p.last().unwrap();
            let ev = AgentEvent::FollowupSent {
                reply_language: None,
                id: p.id,
                text: p.prompt.text.clone(),
                guided: true,
            };
            app.dispatch(token, ev, cx);
        });
    };

    t.send(local, issue(12), "Merge main", cx).unwrap();
    t.go(&a.tasks[0], cx);
    t.app.update(cx, |app, cx| {
        let id = app.conv().pending_attachments[0].0;
        app.remove_queued(id, cx);
    });
    refused(cx);
    // What they write to the task instead doesn't bring it back.
    submit("Do something else", cx);
    takes(task, cx);
    refused(cx);

    // Nor does a message Project chat's agent hasn't got yet: it is still
    // on the request from before the stop.
    t.go(&a.local, cx);
    submit("Send it after all", cx);
    refused(cx);
    takes(local, cx);
    let sent = t.send(local, issue(12), "Merge main", cx).unwrap();
    assert!(!sent.duplicate);

    // Delivered, then stopped.
    t.app.update(cx, |app, cx| {
        let ev = AgentEvent::FollowupSent {
            reply_language: None,
            id: app.conversations[&task].pending_attachments[0].0,
            text: follow::message(&sent.delivery_id, "Merge main"),
            guided: false,
        };
        app.dispatch(task, ev, cx);
    });
    let again = t.send(local, issue(12), "Merge main", cx).unwrap();
    assert!(again.duplicate, "one request, one delivery");
    t.app.update(cx, |app, _| {
        app.follow_ups.hold(&a.tasks[0]);
    });
    refused(cx);
    // A yes on a card isn't enough: only their own message is.
    let (reply, _answers) = oneshot::channel();
    let ev = AgentEvent::Question {
        id: "ask".into(),
        questions: vec![agentex_core::ask::Question {
            question: "Send it to #12 anyway?".into(),
            header: "Send".into(),
            options: vec![agentex_core::ask::Choice {
                label: "Yes".into(),
                description: String::new(),
            }],
            multi_select: false,
        }],
        reply,
    };
    t.app.update(cx, |app, cx| {
        app.dispatch(local, ev, cx);
        let card = app.conv_mut().questions.as_mut().unwrap();
        card.picked[0].push(0);
    });
    t.draw(cx);
    t.app
        .update_in(cx, |app, window, cx| app.answer_questions(true, window, cx));
    refused(cx);
    submit("Send it again", cx);
    takes(local, cx);
    let last = t.send(local, issue(12), "Merge main", cx).unwrap();
    assert!(!last.duplicate && last.delivery_id != sent.delivery_id);
}

#[gpui_kit::test]
fn a_message_edited_or_sent_since_the_stop_asks_again(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12"]);
    t.list(&[&a], cx);
    let rt = frozen();
    let (task, _events) = t.busy(&a.tasks[0], &rt, cx);
    let (local, _local_events) = t.busy(&a.local, &rt, cx);
    t.says(local, cx);
    let refused = |cx: &mut VisualTestContext| {
        let e = t.send(local, issue(12), "Merge main", cx).unwrap_err();
        assert!(e.contains("the user stopped that chat"), "{e}");
    };
    let hold = |cx: &mut VisualTestContext| {
        t.app.update(cx, |app, _| app.follow_ups.hold(&a.tasks[0]));
        std::thread::sleep(Duration::from_millis(2));
    };

    // Asked again while the task still stops: the stop is from before.
    let sent = t.send(local, issue(12), "Merge main", cx).unwrap();
    t.go(&a.tasks[0], cx);
    t.app.update(cx, |app, cx| app.stop(cx));
    t.says(local, cx);
    refused(cx);
    t.app.update(cx, |app, cx| {
        let session = app.conversations[&task].session.clone();
        let dropped = session.pending();
        session.remove_pending(dropped[0].id);
        app.dispatch(task, AgentEvent::FollowupsDropped(dropped), cx);
        app.conversations.get_mut(&task).unwrap().stopping = false;
    });
    assert_eq!(t.state(&sent.delivery_id, cx), State::Stopped);
    let sent = t.send(local, issue(12), "Merge main", cx).unwrap();

    // A hook blocks it as its turn starts: not delivered, and not a
    // duplicate when it is sent again.
    t.app.update(cx, |app, cx| {
        let p = app.conversations[&task].session.pending().remove(0);
        app.conversations[&task].session.remove_pending(p.id);
        let text = p.prompt.text;
        let taken = AgentEvent::FollowupSent {
            reply_language: None,
            id: p.id,
            text: text.clone(),
            guided: false,
        };
        app.dispatch(task, taken, cx);
        app.dispatch(
            task,
            AgentEvent::FollowupUnfinished {
                text,
                why: agentex_core::Unfinished::Blocked,
            },
            cx,
        );
    });
    assert_eq!(t.state(&sent.delivery_id, cx), State::Blocked);

    // Cut off after it began to answer, it was delivered: the chat has it.
    // Not if the request started over, and that failed.
    let turn = |answer: Vec<AgentEvent>, cx: &mut VisualTestContext| {
        let sent = t.send(local, issue(12), "Merge main", cx).unwrap();
        assert!(!sent.duplicate);
        t.app.update(cx, |app, cx| {
            let p = app.conversations[&task].session.pending().remove(0);
            app.conversations[&task].session.remove_pending(p.id);
            let text = p.prompt.text;
            let taken = AgentEvent::FollowupSent {
                reply_language: None,
                id: p.id,
                text: text.clone(),
                guided: false,
            };
            let failed = AgentEvent::FollowupUnfinished {
                text,
                why: agentex_core::Unfinished::Failed,
            };
            for ev in std::iter::once(taken).chain(answer).chain([failed]) {
                app.dispatch(task, ev, cx);
            }
        });
        t.state(&sent.delivery_id, cx)
    };
    let some = || AgentEvent::TextDelta("Merging".into());
    let retry = AgentEvent::Retrying {
        attempt: 1,
        max: 1,
        delay: Duration::ZERO,
        reason: "cut".into(),
    };
    assert_eq!(turn(vec![], cx), State::Unanswered);
    assert_eq!(turn(vec![some(), retry], cx), State::Unanswered);
    let answered = vec![
        some(),
        // The user's own word joins that turn.
        AgentEvent::FollowupSent {
            reply_language: None,
            id: 999,
            text: "Use tabs".into(),
            guided: true,
        },
    ];
    assert_eq!(turn(answered, cx), State::Delivered);
    // Project chat forked is the same user's request.
    t.app.update(cx, |app, _| {
        let conv = app.conversations.get_mut(&local).unwrap();
        conv.session_id = "forked".into();
    });
    let again = t.send(local, issue(12), "Merge main", cx).unwrap();
    assert!(again.duplicate);
    t.app.update(cx, |app, _| {
        let conv = app.conversations.get_mut(&local).unwrap();
        conv.session_id = a.local.clone();
    });

    // By editing a message that waited since before the stop.
    t.go(&a.local, cx);
    t.write("How is #13?", cx);
    t.app
        .update_in(cx, |app, window, cx| app.submit(window, cx));
    hold(cx);
    refused(cx);
    // Another waits behind it, which the edit makes the older one.
    t.write("And #14?", cx);
    t.app
        .update_in(cx, |app, window, cx| app.submit(window, cx));
    let [first, second] = t.app.read_with(cx, |app, _| {
        let queue = &app.conv().pending_attachments;
        [queue[0].0, queue[1].0]
    });
    std::thread::sleep(Duration::from_millis(2));
    t.app.update_in(cx, |app, window, cx| {
        app.edit_queued(first, window, cx);
        app.follow_ups.hold(&a.tasks[0]);
        std::thread::sleep(Duration::from_millis(2));
        app.save_queued(cx);
        for id in [first, second] {
            let ev = AgentEvent::FollowupSent {
                reply_language: None,
                id,
                text: "Send it to #12 again".into(),
                guided: true,
            };
            app.dispatch(local, ev, cx);
        }
    });
    let again = t.send(local, issue(12), "Merge main", cx).unwrap();
    assert!(!again.duplicate);
}

#[gpui_kit::test]
fn a_failed_turn_gives_it_back_and_it_can_be_sent_again(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12"]);
    t.list(&[&a], cx);
    let rt = frozen();
    let (task, _events) = t.busy(&a.tasks[0], &rt, cx);
    let local = t.local(&a, cx);
    let sent = t.send(local, issue(12), "Merge main", cx).unwrap();
    t.app.update(cx, |app, cx| {
        let session = app.conversations[&task].session.clone();
        let dropped = session.pending();
        session.remove_pending(dropped[0].id);
        app.dispatch(task, AgentEvent::FollowupsDropped(dropped), cx);
    });
    assert_eq!(t.state(&sent.delivery_id, cx), State::Failed);
    let again = t.send(local, issue(12), "Merge main", cx).unwrap();
    assert!(!again.duplicate && again.delivery_id != sent.delivery_id);
}

#[gpui_kit::test]
fn only_a_live_task_of_the_same_project_is_a_target(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12", "again-12", "cache-13", "docs-14"]);
    let b = Project::new(&t.home, &["secret-99"]);
    // An older chat of a worktree is in History.
    let old = {
        let docs = session::Session::load(&a.tasks[3]).unwrap();
        let mut old = session::Session::load(&Fixture::save(docs.cwd)).unwrap();
        old.updated_at = 1;
        old.save().unwrap();
        old.id
    };
    t.list(&[&a, &b], cx);
    let rt = frozen();
    let (worktree, _events) = t.busy(&a.tasks[2], &rt, cx);
    let local = t.local(&a, cx);
    let mut refused = |token, target: Target, why: &str| {
        let before = t.app.read_with(cx, |app, _| app.conversations.len());
        let e = t.send(token, target, "Go", cx).unwrap_err();
        assert!(e.contains(why), "{why}: {e}");
        assert!(!e.contains("secret"), "{e}");
        let after = t.app.read_with(cx, |app, _| app.conversations.len());
        assert_eq!(before, after, "nothing was opened");
    };
    refused(local, issue(77), "no task of this project fits issue #77");
    refused(local, chat("nope"), "no task of this project fits");
    refused(local, issue(12), "doesn't tell this project's tasks apart");
    refused(local, chat(&old), "archived in History");
    refused(local, chat(&b.tasks[0]), "belongs to another project");
    refused(local, issue(99), "no task of this project");
    // The local chat itself is no task, and a worktree's can't ask.
    refused(local, chat(&a.local), "no task of this project");
    refused(worktree, issue(13), "only runs in Project chat");
    // The error is enough to choose the right one.
    let e = t.send(local, issue(12), "Go", cx).unwrap_err();
    for id in &a.tasks {
        assert!(e.contains(id.as_str()), "{e}");
    }

    // Being deleted.
    let cwd = session::Session::load(&a.tasks[2]).unwrap().cwd;
    t.app.update(cx, |app, _| app.ending.insert(cwd));
    let e = t.send(local, issue(13), "Go", cx).unwrap_err();
    assert!(e.contains("being deleted"), "{e}");

    // Its provider is gone: not moved to another model.
    let mut saved = session::Session::load(&a.tasks[0]).unwrap();
    saved.provider = "gone".into();
    saved.save().unwrap();
    let e = t.send(local, chat(&a.tasks[0]), "Go", cx).unwrap_err();
    assert!(e.contains("isn't set up any more"), "{e}");
    assert!(
        t.app
            .read_with(cx, |app, _| app.parked(&a.tasks[0]).is_none())
    );
}

#[gpui_kit::test]
fn a_call_stopped_before_its_chat_opens_sends_nothing(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12"]);
    t.list(&[&a], cx);
    let local = t.local(&a, cx);
    drop(t.call(local, issue(12), "Merge main", cx));
    for _ in 0..20 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
    t.app.read_with(cx, |app, _| {
        assert!(app.parked(&a.tasks[0]).is_none());
        assert!(app.follow_ups.last_to(&a.tasks[0]).is_none());
    });
}

#[gpui_kit::test]
fn stopping_the_project_chat_stops_a_call_that_outlives_its_turn(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12"]);
    t.list(&[&a], cx);
    let rt = frozen();
    let (local, _events) = t.busy(&a.local, &rt, cx);
    // An engine's call, whose reply stays open: while the turn stops, once
    // it has, and even if the bridge delivers the request after both.
    for confirmed in [false, true] {
        t.says(local, cx);
        let mut rx = t.call(local, issue(12), "Merge main", cx);
        t.app.update(cx, |app, cx| {
            assert!(app.parked(&a.tasks[0]).is_none());
            app.stop(cx);
            app.conv_mut().stopping = !confirmed;
        });
        let late = t.send(local, issue(12), "Merge main", cx).unwrap_err();
        assert!(late.contains("the user stopped Project chat"), "{late}");
        t.wait("an answer", cx, |_, _| !rx.is_empty());
        let e = rx.try_recv().unwrap().unwrap_err();
        assert!(e.contains("the user stopped Project chat"), "{e}");
        t.app.update(cx, |app, cx| {
            if confirmed {
                app.dispatch(local, AgentEvent::TurnEnded, cx);
            }
            assert!(app.parked(&a.tasks[0]).is_none());
            assert!(app.follow_ups.last_to(&a.tasks[0]).is_none());
            app.conv_mut().stopping = false;
            app.conv_mut().running = true;
        });
    }
    t.app
        .update(cx, |app, cx| app.dispatch(local, AgentEvent::TurnEnded, cx));
    let after = t.send(local, issue(12), "Merge main", cx).unwrap_err();
    assert!(after.contains("the user stopped Project chat"), "{after}");
    t.app.read_with(cx, |app, _| {
        assert!(app.parked(&a.tasks[0]).is_none());
        assert!(app.follow_ups.last_to(&a.tasks[0]).is_none());
    });
}

#[gpui_kit::test]
fn it_waits_while_main_is_merged_into_the_branch(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12"]);
    t.list(&[&a], cx);
    t.go(&a.tasks[0], cx);
    let rt = frozen();
    let (task, _events) = t.busy(&a.tasks[0], &rt, cx);
    let cwd = session::Session::load(&a.tasks[0]).unwrap().cwd;
    let key = crate::worktree::path_key(&cwd);
    let local = t.local(&a, cx);
    t.app.update(cx, |app, cx| {
        app.dispatch(task, AgentEvent::TurnEnded, cx);
        app.main_sync.set_updating(&key, true);
    });
    let sent = t.send(local, issue(12), "Go", cx).unwrap();
    assert!(sent.busy);
    // Held: a drive of the session's loop takes nothing.
    let session = t
        .app
        .read_with(cx, |app, _| app.conversations[&task].session.clone());
    let drive = || {
        rt.block_on(async {
            session.send(Command::RunPending);
            tokio::time::sleep(Duration::from_millis(30)).await;
        })
    };
    drive();
    assert_eq!(session.pending().len(), 1);
    t.app.update(cx, |app, _| {
        app.main_sync.set_updating(&key, false);
        app.release_follow_ups(&key);
    });
    drive();
    assert!(session.pending().is_empty());
}

/// A model that answers each request with the next step for its chat, told
/// apart by what the conversation says. Its URL.
pub(super) fn model(mut steps: impl FnMut(&str) -> serde_json::Value + Send + 'static) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let (mut data, mut buf) = (Vec::new(), [0u8; 65536]);
            let body = loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break None;
                }
                data.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&data);
                let Some((head, _)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                let length: usize = head
                    .lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.trim().parse().ok())
                    .unwrap_or(0);
                let start = head.len() + 4;
                if data.len() >= start + length {
                    break Some(String::from_utf8_lossy(&data[start..]).into_owned());
                }
            };
            let Some(body) = body else { continue };
            let delta = steps(&body);
            let reason = match delta["tool_calls"].is_null() {
                true => "stop",
                false => "tool_calls",
            };
            let chunk = serde_json::json!({
                "choices": [{ "index": 0, "delta": delta, "finish_reason": reason }]
            });
            let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                sse.len()
            );
        }
    });
    url
}

pub(super) fn call(name: &str, input: serde_json::Value) -> serde_json::Value {
    serde_json::json!({ "tool_calls": [{ "index": 0, "id": format!("call-{name}"),
        "type": "function",
        "function": { "name": name, "arguments": input.to_string() } }] })
}

pub(super) fn commit(dir: &Path, text: &str, message: &str) {
    std::fs::write(dir.join("notes.txt"), text).unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", message]);
}

const FIX: &str = "Merge main and keep both lines of notes.txt.";

/// The issue's case: the task's pull request conflicts with main, the user
/// asks for it in the local chat, and the task's own chat, closed until
/// then, resolves it where it works.
#[gpui_kit::test]
fn a_pull_request_conflict_is_resolved_by_the_tasks_own_chat(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let a = Project::new(&t.home, &["login-12"]);
    let mut task = session::Session::load(&a.tasks[0]).unwrap();
    // Not the provider of the config file the tests share, which has no URL.
    task.provider = "scripted".into();
    task.model = "task-model".into();
    task.effort = Some("high".into());
    task.save().unwrap();
    // Both sides add the file: it conflicts.
    commit(&task.cwd, "ours\n", "task");
    commit(&a.main, "theirs\n", "main moved");
    let merged = std::process::Command::new("git")
        .args(["merge-tree", "--write-tree", "main", "login-12"])
        .current_dir(&a.main)
        .output()
        .unwrap();
    assert!(!merged.status.success(), "it conflicts");

    let (seen, requests) = std::sync::mpsc::channel::<serde_json::Value>();
    let url = model(move |body| {
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        let messages = v["messages"].as_array().unwrap();
        let done = messages.last().unwrap()["role"] == "tool";
        let _ = seen.send(v.clone());
        match (v["model"] == "task-model", done) {
            (false, false) => call(
                follow::TOOL,
                serde_json::json!({ "issue": 12, "instruction": FIX }),
            ),
            (false, true) => serde_json::json!({ "content": "Sent to #12." }),
            (true, false) => call(
                "bash",
                serde_json::json!({ "command":
                    "git merge -q main; printf 'theirs\\nours\\n' > notes.txt && git add . && git -c user.name=T -c user.email=t@example.com commit -q -m 'Merge main'" }),
            ),
            (true, true) => serde_json::json!({ "content": "Resolved." }),
        }
    });
    t.app.update(cx, |app, _| {
        let providers = &mut app.config.providers;
        providers.get_mut("mock").unwrap().base_url = url;
        let mut scripted = providers["mock"].clone();
        scripted.name = "scripted".into();
        providers.insert("scripted".into(), scripted);
    });
    t.list(&[&a], cx);
    let key = crate::worktree::path_key(&a.main);
    t.app.update(cx, |app, _| {
        let prs = parse_prs(
            br#"[{"number":5,"state":"OPEN","headRefName":"login-12","mergeable":"CONFLICTING"}]"#,
        );
        let cache = app.notifications.prs_mut();
        cache.finish(&key, prs, std::time::Instant::now());
        cache.start(&key);
    });
    let local = t.local(&a, cx);
    assert!(t.ask(local, cx).contains("PR #5 open, with conflicts"));

    t.write("Tell #12 to fix its conflict. My token is hunter2.", cx);
    t.app
        .update_in(cx, |app, window, cx| app.submit(window, cx));
    t.wait("both turns", cx, |app, _| {
        let ended = |id: &str| {
            app.conversation(id).is_some_and(|c| {
                !c.running && matches!(c.items.last(), Some(Item::Assistant { .. }))
            })
        };
        ended(&a.local) && ended(&a.tasks[0])
    });

    // The local chat's card has the delivery, now delivered.
    let sent = t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().token, local);
        app.conv().items.iter().find_map(crate::follow_up::sent_by)
    });
    let sent = sent.expect("a card");
    assert!(!sent.busy, "it was idle");
    assert_eq!((&sent.task, sent.instruction.as_str()), (&a.tasks[0], FIX));
    assert_eq!(t.state(&sent.delivery_id, cx), State::Delivered);
    t.draw(cx);

    // Resolved in the task's worktree, on its branch; main is as it was.
    let notes = |dir: &Path| std::fs::read_to_string(dir.join("notes.txt")).unwrap();
    assert_eq!(notes(&task.cwd), "theirs\nours\n");
    assert_eq!(notes(&a.main), "theirs\n");
    git(&task.cwd, &["merge-base", "--is-ancestor", "main", "HEAD"]);

    // The same session went on, with its model, effort and context,
    // and got the instruction alone.
    let conv = |app: &crate::AgentexApp| {
        let c = app.conversation(&a.tasks[0]).unwrap();
        (c.provider.effort.clone(), c.cwd.clone())
    };
    assert_eq!(
        t.app.read_with(cx, |app, _| conv(app)),
        (Some("high".into()), task.cwd.clone())
    );
    let first = requests
        .try_iter()
        .find(|v| v["model"] == "task-model")
        .unwrap()
        .to_string();
    assert!(first.contains("hello") && first.contains(FIX) && first.contains(&sent.delivery_id));
    assert!(!first.contains("hunter2") && !first.contains("Tell #12"));
    let saved = session::Session::load(&a.tasks[0]).unwrap();
    let texts = serde_json::to_string(&saved.history).unwrap();
    assert_eq!(texts.matches(&sent.delivery_id).count(), 1);

    // Opened, the task's chat draws it with who sent it.
    t.go(&a.tasks[0], cx);
    t.app.read_with(cx, |app, _| {
        assert!(
            app.conv().items.iter().any(|i| matches!(i,
            Item::User { text, .. } if follow::parse_message(text).is_some_and(|(_, i)| i == FIX)))
        );
    });
}
