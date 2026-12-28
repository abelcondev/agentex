//! The browser every engine gets (#473): told about it once when it is on and
//! ready, and its scripts ask outside Full access.
use super::full_access::{Engine, cli, git, received};
use super::*;
use agentex_core::browser::{Setup, State};

const TOLD: &str = "Browser: you have a real one";
const DISABLED: &str = "Browser: ego lite is turned off";
const LIFTED: &str = "can no longer be used in this chat";
const ENGINES: [Engine; 4] = [
    Engine::Native,
    Engine::Claude,
    Engine::Codex,
    Engine::Antigravity,
];

fn setup(on: bool, ready: bool) -> Setup {
    let state = if ready {
        State::Ready {
            version: "1".into(),
            command: "ego-browser".into(),
        }
    } else {
        State::SetupUnfinished
    };
    Setup { on, state }
}

/// `dir` as a task worktree of the project `main` in `other`.
fn worktree(dir: &TempDir, other: &TempDir) {
    let main = other.path().join("main");
    std::fs::create_dir_all(&main).unwrap();
    main_checkout(&main);
    let wt = dir.path().to_str().unwrap();
    git(&main, &["worktree", "add", "-q", "-b", "task", wt]);
    git(&main, &["config", "branch.task.agentex-task", "true"]);
}

#[tokio::test]
async fn each_engine_hears_the_browser_setting_once_and_when_it_changes() {
    for engine in ENGINES {
        for (on, ready) in [(true, true), (true, false), (false, true)] {
            let at = format!("{engine:?}, on: {on}, ready: {ready}");
            let (dir, other) = (TempDir::new(), TempDir::new());
            worktree(&dir, &other);
            let mock = MockProvider::start((0..3).map(|_| o_reply_text("a")).collect()).await;
            let mut agent = match engine {
                Engine::Native => agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass),
                _ => cli(engine, &dir),
            };
            agent.set_mode(Mode::Bypass);
            // Switched in Settings before the last prompt.
            for on in [on, on, !on] {
                agent = agent.with_browser(setup(on, ready));
                (agent, _) = run_turn(agent, "ls", no_permissions).await;
            }
            // What each prompt added to the conversation.
            let got: Vec<String> = match engine {
                Engine::Native => (0..3)
                    .map(|n| {
                        let messages = &mock.requests()[n].body["messages"];
                        messages.as_array().unwrap().last().unwrap().to_string()
                    })
                    .collect(),
                _ => received(engine, &dir),
            };
            let said: Vec<_> = got
                .iter()
                .map(|t| (t.contains(TOLD), t.contains(DISABLED)))
                .collect();
            assert_eq!(
                said,
                [(on && ready, !on), (false, false), (!on && ready, on)],
                "{at}: {got:?}"
            );
            if ready {
                let guide = &got[if on { 0 } else { 2 }];
                assert!(
                    guide.contains("`main-") && guide.contains("/task`"),
                    "{at}: {guide}"
                );
            }
        }
    }
}

#[tokio::test]
async fn old_chats_resumed_or_forked_while_off_hear_the_rule() {
    for engine in ENGINES {
        for fork in [false, true] {
            let dir = TempDir::new();
            let mock = MockProvider::start((0..3).map(|_| o_reply_text("a")).collect()).await;
            let mut agent = match engine {
                Engine::Native => agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass),
                _ => cli(engine, &dir),
            }
            .with_browser(Setup {
                on: false,
                state: State::NotInstalled,
            });
            agent.set_mode(Mode::Bypass);
            (agent, _) = run_turn(agent, "ls", no_permissions).await;
            if fork {
                agent.fork(None).unwrap();
            } else {
                agent = Agent::resume(agent.to_session(), agent.provider.clone());
            }
            agent.set_mode(Mode::Bypass);
            agent = agent.with_browser(setup(false, true));
            (agent, _) = run_turn(agent, "ls", no_permissions).await;
            run_turn(agent, "ls", no_permissions).await;
            let counts: Vec<_> = match engine {
                Engine::Native => mock
                    .requests()
                    .iter()
                    .map(|r| r.text().matches(DISABLED).count())
                    .collect(),
                _ => received(engine, &dir)
                    .iter()
                    .map(|t| t.matches(DISABLED).count())
                    .collect(),
            };
            assert_eq!(
                counts,
                [0, 1, usize::from(engine == Engine::Native)],
                "{engine:?}, fork={fork}"
            );
        }
    }
}

#[tokio::test]
async fn project_chat_gets_browser_instructions_for_its_sandbox() {
    for engine in ENGINES {
        for on in [true, false] {
            let dir = TempDir::new();
            main_checkout(dir.path());
            let mock = MockProvider::start(vec![o_reply_text("ok")]).await;
            let mut agent = match engine {
                Engine::Native => agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass),
                _ => cli(engine, &dir),
            }
            .with_browser(setup(on, true));
            agent.set_mode(Mode::Bypass);
            assert!(agent.local_read_only());
            run_turn(agent, "ls", no_permissions).await;
            let prompt = match engine {
                Engine::Native => mock.requests()[0].text(),
                _ => received(engine, &dir).remove(0),
            };
            let browser = prompt
                .rsplit_once("Browser: ")
                .unwrap()
                .1
                .split("</system-reminder>")
                .next()
                .unwrap();
            if engine == Engine::Codex {
                assert!(
                    browser.contains("read-only sandbox") && browser.contains("start_worktree")
                );
                assert!(!browser.contains("Full access") && !browser.contains("by name"));
            } else if on {
                assert!(
                    prompt.contains(TOLD)
                        && browser.contains("Do not change files in the checkout")
                );
                assert!(browser.contains("profileId") && browser.contains("Finish the space"));
            } else {
                assert!(prompt.contains(DISABLED) && browser.contains("by name"));
            }
        }
    }
}

#[tokio::test]
async fn scripts_ask_outside_full_access_and_the_guide_does_not() {
    for engine in ENGINES {
        for protected in [false, true] {
            for (command, mode, asks) in [
                ("true || ego-browser nodejs -e 1", Mode::Default, true),
                ("true || ego-browser nodejs -e 1", Mode::AcceptEdits, true),
                ("true || ego-browser nodejs -e 1", Mode::Bypass, false),
                ("ego-browser skill", Mode::Default, false),
            ] {
                let at = format!("{engine:?}, {mode:?}: {command}");
                let dir = TempDir::new();
                if protected {
                    main_checkout(dir.path());
                }
                let call = json!({ "command": command }).to_string();
                let mock = mock_calls(&[("bash", &call)]).await;
                let mut agent = match engine {
                    Engine::Native => agent(ApiKind::Openai, &mock.url, dir.path(), mode),
                    _ => cli(engine, &dir),
                };
                agent.set_mode(mode);
                let deny = |_: &str, _: &CancellationToken| Some(Decision::Deny);
                // Never run the installed CLI in tests. Scripts short-circuit above.
                if engine == Engine::Native && command == "ego-browser skill" {
                    continue;
                }
                let (_, events) = run_turn(agent, format!("run:{command}"), deny).await;
                if !asks {
                    assert!(
                        !events.iter().any(|e| e.starts_with("error:")),
                        "{at}: {events:?}"
                    );
                }
                assert_eq!(
                    asked(&events),
                    asks,
                    "{at}, protected={protected}: {events:#?}"
                );
            }
        }
    }
}

/// A chat that had the browser and becomes Project chat hears, with the same
/// message, how browser access changes and how much of each subscription is used (#468).
#[tokio::test]
async fn the_browser_and_the_usage_are_told_together() {
    use agentex_core::usage::{Board, Span, Subscription, Window, now};
    const USAGE: &str = "Subscription usage of the models";
    let editable = |on: bool| Permissions {
        local_edits: on,
        ..Default::default()
    };
    for engine in ENGINES {
        let dir = TempDir::new();
        main_checkout(dir.path());
        let claude = Subscription {
            api: ApiKind::ClaudeCode,
            program: "claude".into(),
        };
        let board = Board::default();
        let window = Window::new(None, Span::FiveHour, 40., Some(now() + 3600));
        board.finish_read(&claude, Ok(Some(vec![window])), now());
        let mock = MockProvider::start((0..3).map(|_| o_reply_text("a")).collect()).await;
        let mut agent = match engine {
            Engine::Native => agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass),
            _ => cli(engine, &dir),
        }
        .with_usage(board)
        .with_browser(setup(true, true));
        agent.set_mode(Mode::Bypass);
        for edits in [true, false, true] {
            agent = agent.with_permissions(editable(edits));
            (agent, _) = run_turn(agent, "ls", no_permissions).await;
        }
        let got: Vec<String> = match engine {
            Engine::Native => {
                let requests = mock.requests();
                // What each request adds to the one before.
                let sent = |n: usize| requests[n].body["messages"].as_array().unwrap().clone();
                let new = |n: usize| {
                    let from = if n == 0 { 0 } else { sent(n - 1).len() };
                    json!(sent(n)[from..]).to_string()
                };
                (0..3).map(new).collect()
            }
            _ => received(engine, &dir),
        };
        let said: Vec<_> = got
            .iter()
            .map(|t| (t.contains(TOLD), t.contains(LIFTED), t.contains(USAGE)))
            .collect();
        assert_eq!(
            said,
            [
                (true, false, false),
                (engine != Engine::Codex, engine == Engine::Codex, true),
                (true, false, false)
            ],
            "{engine:?}: {got:#?}"
        );
    }
}
