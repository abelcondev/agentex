//! A folder that becomes a repository during the chat (#430): empty folder,
//! `git init`, first commit, then a GitHub remote, in the same session and
//! without an AGENTS.md. Once it has history the chat is the project's local
//! chat, on every engine: told once, and with its tools at hand. GitHub
//! is a bare repository of the test's, and the UI's answer to the call.
use super::full_access::{Engine, cli, git, received};
use super::*;

const RULES: &str = "This session is Project chat";
const FROM_NOW: &str = "These rules hold from now on";
const TOOL_WAITS: &str = "start_worktree isn't loaded yet";
const LIFTED: &str = "Project chat's rules no longer apply";

fn count(texts: &[String], what: &str) -> usize {
    texts.iter().map(|t| t.matches(what).count()).sum()
}

/// The URL of agentex's server in what the CLI was last started with; `None`
/// when it was started without one.
fn bridge(engine: Engine, dir: &TempDir) -> Option<String> {
    let config = match engine {
        Engine::Claude => {
            let starts = log_lines(dir, "starts.log");
            let args = starts.last().unwrap().as_array().unwrap().clone();
            let at = args.iter().position(|a| a == "--mcp-config").unwrap();
            serde_json::from_str(args[at + 1].as_str().unwrap()).unwrap()
        }
        Engine::Codex => last_start(codex_calls(dir), "thread/"),
        Engine::Antigravity => last_start(agy_calls(dir), "session/"),
        Engine::Native => unreachable!("not a CLI"),
    }
    .to_string();
    let at = config.find("http://127.0.0.1:")?;
    Some(config[at..].split('"').next().unwrap().to_string())
}

/// The parameters of the last request that opened a conversation.
fn last_start(calls: Vec<(String, Value)>, prefix: &str) -> Value {
    let opens = ["start", "new", "resume", "load"];
    let mut calls = calls.into_iter().rev();
    calls
        .find(|(m, _)| m.strip_prefix(prefix).is_some_and(|m| opens.contains(&m)))
        .unwrap()
        .1
}

/// Whether `list` has all of the local chat's tools.
fn has_tools(list: &str) -> bool {
    ["start_worktree", "project_status", "follow_up_worktree"]
        .iter()
        .all(|tool| list.contains(&format!(r#""name":"{tool}""#)))
}

/// Whether the server at `url` answers, and offers the local chat's tools.
async fn offers_tools(url: &str) -> bool {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (host, path) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
    let mut sock = tokio::net::TcpStream::connect(host).await.unwrap();
    let request = format!(
        "POST /{path} HTTP/1.1\r\nHost: {host}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    sock.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    sock.read_to_string(&mut answer).await.unwrap();
    has_tools(&answer)
}

#[tokio::test]
async fn a_cli_chat_becomes_the_local_chat_once_its_folder_has_history() {
    for engine in [Engine::Claude, Engine::Codex, Engine::Antigravity] {
        let (dir, github) = (TempDir::new(), TempDir::new());
        let mut agent = cli(engine, &dir);
        agent.set_mode(Mode::Bypass);
        let at = |step: &str| format!("{engine:?}, {step}");

        // An empty folder, then a repository without commits: set up in
        // place, as anywhere outside git.
        let (agent, events) = run_turn(agent, "edit it", allow_all).await;
        assert!(
            !events.iter().any(|e| e.starts_with(LOCAL_REFUSED)),
            "{}: {events:#?}",
            at("no git")
        );
        git(dir.path(), &["init", "-q", "-b", "main"]);
        let (agent, _) = run_turn(agent, "go on", allow_all).await;
        assert!(!agent.local_read_only(), "{}", at("no commits"));
        assert_eq!(
            count(&received(engine, &dir), RULES),
            0,
            "{}",
            at("no commits")
        );
        assert_eq!(bridge(engine, &dir), None, "{}", at("no commits"));

        // The first commit, with work left out of it.
        std::fs::write(dir.path().join("draft.txt"), "mine").unwrap();
        git(
            dir.path(),
            &["commit", "-q", "--allow-empty", "-m", "first"],
        );
        let (agent, events) = run_turn(agent, "edit more", allow_all).await;
        assert!(agent.local_read_only(), "{}", at("first commit"));
        assert!(
            events.iter().any(|e| e.starts_with(LOCAL_REFUSED)),
            "{}: {events:#?}",
            at("first commit")
        );
        let prompts = received(engine, &dir);
        assert_eq!(count(&prompts, RULES), 1, "{prompts:#?}");
        assert_eq!(count(&prompts, FROM_NOW), 1, "{prompts:#?}");
        assert_eq!(count(&prompts, "no GitHub remote"), 1, "{prompts:#?}");
        assert_eq!(count(&prompts, TOOL_WAITS), 0, "{prompts:#?}");
        // The engine, already running, got the tool, and its conversation
        // goes on.
        let url = bridge(engine, &dir).unwrap_or_else(|| panic!("{}", at("no bridge")));
        assert!(offers_tools(&url).await, "{}", at("tools/list"));
        let resumed = match engine {
            Engine::Claude => dir.path().join("resumed.txt").exists(),
            Engine::Codex => codex_calls(&dir).iter().any(|(m, _)| m == "thread/resume"),
            _ => agy_calls(&dir).iter().any(|(m, _)| m == "session/load"),
        };
        assert!(resumed, "{}", at("resumed"));

        // GitHub comes later: nothing to say again.
        git(github.path(), &["init", "-q", "--bare"]);
        let remote = github.path().to_str().unwrap();
        git(dir.path(), &["remote", "add", "origin", remote]);
        let (agent, _) = run_turn(agent, "edit again", allow_all).await;
        assert_eq!(count(&received(engine, &dir), RULES), 1, "{}", at("remote"));

        // Nor to the chat reopened, which has the tool from the start.
        let session = agent.to_session();
        let provider = agent.provider.clone();
        drop(agent);
        let mut agent = Agent::resume(session, provider);
        agent.set_mode(Mode::Bypass);
        let (mut agent, events) = run_turn(agent, "edit once more", allow_all).await;
        assert!(
            events.iter().any(|e| e.starts_with(LOCAL_REFUSED)),
            "{}: {events:#?}",
            at("reopened")
        );
        assert_eq!(
            count(&received(engine, &dir), RULES),
            1,
            "{}",
            at("reopened")
        );
        assert!(offers_tools(&bridge(engine, &dir).unwrap()).await);

        // The user's setting lifts the rules, and the model hears it, once.
        agent = agent.with_permissions(Permissions {
            local_edits: true,
            ..Permissions::default()
        });
        for prompt in ["edit here", "edit here too"] {
            let events;
            (agent, events) = run_turn(agent, prompt, allow_all).await;
            assert!(
                !events.iter().any(|e| e.starts_with(LOCAL_REFUSED)),
                "{}: {events:#?}",
                at("local_edits")
            );
        }
        assert_eq!(count(&received(engine, &dir), LIFTED), 1);
        assert_eq!(count(&received(engine, &dir), RULES), 1);
        // The user's files and history are as they left them.
        let draft = std::fs::read_to_string(dir.path().join("draft.txt")).unwrap();
        assert_eq!(draft, "mine");
        assert_eq!(git(dir.path(), &["rev-list", "--count", "HEAD"]), "1");
        assert!(!dir.path().join("AGENTS.md").exists());
    }
}

/// A mock that answers `turns`: each a tool call and the text after it.
async fn mock_turns(turns: &[(&str, String)]) -> MockProvider {
    let replies = turns.iter().flat_map(|(name, args)| {
        let call = vec![o_call(0, Some(("c0", name)), args)];
        [
            Reply::Sse(openai([call, o_finish("tool_calls", 10, 10)].concat())),
            Reply::Sse(openai(
                [vec![o_text("ok")], o_finish("stop", 10, 1)].concat(),
            )),
        ]
    });
    MockProvider::start(replies.collect()).await
}

#[tokio::test]
async fn a_native_chat_becomes_the_local_chat_once_its_folder_has_history() {
    let (dir, github) = (TempDir::new(), TempDir::new());
    let write = |name: &str| json!({ "path": name, "content": "x" }).to_string();
    let bash = |cmd: &str| json!({ "command": cmd }).to_string();
    let hand_off = json!({ "issue": 7, "prompt": "Do #7" }).to_string();
    let commit = "git init -q -b main && git add a.txt && \
                  git -c user.name=t -c user.email=t@t commit -qm first && echo x > same-turn.txt";
    let mock = mock_turns(&[
        ("write", write("a.txt")),
        // The turn that makes the repository ends as it began.
        ("bash", bash(commit)),
        ("write", write("b.txt")),
        ("start_worktree", hand_off.clone()),
        ("start_worktree", hand_off),
    ])
    .await;
    let agent = agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass);
    let (agent, _) = run_turn(agent, "start a project", no_permissions).await;
    assert!(dir.path().join("a.txt").exists());
    let (agent, _) = run_turn(agent, "put it in git", no_permissions).await;
    assert!(dir.path().join("same-turn.txt").exists());

    let (agent, events) = run_turn(agent, "add b", no_permissions).await;
    assert!(
        events.iter().any(|e| e.starts_with(LOCAL_REFUSED)),
        "{events:#?}"
    );
    assert!(!dir.path().join("b.txt").exists());
    // The model hears of it before it answers, once, after the prefix the
    // provider has cached, which stays as it was.
    let sent = |n: usize| mock.requests()[n].body["messages"].to_string();
    let offered = |n: usize| {
        let tools = mock.requests()[n].body["tools"].to_string();
        assert_eq!(tools.contains("project_status"), has_tools(&tools));
        has_tools(&tools)
    };
    assert!(!sent(3).contains(RULES) && !offered(3));
    assert_eq!(sent(4).matches(RULES).count(), 1);
    assert_eq!(sent(4).matches(FROM_NOW).count(), 1);
    assert!(offered(4));
    let context = |n: usize| mock.requests()[n].context.clone().unwrap();
    assert_eq!(context(4), context(0));

    // With GitHub there, the hand-off, without a card.
    git(github.path(), &["init", "-q", "--bare"]);
    let remote = github.path().to_str().unwrap();
    git(dir.path(), &["remote", "add", "origin", remote]);
    let (agent, events) = run_turn(agent, "work on #7", no_permissions).await;
    assert!(!asked(&events), "{events:#?}");
    assert!(
        events.contains(&"start_worktree:#7:Do #7".to_string()),
        "{events:#?}"
    );
    assert_eq!(sent(7).matches(RULES).count(), 1);

    // Reopened: the history has the rules, so the context doesn't.
    let agent = Agent::resume(agent.to_session(), agent.provider.clone());
    let (_, events) = run_turn(agent, "and again", no_permissions).await;
    assert!(
        events.contains(&"start_worktree:#7:Do #7".to_string()),
        "{events:#?}"
    );
    assert_eq!(sent(9).matches(RULES).count(), 1);
    assert!(!context(9).contains(RULES));
}

#[tokio::test]
async fn a_chat_left_in_a_folder_that_got_history_since_hears_the_rules() {
    // The chat as agentex saved it before it told anyone: nothing in its
    // history says whether the engine heard the rules.
    let dir = TempDir::new();
    let (agent, _) = run_turn(cli(Engine::Claude, &dir), "go", allow_all).await;
    let session = agent.to_session();
    let provider = agent.provider.clone();
    drop(agent);
    main_checkout(dir.path());
    let mut agent = Agent::resume(session, provider);
    for prompt in ["go on", "and on"] {
        (agent, _) = run_turn(agent, prompt, allow_all).await;
    }
    let prompts = received(Engine::Claude, &dir);
    assert_eq!(prompts.len(), 3, "{prompts:#?}");
    assert!(prompts[1].starts_with("go on") && prompts[1].contains(RULES));
    assert_eq!(count(&prompts, RULES), 1, "{prompts:#?}");
}

#[tokio::test]
async fn getting_the_tool_spares_the_background_tasks() {
    // Claude Code and Codex get start_worktree by starting again, which
    // would end the dev server the chat left running: it waits, and both
    // the model and the user hear why.
    for engine in [Engine::Claude, Engine::Codex] {
        let dir = TempDir::new();
        let (mut agent, prompt) = match engine {
            Engine::Claude => {
                let script =
                    FAKE_CLAUDE_BACKGROUND.replace("(time.sleep(0.5), ", "(time.sleep(30), ");
                assert_ne!(script, FAKE_CLAUDE_BACKGROUND);
                (fake_claude(&dir, &script), "start")
            }
            _ => (cli(engine, &dir), "bg-term"),
        };
        (agent, _) = run_turn(agent, prompt, allow_all).await;
        main_checkout(dir.path());
        let (agent, seen) = run_turn(agent, "go on", allow_all).await;
        assert!(agent.local_read_only());
        let starts = match engine {
            Engine::Claude => {
                let log = std::fs::read_to_string(dir.path().join("starts.txt")).unwrap();
                log.lines().count()
            }
            _ => {
                let calls = codex_calls(&dir);
                calls.iter().filter(|(m, _)| m == "initialize").count()
            }
        };
        assert_eq!(starts, 1, "{engine:?} was started again");
        let notices = |seen: &[String]| {
            seen.iter()
                .filter(|s| s.contains("once its background tasks end"))
                .count()
        };
        assert_eq!(notices(&seen), 1, "{engine:?}: {seen:#?}");
        assert!(
            !seen.iter().any(|s| s.contains("model or effort change")),
            "{engine:?}: {seen:#?}"
        );
        // What the model was sent (the fake `claude` answers with it).
        let told: Vec<String> = agent
            .history
            .iter()
            .filter(|m| m.role == Role::User)
            .flat_map(|m| &m.content)
            .filter_map(|b| match b {
                Block::Text { text } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(count(&told, RULES), 1, "{engine:?}: {told:#?}");
        assert_eq!(count(&told, TOOL_WAITS), 1, "{engine:?}: {told:#?}");
        // Said once.
        let (_, seen) = run_turn(agent, "and on", allow_all).await;
        assert_eq!(notices(&seen), 0, "{engine:?}: {seen:#?}");
    }
}
