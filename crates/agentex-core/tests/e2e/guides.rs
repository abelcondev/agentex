//! Messages sent while a turn runs ([`Followup::Guide`]), on each engine:
//! they join the turn, wait where the user can change them until the model
//! takes them, and are never lost nor sent twice.
use super::*;
use agentex_core::image::ImageSource;

type Events = mpsc::UnboundedReceiver<AgentEvent>;

fn start(agent: Agent, prompt: &str) -> (SessionHandle, Events) {
    let (session, rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt(prompt.into()));
    (session, rx)
}

/// Reads events until `last` came.
async fn until(rx: &mut Events, last: &str) -> Vec<String> {
    let mut events = Vec::new();
    let read = async {
        while events.last().is_none_or(|e| e != last) {
            events.extend(describe(&rx.recv().await.expect("the session lives")));
        }
    };
    if tokio::time::timeout(Duration::from_secs(20), read)
        .await
        .is_err()
    {
        panic!("no {last}: {events:#?}");
    }
    events
}

/// What comes in the next moment, when nothing should.
async fn rest(rx: &mut Events) -> Vec<String> {
    let mut events = Vec::new();
    while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(400), rx.recv()).await {
        events.extend(describe(&ev));
    }
    events
}

/// Waits until `file` in `dir` has the line `text`.
async fn wait_line(dir: &TempDir, file: &str, text: &str) {
    let path = dir.path().join(file);
    let found = async {
        while !std::fs::read_to_string(&path).is_ok_and(|s| s.lines().any(|l| l == text)) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), found)
        .await
        .unwrap_or_else(|_| panic!("no {text} in {file}"));
}

fn step(dir: &TempDir) {
    std::fs::write(dir.path().join("step"), "").unwrap();
}

fn picture() -> ImageSource {
    ImageSource::Base64 {
        media_type: "image/png".into(),
        data: "AAAA".into(),
    }
}

fn look() -> Prompt {
    Prompt {
        reply_language: None,
        text: "look".into(),
        images: vec![picture()],
    }
}

/// A Claude Code turn of kind `prompt` that has the guides `texts` queued.
async fn claude_with(
    dir: &TempDir,
    script: &str,
    prompt: &str,
    texts: &[&str],
) -> (SessionHandle, Events, Vec<u64>) {
    let (session, mut rx) = start(fake_claude(dir, script), prompt);
    until(&mut rx, &format!("text:{prompt} started")).await;
    let mut ids = Vec::new();
    for t in texts {
        ids.push(session.follow_up((*t).into(), Followup::Guide).id);
    }
    for t in texts {
        wait_line(dir, "queued.txt", t).await;
    }
    (session, rx, ids)
}

#[tokio::test]
async fn claude_code_guides_wait_editable_until_they_are_taken() {
    let dir = TempDir::new();
    let (session, mut rx, ids) =
        claude_with(&dir, FAKE_CLAUDE_BACKGROUND, "steps", &["a", "b", "c"]).await;
    // Written to the process, but not read by the model.
    assert_eq!(rest(&mut rx).await, [""; 0]);
    assert_eq!(session.pending().len(), 3);

    assert!(session.remove_pending(ids[1]).is_none(), "asked back");
    assert_eq!(until(&mut rx, "removed").await, ["removed"]);
    assert!(session.hold_pending(ids[0]));
    assert!(session.edit_pending(ids[0], "a2".into()));
    wait_line(&dir, "queued.txt", "a2").await;
    // "c" is behind "a2" again, as it was written.
    let wrote_c = async {
        while std::fs::read_to_string(dir.path().join("queued.txt"))
            .unwrap()
            .matches("c\n")
            .count()
            < 2
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), wrote_c)
        .await
        .expect("c is sent again");
    step(&dir);
    assert_eq!(
        until(&mut rx, "turn_ended").await,
        [
            "guided:a2",
            "text:folded:a2",
            "guided:c",
            "text:folded:c",
            "text:steps done",
            "turn_ended"
        ]
    );
    assert!(session.pending().is_empty());
    assert!(!session.edit_pending(ids[0], "late".into()));
    assert_eq!(rest(&mut rx).await, [""; 0]);
}

/// The process answers that the messages left its queue already: they were
/// sent as they were, once.
#[tokio::test]
async fn a_claude_code_guide_taken_before_it_is_given_back_is_sent_once() {
    for edit in [true, false] {
        let dir = TempDir::new();
        let (session, mut rx, ids) =
            claude_with(&dir, FAKE_CLAUDE_BACKGROUND, "deaf", &["a"]).await;
        if edit {
            assert!(session.edit_pending(ids[0], "a2".into()));
        } else {
            assert!(session.remove_pending(ids[0]).is_none());
        }
        assert_eq!(
            until(&mut rx, "turn_ended").await,
            ["guided:a", "text:folded:a", "text:deaf done", "turn_ended"]
        );
        assert!(session.pending().is_empty());
        assert_eq!(rest(&mut rx).await, [""; 0]);
    }
}

/// Claude Code runs what its turn didn't take right after it: the turn goes
/// on until then, and the message isn't sent again.
#[tokio::test]
async fn a_claude_code_guide_sent_as_the_turn_ends_runs_next_and_once() {
    for script in [FAKE_CLAUDE_BACKGROUND.to_string(), old_fake()] {
        let dir = TempDir::new();
        let (session, mut rx, _) = claude_with(&dir, &script, "ends", &["a", "b"]).await;
        step(&dir);
        assert_eq!(
            until(&mut rx, "turn_ended").await,
            [
                "text:ends done",
                "guided:a",
                "text:reply:a",
                "guided:b",
                "text:reply:b",
                "turn_ended"
            ]
        );
        assert_eq!(rest(&mut rx).await, [""; 0]);
        // The next prompt gets its own answer.
        session.send(Command::Prompt("next".into()));
        assert_eq!(
            until(&mut rx, "turn_ended").await,
            ["turn_started", "text:reply:next", "turn_ended"]
        );
    }
}

#[tokio::test]
async fn stopping_or_failing_gives_claude_code_guides_back() {
    for (prompt, script) in [
        ("steps", FAKE_CLAUDE_BACKGROUND.to_string()),
        ("steps", old_fake()),
        ("fails", FAKE_CLAUDE_BACKGROUND.to_string()),
    ] {
        let dir = TempDir::new();
        let (session, mut rx, ids) = claude_with(&dir, &script, prompt, &["a", "b"]).await;
        session.hold_pending(ids[1]);
        if prompt == "fails" {
            step(&dir);
        } else {
            session.cancel();
        }
        let events = until(&mut rx, "dropped:a|b").await;
        assert!(
            !events.iter().any(|e| e.starts_with("guided")),
            "{events:#?}"
        );
        assert_eq!(rest(&mut rx).await, [""; 0]);
        assert!(session.pending().is_empty());
        // The same process goes on, without them.
        session.send(Command::Prompt("next".into()));
        assert_eq!(
            until(&mut rx, "turn_ended").await,
            ["turn_started", "text:reply:next", "turn_ended"]
        );
        let starts = std::fs::read_to_string(dir.path().join("starts.txt")).unwrap();
        assert_eq!(starts.lines().count(), 1);
    }
}

/// A message being edited when its turn ends waits for the user, and starts
/// a turn once they are done.
#[tokio::test]
async fn a_guide_being_edited_outlives_its_turn() {
    let dir = TempDir::new();
    let (session, mut rx, ids) = claude_with(&dir, FAKE_CLAUDE_BACKGROUND, "steps", &["a"]).await;
    assert!(session.hold_pending(ids[0]));
    // Given back, or it would join the turn at the step.
    let path = dir.path().join("cancelled.txt");
    while !path.exists() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    step(&dir);
    assert_eq!(
        until(&mut rx, "turn_ended").await,
        ["text:steps done", "turn_ended"]
    );
    assert_eq!(rest(&mut rx).await, [""; 0]);
    assert!(session.edit_pending(ids[0], "a2".into()));
    assert_eq!(
        until(&mut rx, "turn_ended").await,
        ["dequeued:a2", "turn_started", "text:reply:a2", "turn_ended"]
    );
}

#[tokio::test]
async fn images_join_a_claude_code_turn() {
    let dir = TempDir::new();
    let (session, mut rx, _) = claude_with(&dir, FAKE_CLAUDE_BACKGROUND, "steps", &[]).await;
    session.follow_up(look(), Followup::Guide);
    wait_line(&dir, "queued.txt", "look").await;
    step(&dir);
    let events = until(&mut rx, "turn_ended").await;
    assert_eq!(events[0], "guided:look");
    let sent = std::fs::read_to_string(dir.path().join("prompts.jsonl")).unwrap();
    let sent: Value = serde_json::from_str(sent.trim()).unwrap();
    assert_eq!(
        sent["message"]["content"][0]["source"]["data"], "AAAA",
        "{sent}"
    );
}

/// Starts a Codex turn of kind `prompt` and guides it with `guide`; the
/// events until `ends` turns ended.
async fn steer_codex(dir: &TempDir, prompt: &str, guide: Prompt, ends: usize) -> Vec<String> {
    let (session, mut rx) = start(fake_codex(dir), prompt);
    let mut events = until(&mut rx, "call:bash:sleep 5").await;
    session.follow_up(guide, Followup::Guide);
    for _ in 0..ends {
        events.extend(until(&mut rx, "turn_ended").await);
    }
    assert_eq!(rest(&mut rx).await, [""; 0]);
    assert!(session.pending().is_empty());
    events
}

fn steers(dir: &TempDir) -> Vec<Value> {
    codex_calls(dir)
        .into_iter()
        .filter(|(m, _)| m == "turn/steer")
        .map(|(_, p)| p)
        .collect()
}

#[tokio::test]
async fn guides_join_a_codex_turn_with_their_images() {
    let dir = TempDir::new();
    assert_eq!(
        steer_codex(&dir, "steer-ok", look(), 1).await,
        [
            "turn_started",
            "call:bash:sleep 5",
            "guided:look",
            "ok:slept",
            "text:steered:look",
            "turn_ended"
        ]
    );
    let sent = steers(&dir);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["expectedTurnId"], "turn-1");
    assert_eq!(
        sent[0]["input"],
        json!([
            { "type": "image", "url": "data:image/png;base64,AAAA" },
            { "type": "text", "text": "look" },
        ])
    );
}

/// In the history a tool's result follows its call, whatever joined the
/// turn meanwhile: the APIs refuse it otherwise after a provider switch.
#[tokio::test]
async fn a_codex_guide_does_not_split_a_call_from_its_result() {
    use agentex_core::message::Block;
    let dir = TempDir::new();
    let (session, mut rx) = start(fake_codex(&dir), "steer-after-image");
    until(&mut rx, "call:bash:sleep 5").await;
    session.follow_up("a".into(), Followup::Guide);
    until(&mut rx, "turn_ended").await;
    let (reply, id) = tokio::sync::oneshot::channel();
    session.send(Command::Id(reply));
    let saved = Session::load(&id.await.unwrap()).unwrap();
    let blocks: Vec<&str> = saved
        .history
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|b| match b {
            Block::ToolUse { .. } => Some("call"),
            Block::ToolResult { .. } => Some("result"),
            Block::Text { text } if agentex_core::session::is_hidden(text) => None,
            Block::Text { text } if text.contains("a new message") => Some("guide"),
            _ => Some("text"),
        })
        .collect();
    assert_eq!(
        blocks,
        ["text", "call", "result", "call", "result", "guide", "text"]
    );
}

/// The turn ended before the steer got there: the message is the next prompt.
#[tokio::test]
async fn a_refused_codex_steer_starts_the_next_turn() {
    for prompt in ["steer-late", "steer-refused"] {
        let dir = TempDir::new();
        let events = steer_codex(&dir, prompt, "plan it".into(), 2).await;
        let sent: Vec<_> = events
            .iter()
            .filter(|e| e.contains("plan it") || *e == "turn_ended")
            .collect();
        assert_eq!(sent, ["turn_ended", "dequeued:plan it", "turn_ended"]);
        assert_eq!(steers(&dir).len(), 1, "not tried again in that turn");
        let prompts = codex_calls(&dir)
            .into_iter()
            .filter(|(m, p)| m == "turn/start" && p["input"][0]["text"] == "plan it");
        assert_eq!(prompts.count(), 1);
    }
}

/// An app-server that names no message in its items still took it.
#[tokio::test]
async fn an_accepted_codex_steer_is_not_sent_again() {
    let dir = TempDir::new();
    let events = steer_codex(&dir, "steer-unnamed", "a".into(), 1).await;
    assert!(events.contains(&"guided:a".to_string()), "{events:#?}");
}

#[tokio::test]
async fn stopping_codex_gives_back_a_steer_it_did_not_take_up() {
    let dir = TempDir::new();
    let (session, mut rx) = start(fake_codex(&dir), "steer-hang");
    until(&mut rx, "call:bash:sleep 5").await;
    session.follow_up("a".into(), Followup::Guide);
    let sent = async {
        while steers(&dir).is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), sent)
        .await
        .expect("steered");
    session.cancel();
    let events = until(&mut rx, "dropped:a").await;
    assert!(!events.contains(&"guided:a".to_string()), "{events:#?}");
}

/// Antigravity takes no messages during a turn: a guide starts the next.
#[tokio::test]
async fn an_antigravity_guide_waits_for_the_turn_to_end() {
    let dir = TempDir::new();
    let (session, mut rx) = start(fake_agy(&dir), "foreground");
    session.follow_up("foreground".into(), Followup::Guide);
    let events = until(&mut rx, "turn_ended").await;
    assert!(!events.iter().any(|e| e.starts_with("guided")));
    assert_eq!(
        until(&mut rx, "turn_started").await[0],
        "dequeued:foreground"
    );
}

#[tokio::test]
async fn images_and_mentions_join_an_api_turn() {
    let dir = TempDir::new();
    std::fs::write(dir.path().join("notes.txt"), "remember the milk").unwrap();
    let mock = MockProvider::start(bash_call_then("Seen.")).await;
    let agent = agent(ApiKind::Anthropic, &mock.url, dir.path());
    let events = run_session(agent, "first", 1, |s| {
        let prompt = Prompt {
            reply_language: None,
            text: "read @notes.txt".into(),
            images: vec![picture()],
        };
        s.follow_up(prompt, Followup::Guide);
    })
    .await;
    assert!(events.contains(&"guided:read @notes.txt".to_string()));
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    let content = &reqs[1].body["messages"].as_array().unwrap().last().unwrap()["content"];
    let kinds: Vec<_> = content
        .as_array()
        .unwrap()
        .iter()
        .map(|b| &b["type"])
        .collect();
    assert_eq!(kinds, ["tool_result", "text", "image", "text"]);
    assert!(
        content[3]["text"]
            .as_str()
            .unwrap()
            .contains("remember the milk")
    );
}

/// A model without vision can't take the image mid-turn: the message has a
/// turn of its own, which says so.
#[tokio::test]
async fn an_image_for_a_text_only_model_does_not_join_the_turn() {
    let dir = TempDir::new();
    let mock = MockProvider::start(bash_call_then("Done.")).await;
    let mut agent = agent(ApiKind::Anthropic, &mock.url, dir.path());
    agent.provider.images = Some(false);
    let events = run_session(agent, "first", 2, |s| {
        s.follow_up(look(), Followup::Guide);
    })
    .await;
    assert!(events.contains(&"dequeued:look".to_string()), "{events:#?}");
    assert!(!events.iter().any(|e| e.starts_with("guided")));
    assert_eq!(mock.requests().len(), 2);
}
