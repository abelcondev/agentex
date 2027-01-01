//! When a task the user isn't looking at sounds: once when it is over, and
//! once per request, never for what happens on the way. No test plays
//! anything; they read the cues asked for.
use agentex_core::continuation::Outcome;
use agentex_core::{AgentEvent, Command, Decision};
use gpui_kit::{TestAppContext, VisualTestContext};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::Fixture;
use super::continuation::Mock;
use super::project_activity::Project;
use crate::attention::Status;
use crate::notify::Cue;

/// A reply that runs each of `commands` in the background.
fn background(commands: &[&str]) -> Value {
    let calls: Vec<Value> = commands
        .iter()
        .enumerate()
        .map(|(i, command)| {
            let args = json!({ "command": command, "run_in_background": true });
            json!({
                "index": i, "id": format!("b{i}"), "type": "function",
                "function": { "name": "bash", "arguments": args.to_string() }
            })
        })
        .collect();
    json!({ "tool_calls": calls })
}

fn say(text: &str) -> Value {
    json!({ "content": text })
}

impl Fixture {
    fn cues(&self, cx: &mut VisualTestContext) -> Vec<Cue> {
        self.app
            .read_with(cx, |app, _| app.notifications.cues().to_vec())
    }

    /// A chat in the background, in a turn, whose agent is the test.
    fn unseen(&self, cx: &mut VisualTestContext) -> (String, u64) {
        let id = self.saved_chat(cx);
        let token = self.park(&id, cx);
        self.app.update(cx, |app, _| {
            app.conversations.get_mut(&token).unwrap().unplug();
        });
        self.events(token, vec![AgentEvent::TurnStarted], cx);
        (id, token)
    }

    /// A chat in the background that was sent a prompt `mock` answers.
    fn prompted(&self, cx: &mut VisualTestContext) -> (String, u64) {
        let id = self.saved_chat(cx);
        let token = self.park(&id, cx);
        self.app.update(cx, |app, _| {
            let conv = app.conversations.get_mut(&token).unwrap();
            conv.running = true;
            conv.session.send(Command::Prompt("Run the tests.".into()));
        });
        (id, token)
    }

    /// Waits for a turn of chat `token` to end and its session to settle.
    fn settled(&self, token: u64, cx: &mut VisualTestContext) {
        self.until("the turn settled", cx, |t, cx| {
            t.app.read_with(cx, |app, _| {
                let c = &app.conversations[&token];
                !c.running && !c.settling
            })
        });
    }

    /// Stops what chat `token` runs in the background, as the user does.
    fn stop_tasks(&self, token: u64, cx: &mut VisualTestContext) {
        self.app.read_with(cx, |app, _| {
            let session = &app.conversations[&token].session;
            for task in session.tasks() {
                assert!(session.stop_task(&task.id));
            }
        });
    }
}

fn ended(text: &str) -> Vec<AgentEvent> {
    vec![
        AgentEvent::TextDelta(text.into()),
        AgentEvent::TurnEnded,
        AgentEvent::Settled(Outcome::Finished),
    ]
}

fn permission() -> (AgentEvent, oneshot::Receiver<Decision>) {
    let (reply, rx) = oneshot::channel();
    let event = AgentEvent::PermissionRequest {
        tool: "bash".into(),
        summary: "echo hi".into(),
        diff: None,
        allow_always: false,
        project_rules: vec![],
        reply,
    };
    (event, rx)
}

#[gpui_kit::test]
fn a_long_suite_with_a_failure_and_a_retry_sounds_once_at_its_end(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    t.saved_chat(cx);
    let (id, token) = t.unseen(cx);
    for (run, ok) in [("t1", false), ("t2", true)] {
        let call = AgentEvent::ToolCall {
            id: run.into(),
            name: "bash".into(),
            summary: "cargo test".into(),
            input: json!({ "command": "cargo test" }),
            diff: None,
        };
        t.events(token, vec![call], cx);
        for n in 0..200 {
            let output = AgentEvent::ToolOutput {
                id: run.into(),
                text: format!("test case_{n} ... {}\n", if ok { "ok" } else { "FAILED" }),
            };
            t.events(token, vec![output], cx);
        }
        let result = AgentEvent::ToolResult {
            id: run.into(),
            content: "exit".into(),
            is_error: !ok,
            full_output: None,
            total_lines: None,
        };
        t.events(token, vec![result], cx);
        t.draw(cx);
        assert!(t.cues(cx).is_empty());
    }
    t.events(token, ended("All green."), cx);
    assert_eq!(t.cues(cx), [Cue::Done]);
    // The same state again says nothing new.
    t.events(token, vec![AgentEvent::Settled(Outcome::Finished)], cx);
    t.app
        .update(cx, |app, _| app.note_status(&id, false, false));
    t.draw(cx);
    assert_eq!(t.cues(cx), [Cue::Done]);
}

#[gpui_kit::test]
fn concurrent_background_commands_sound_once_when_the_last_was_told(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let mock = Mock::start(vec![
        background(&[
            "for i in $(seq 300); do echo \"test $i ok\"; done; exit 1",
            "sleep 1; echo lint",
            "sleep 4; echo suite",
        ]),
        say("Three checks are running."),
        say("One ended."),
        say("Another ended."),
        say("All ended."),
    ]);
    mock.serve(&t, cx);
    let (id, token) = t.prompted(cx);
    t.until("the first turn ended", cx, |t, cx| {
        t.app
            .read_with(cx, |app, _| app.notifications.unread(&id).is_some())
    });
    // The bell has it; the sound waits.
    assert!(t.cues(cx).is_empty());
    t.until("it sounded", cx, |t, cx| !t.cues(cx).is_empty());
    t.app.read_with(cx, |app, _| {
        let session = &app.conversations[&token].session;
        assert!(!session.has_running_tasks() && !session.background_busy());
        assert_eq!(app.notifications.unread(&id), Some(Status::Done));
    });
    // Several turns ended on the way.
    assert!(mock.asked().len() >= 4, "{}", mock.asked().len());
    t.settled(token, cx);
    assert_eq!(t.cues(cx), [Cue::Done]);
}

#[gpui_kit::test]
fn work_the_user_stops_sounds_once(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let mock = Mock::start(vec![background(&["sleep 600"]), say("It is running.")]);
    mock.serve(&t, cx);
    let (_, token) = t.prompted(cx);
    t.settled(token, cx);
    assert!(t.cues(cx).is_empty());
    // For work that ends without a turn, as Codex's does; a shell's has one,
    // so only that the watch is there is checked.
    t.app.read_with(cx, |app, _| {
        assert!(app.conversations[&token].background_watch.is_some());
    });
    t.stop_tasks(token, cx);
    t.until("it sounded", cx, |t, cx| !t.cues(cx).is_empty());
    t.settled(token, cx);
    assert_eq!(t.cues(cx), [Cue::Done]);
}

#[gpui_kit::test]
fn a_failed_turn_sounds_only_if_nothing_can_recover_it(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let mock = Mock::start(vec![background(&["sleep 600"]), say("It is running.")]);
    mock.serve(&t, cx);
    let failed = || {
        vec![
            AgentEvent::TurnStarted,
            AgentEvent::Error("overloaded".into()),
            AgentEvent::TurnEnded,
            AgentEvent::Settled(Outcome::Failed),
        ]
    };
    let (id, token) = t.prompted(cx);
    t.settled(token, cx);
    // A failure with work left is followed by another turn, which is fine.
    t.events(token, failed(), cx);
    t.app.read_with(cx, |app, _| {
        assert_eq!(app.notifications.unread(&id), Some(Status::Blocked));
    });
    assert!(t.cues(cx).is_empty());
    t.events(token, vec![AgentEvent::TurnStarted], cx);
    t.stop_tasks(token, cx);
    t.events(token, ended("It passes now."), cx);
    t.until("it sounded", cx, |t, cx| !t.cues(cx).is_empty());
    assert_eq!(t.cues(cx), [Cue::Done]);

    // With nothing left to run, the failure is the end.
    let (_, other) = t.unseen(cx);
    t.events(other, failed(), cx);
    assert_eq!(t.cues(cx), [Cue::Done, Cue::Failed]);
}

#[gpui_kit::test]
fn requests_sound_at_once_while_work_goes_on(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let mock = Mock::start(vec![
        background(&["sleep 600"]),
        say("The server is up. Shall I go on?"),
    ]);
    mock.serve(&t, cx);
    let (id, token) = t.prompted(cx);
    t.settled(token, cx);
    assert_eq!(t.cues(cx), [Cue::Attention]);

    t.events(token, vec![AgentEvent::TurnStarted], cx);
    for asked in 2..4 {
        let (request, answer) = permission();
        t.events(token, vec![request], cx);
        t.app.update(cx, |app, _| {
            app.note_status(&id, false, false);
            app.note_status(&id, false, false);
        });
        assert_eq!(t.cues(cx), vec![Cue::Attention; asked]);
        drop(answer);
        t.draw(cx);
    }
}

#[gpui_kit::test]
fn distinct_tasks_sound_each_and_a_seen_one_does_not(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let (_, one) = t.unseen(cx);
    let (_, two) = t.unseen(cx);
    t.events(one, ended("Done."), cx);
    assert_eq!(t.cues(cx), [Cue::Done]);
    t.events(two, ended("Done."), cx);
    assert_eq!(t.cues(cx), [Cue::Done, Cue::Done]);

    // Read before its session settled.
    let (id, three) = t.unseen(cx);
    t.events(three, vec![AgentEvent::TurnEnded], cx);
    t.go(&id, cx);
    t.events(three, vec![AgentEvent::Settled(Outcome::Finished)], cx);
    assert_eq!(t.cues(cx).len(), 2);

    // Sounds off.
    let (_, four) = t.unseen(cx);
    t.app.update(cx, |app, _| app.config.sounds.enabled = false);
    t.events(four, ended("Done."), cx);
    assert_eq!(t.cues(cx).len(), 2);
}

#[gpui_kit::test]
fn news_of_the_pull_request_sounds_once_while_a_server_runs(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let mock = Mock::start(vec![background(&["sleep 600"]), say("The server is up.")]);
    mock.serve(&t, cx);
    let p = Project::new(&t.home, &["feature"]);
    t.list(&[&p], cx);
    let id = &p.tasks[0];
    let token = t.park(id, cx);
    t.app.update(cx, |app, _| {
        let conv = app.conversations.get_mut(&token).unwrap();
        conv.running = true;
        conv.session.send(Command::Prompt("Open a PR.".into()));
    });
    t.settled(token, cx);
    assert!(t.cues(cx).is_empty());

    let read = |check: &str, cx: &mut VisualTestContext| {
        let prs = json!([{
            "number": 5, "state": "OPEN", "headRefName": "feature",
            "statusCheckRollup": [{ "state": check }]
        }]);
        t.read_prs(&p.main, &prs.to_string(), cx);
        t.app.update(cx, |app, _| app.note_status(id, false, false));
    };
    read("FAILURE", cx);
    assert_eq!(t.cues(cx), [Cue::Failed]);
    // Turns that change nothing: the same checks are read after each.
    for _ in 0..3 {
        t.events(token, vec![AgentEvent::TurnStarted], cx);
        t.events(token, ended("Still at it."), cx);
        read("FAILURE", cx);
    }
    assert_eq!(t.cues(cx), [Cue::Failed]);
    // Checks that ran again and failed again are new, and so is their success.
    read("PENDING", cx);
    read("FAILURE", cx);
    assert_eq!(t.cues(cx), [Cue::Failed, Cue::Failed]);
    read("SUCCESS", cx);
    assert_eq!(t.cues(cx), [Cue::Failed, Cue::Failed, Cue::Attention]);
}

#[gpui_kit::test]
fn a_stop_that_says_nothing_of_settling_leaves_no_sound_waiting(cx: &mut TestAppContext) {
    let (t, cx) = Fixture::open(cx);
    let (_, token) = t.unseen(cx);
    t.events(token, vec![AgentEvent::TurnEnded], cx);
    assert!(t.cues(cx).is_empty());
    t.events(token, vec![AgentEvent::CancelConfirmed], cx);
    assert_eq!(t.cues(cx), [Cue::Done]);
}
