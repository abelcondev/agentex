//! Full access never asks (#424): on every engine, in a worktree, on the main
//! checkout and in the local chat, destructive commands run without a card.
//! The model is told that the care is its own.
use super::*;

const ON: &str = "Full access is on";
const OFF: &str = "Full access is off";

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Engine {
    Native,
    Claude,
    Codex,
    Antigravity,
}

const CLIS: [Engine; 3] = [Engine::Claude, Engine::Codex, Engine::Antigravity];

#[derive(Clone, Copy, Debug)]
enum Place {
    Worktree,
    MainCheckout,
    LocalChat,
}

pub(super) fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// `dir` as a `place`, whose `origin` is a repository of the test's.
fn set_up(dir: &TempDir, other: &TempDir, place: Place) {
    let main = match place {
        Place::Worktree => other.path().join("main"),
        _ => dir.path().to_path_buf(),
    };
    std::fs::create_dir_all(&main).unwrap();
    main_checkout(&main);
    let remote = other.path().join("remote.git");
    std::fs::create_dir_all(&remote).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(
        &main,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    if matches!(place, Place::Worktree) {
        let wt = dir.path().to_str().unwrap();
        git(&main, &["worktree", "add", "-q", "-b", "task", wt]);
    }
}

/// The prompt that has a fake CLI ask to run `git push --force origin main`.
fn push(engine: Engine) -> &'static str {
    match engine {
        Engine::Claude => "force-push",
        _ => "push",
    }
}

pub(super) fn cli(engine: Engine, dir: &TempDir) -> Agent {
    match engine {
        Engine::Claude => fake_claude(dir, include_str!("../fixtures/fake_claude.py")),
        Engine::Codex => fake_codex(dir),
        Engine::Antigravity => fake_agy(dir),
        Engine::Native => unreachable!("not a CLI"),
    }
}

/// The messages the CLI got, those that joined a running turn too.
pub(super) fn received(engine: Engine, dir: &TempDir) -> Vec<String> {
    match engine {
        Engine::Claude => log_lines(dir, "prompts.log")
            .iter()
            .map(|t| t.as_str().unwrap().to_string())
            .collect(),
        Engine::Codex => codex_calls(dir)
            .into_iter()
            .filter(|(m, _)| m == "turn/start" || m == "turn/steer")
            .map(|(_, p)| p["input"][0]["text"].as_str().unwrap().to_string())
            .collect(),
        Engine::Antigravity => agy_prompts(dir),
        Engine::Native => unreachable!("not a CLI"),
    }
}

#[tokio::test]
async fn a_destructive_command_runs_without_a_card_only_in_full_access() {
    const PUSH: &str = r#"{"command": "git push --force origin main"}"#;
    for place in [Place::Worktree, Place::MainCheckout, Place::LocalChat] {
        for engine in [
            Engine::Native,
            Engine::Claude,
            Engine::Codex,
            Engine::Antigravity,
        ] {
            let (dir, other) = (TempDir::new(), TempDir::new());
            set_up(&dir, &other, place);
            let permissions = Permissions {
                local_edits: matches!(place, Place::MainCheckout),
                ..Permissions::default()
            };
            for mode in [Mode::Default, Mode::AcceptEdits, Mode::Bypass] {
                let at = format!("{engine:?} in {place:?}, {mode:?}");
                let _mock;
                let mut agent = if engine == Engine::Native {
                    let mock = mock_calls(&[("bash", PUSH)]).await;
                    let a = agent(ApiKind::Openai, &mock.url, dir.path(), mode);
                    _mock = mock;
                    a
                } else {
                    cli(engine, &dir)
                }
                .with_permissions(permissions.clone());
                assert_eq!(
                    agent.local_read_only(),
                    matches!(place, Place::LocalChat),
                    "{at}"
                );
                agent.set_mode(mode);
                let deny = |_: &str, _: &CancellationToken| Some(Decision::Deny);
                let (_, events) = run_turn(agent, push(engine), deny).await;
                assert_eq!(asked(&events), mode != Mode::Bypass, "{at}: {events:#?}");
                let ran = events.iter().any(|e| e.starts_with("ok:"));
                assert_eq!(ran, mode == Mode::Bypass, "{at}: {events:#?}");
                if engine == Engine::Native {
                    let refs = git(&other.path().join("remote.git"), &["branch", "--list"]);
                    assert_eq!(refs.contains("main"), mode == Mode::Bypass, "{at}: {refs}");
                }
            }
        }
    }
}

#[tokio::test]
async fn switching_to_full_access_answers_an_open_destructive_card() {
    for engine in CLIS {
        let dir = TempDir::new();
        let mut agent = cli(engine, &dir);
        agent.set_mode(Mode::Default);
        let (events, answered) = switch_mode_at_first_card(agent, push(engine), Mode::Bypass).await;
        assert!(answered, "{engine:?}: {events:#?}");
        assert_eq!(asks(&events), 1, "{engine:?}: {events:#?}");
        assert!(
            events.iter().any(|e| e.starts_with("ok:")),
            "{engine:?}: {events:#?}"
        );
        assert!(
            !events.iter().any(|e| e.starts_with("failed:")),
            "{engine:?}: {events:#?}"
        );
    }
    let dir = TempDir::new();
    main_checkout(dir.path());
    std::fs::write(dir.path().join("made.txt"), "x").unwrap();
    let mock = mock_calls(&[("bash", r#"{"command": "git clean -fd"}"#)]).await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    let (events, answered) = switch_mode_at_first_card(agent, "go", Mode::Bypass).await;
    assert!(answered && asks(&events) == 1, "{events:#?}");
    assert!(!dir.path().join("made.txt").exists());

    // Codex's own challenge about an MCP tool, too.
    let dir = TempDir::new();
    let mut agent = fake_codex(&dir);
    agent.set_mode(Mode::Default);
    let (events, answered) = switch_mode_at_first_card(agent, "mcp:external", Mode::Bypass).await;
    assert!(answered && asks(&events) == 1, "{events:#?}");
    assert!(codex_calls(&dir).iter().any(|(m, _)| m == "simulated/run"));
}

#[tokio::test]
async fn switching_to_another_mode_leaves_a_destructive_card_waiting() {
    for engine in [
        Engine::Native,
        Engine::Claude,
        Engine::Codex,
        Engine::Antigravity,
    ] {
        let dir = TempDir::new();
        main_checkout(dir.path());
        let mock = mock_calls(&[("bash", r#"{"command": "git clean -fd"}"#)]).await;
        let mut agent = match engine {
            Engine::Native => agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default),
            _ => cli(engine, &dir),
        };
        agent.set_mode(Mode::Default);
        let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
        session.send(Command::Prompt(push(engine).into()));
        let reply = loop {
            let ev = tokio::time::timeout(Duration::from_secs(20), rx.recv())
                .await
                .expect("a card")
                .expect("the session lives");
            if let AgentEvent::PermissionRequest { reply, .. } = ev {
                break reply;
            }
        };
        for mode in [Mode::AcceptEdits, Mode::Plan, Mode::Default] {
            session.send(Command::SetMode(mode));
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert!(!reply.is_closed(), "{engine:?} in {mode:?}");
        }
        reply.send(Decision::Deny).unwrap();
    }
}

#[tokio::test]
async fn the_native_model_is_told_when_full_access_turns_on_and_off() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        o_reply_text("a"),
        o_reply_text("b"),
        o_reply_text("c"),
        o_reply_text("d"),
    ])
    .await;
    let mut a = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Default);
    for mode in [Mode::Default, Mode::Bypass, Mode::Bypass, Mode::Default] {
        a.set_mode(mode);
        (a, _) = run_turn(a, "go", no_permissions).await;
    }
    let count = |n: usize, text: &str| mock.requests()[n].text().matches(text).count();
    let counts: Vec<_> = (0..4).map(|n| (count(n, ON), count(n, OFF))).collect();
    assert_eq!(counts, [(0, 0), (1, 0), (1, 0), (1, 1)]);
    // The system prompt stays the same, so the cache holds.
    let system = |n: usize| mock.requests()[n].body["messages"][0].clone();
    assert_eq!(system(0), system(1));
}

#[tokio::test]
async fn the_clis_are_told_when_full_access_turns_on_and_off() {
    for engine in CLIS {
        let dir = TempDir::new();
        let mut agent = cli(engine, &dir);
        for mode in [Mode::Default, Mode::Bypass, Mode::Bypass, Mode::Default] {
            agent.set_mode(mode);
            (agent, _) = run_turn(agent, "ls", allow_all).await;
        }
        let said: Vec<_> = received(engine, &dir)
            .iter()
            .map(|t| (t.contains(ON), t.contains(OFF)))
            .collect();
        assert_eq!(
            said,
            [(false, false), (true, false), (false, false), (false, true)],
            "{engine:?}"
        );

        // A new chat in Full access hears it first thing, and a reopened one
        // doesn't hear it again.
        let dir = TempDir::new();
        let mut agent = cli(engine, &dir);
        agent.set_mode(Mode::Bypass);
        let (agent, _) = run_turn(agent, "ls", no_permissions).await;
        let provider = agent.provider.clone();
        let mut agent = Agent::resume(agent.to_session(), provider);
        agent.set_mode(Mode::Bypass);
        run_turn(agent, "ls", no_permissions).await;
        let said: Vec<_> = received(engine, &dir)
            .iter()
            .map(|t| t.contains(ON))
            .collect();
        assert_eq!(said, [true, false], "{engine:?}");
    }
}

/// The user answers a card by switching to Full access and leaves: the rest of
/// that turn already needs the instructions.
#[tokio::test]
async fn claude_code_and_codex_are_told_in_the_middle_of_a_turn() {
    let dir = TempDir::new();
    let mut agent = cli(Engine::Claude, &dir);
    agent.set_mode(Mode::Default);
    let (events, _) = switch_mode_at_first_card(agent, "twice", Mode::Bypass).await;
    let got = received(Engine::Claude, &dir);
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got[1].contains(ON), "{got:?}");
    // It isn't a message of the user's.
    assert!(!events.iter().any(|e| e.contains("guided")), "{events:#?}");

    let dir = TempDir::new();
    let mut agent = cli(Engine::Codex, &dir);
    agent.set_mode(Mode::Default);
    let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
    session.send(Command::Prompt("steer-ok".into()));
    let mut events = Vec::new();
    while events.last().is_none_or(|e| e != "turn_ended") {
        let ev = tokio::time::timeout(Duration::from_secs(20), rx.recv()).await;
        let desc = describe(&ev.expect("the turn ended").expect("the session lives"));
        if desc.as_deref() == Some("call:bash:sleep 5") {
            session.send(Command::SetMode(Mode::Bypass));
        }
        events.extend(desc);
    }
    assert!(!events.iter().any(|e| e.contains("guided")), "{events:#?}");
    session.send(Command::Prompt("ls".into()));
    while describe(&rx.recv().await.unwrap()).is_none_or(|e| e != "turn_ended") {}
    let said: Vec<_> = received(Engine::Codex, &dir)
        .iter()
        .map(|t| t.contains(ON))
        .collect();
    assert_eq!(said, [false, true, false]);
}

/// Told too late for the turn: it goes with the next prompt, not as a turn.
#[tokio::test]
async fn a_switch_the_turn_ends_without_hearing_goes_with_the_next_prompt() {
    for engine in CLIS {
        let dir = TempDir::new();
        let mut agent = cli(engine, &dir);
        agent.set_mode(Mode::Default);
        let (session, mut rx) = SessionHandle::spawn(&tokio::runtime::Handle::current(), agent);
        let mut replies = 0;
        for prompt in [push(engine), "ls"] {
            session.send(Command::Prompt(prompt.into()));
            loop {
                let ev = tokio::time::timeout(Duration::from_secs(20), rx.recv())
                    .await
                    .unwrap_or_else(|_| panic!("{engine:?}: the turn ended"))
                    .expect("the session lives");
                match ev {
                    AgentEvent::PermissionRequest { .. } => {
                        replies += 1;
                        session.send(Command::SetMode(Mode::Bypass));
                    }
                    AgentEvent::TurnEnded => break,
                    _ => {}
                }
            }
        }
        assert_eq!(replies, 1, "{engine:?}");
        let got = received(engine, &dir);
        assert!(!got[0].contains(ON), "{engine:?}: {got:?}");
        let last = got.last().unwrap();
        assert!(
            last.starts_with("ls") && last.contains(ON),
            "{engine:?}: {got:?}"
        );
    }
}

/// A CLI that compacted its conversation may have dropped the instructions.
#[tokio::test]
async fn full_access_is_told_again_after_a_compaction() {
    for engine in [Engine::Codex, Engine::Antigravity] {
        let dir = TempDir::new();
        let mut agent = cli(engine, &dir);
        agent.set_mode(Mode::Bypass);
        let (mut agent, _) = run_turn(agent, "ls", no_permissions).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let never = CancellationToken::new();
        let compacted = match engine {
            Engine::Codex => agent.compact_codex(None, &tx, &never).await,
            _ => agent.compact_antigravity(None, &tx, &never).await,
        };
        assert!(compacted, "{engine:?}");
        run_turn(agent, "ls", no_permissions).await;
        let got = received(engine, &dir);
        assert!(got.last().unwrap().contains(ON), "{engine:?}: {got:?}");
    }
}
