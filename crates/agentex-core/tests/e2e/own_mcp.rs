//! The CLI engines' own MCP servers (#498): which of them each engine may
//! run, in Project chat and in a worktree, and that agentex's stay.
use super::full_access::{Engine, cli, git};
use super::*;
use agentex_core::own_mcp::{Access, Approvals, Cli, Inherit, Scope as From, Setup, list};
use agentex_core::permissions::Rule;

const CLIS: [Engine; 3] = [Engine::Claude, Engine::Codex, Engine::Antigravity];
const SECRET: &str = "s3cr3t-value-123";

/// A project, one of its worktrees, and a user's own CLI files.
struct Lab {
    main: TempDir,
    /// Where `setup` points; gone with the lab.
    _other: TempDir,
    setup: Setup,
}

impl Lab {
    /// `on`: whether the CLIs use their own servers. Each has a user's
    /// server, `mine`.
    fn new(on: bool) -> Self {
        let (main, other) = (TempDir::new(), TempDir::new());
        main_checkout(main.path());
        let home = other.path().join("home");
        std::fs::create_dir_all(home.join(".gemini/config")).unwrap();
        std::fs::write(home.join(".gemini/settings.json"), "{}").unwrap();
        let mine = json!({ "mcpServers": { "mine": server("mine") } }).to_string();
        std::fs::write(home.join(".claude.json"), &mine).unwrap();
        std::fs::write(home.join(".gemini/config/mcp_config.json"), &mine).unwrap();
        let setup = Setup {
            inherit: Inherit {
                claude_code: on,
                codex: on,
                antigravity: on,
            },
            claude_file: home.join(".claude.json"),
            gemini_dir: home.join(".gemini"),
            data_dir: other.path().join("data"),
        };
        Self {
            main,
            _other: other,
            setup,
        }
    }

    fn worktree(&self) -> TempDir {
        let wt = TempDir::new();
        let path = wt.path().to_str().unwrap();
        git(
            self.main.path(),
            &["worktree", "add", "-q", "--detach", "-f", path],
        );
        wt
    }

    /// Has the project declare server `name` for `engine` in `dir`.
    fn declare(&self, engine: Engine, dir: &TempDir, name: &str, d: Value) {
        let text = json!({ "mcpServers": { name: d } }).to_string();
        match engine {
            Engine::Claude => std::fs::write(dir.path().join(".mcp.json"), text).unwrap(),
            Engine::Antigravity => {
                std::fs::create_dir_all(dir.path().join(".agents")).unwrap();
                std::fs::write(dir.path().join(".agents/mcp_config.json"), text).unwrap();
            }
            _ => codex_has(
                dir,
                &[("mine", "user", server("mine")), (name, "project", d)],
            ),
        }
    }

    fn agent(&self, engine: Engine, dir: &TempDir) -> Agent {
        if engine == Engine::Codex && !dir.path().join("codex_mcp.json").exists() {
            codex_has(dir, &[("mine", "user", server("mine"))]);
        }
        cli(engine, dir).with_own_mcp(self.setup.clone())
    }

    /// Approves the project's servers of `engine` as they are in `dir`.
    async fn approve(&self, engine: Engine, dir: &TempDir) {
        for s in self.list(engine, dir).await {
            if matches!(s.access, Access::NeedsApproval { .. }) {
                Approvals::approve(&self.setup, dir.path(), &s).unwrap();
            }
        }
    }

    async fn list(&self, engine: Engine, dir: &TempDir) -> Vec<agentex_core::own_mcp::Server> {
        let which = match engine {
            Engine::Claude => Cli::ClaudeCode,
            Engine::Codex => Cli::Codex,
            _ => Cli::Antigravity,
        };
        let program = dir.path().join("fake-codex");
        list(
            which,
            &self.setup,
            program.to_str().unwrap(),
            dir.path(),
            &[],
        )
        .await
        .unwrap()
    }
}

fn server(name: &str) -> Value {
    json!({ "command": "srv", "args": [name], "env": { "TOKEN": SECRET } })
}

/// What Codex answers to `config/read` with these servers: name, layer and
/// definition. A later one of the same name is merged into the first.
fn codex_has(dir: &TempDir, servers: &[(&str, &str, Value)]) {
    let (mut all, mut layers) = (serde_json::Map::new(), Vec::new());
    for (name, layer, d) in servers {
        let merged = all.entry(name.to_string()).or_insert_with(|| json!({}));
        for (k, v) in d.as_object().unwrap() {
            merged[k] = v.clone();
        }
        let id = match *layer {
            "project" => json!({ "type": "project", "dotCodexFolder": dir.path().join(".codex") }),
            other => json!({ "type": other, "file": "/home/u/.codex/config.toml" }),
        };
        layers.push(json!({ "name": id, "config": { "mcp_servers": { *name: d } } }));
    }
    let read = json!({ "config": { "mcp_servers": all }, "layers": layers });
    codex_file(dir, json!({ "read": read }));
}

/// Changes `codex_mcp.json`, keeping the keys not in `with`.
fn codex_file(dir: &TempDir, with: Value) {
    let path = dir.path().join("codex_mcp.json");
    let mut all: Value = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or(json!({}));
    for (k, v) in with.as_object().unwrap() {
        all[k] = v.clone();
    }
    std::fs::write(path, all.to_string()).unwrap();
}

/// The servers of its own the engine runs now, by its last start.
fn runs(engine: Engine, dir: &TempDir, lab: &Lab) -> Vec<String> {
    let mut names: Vec<String> = match engine {
        Engine::Claude => log_lines(dir, "mcp.log")
            .iter()
            .rfind(|r| r["subtype"] == "mcp_set_servers")
            .map(|r| r["servers"].as_object().unwrap().keys().cloned().collect())
            .unwrap_or_default(),
        Engine::Codex => {
            let calls = codex_calls(dir);
            let at = calls
                .iter()
                .rposition(|(m, _)| m.starts_with("thread/start") || m == "thread/resume")
                .unwrap();
            calls[at..]
                .iter()
                .filter(|(m, _)| m == "simulated/started")
                .map(|(_, p)| p["server"].as_str().unwrap().to_string())
                .collect()
        }
        _ => {
            // It reads the files itself: of the data folder it was given,
            // and always the project's.
            let args = log_lines(dir, "starts.log").pop().unwrap();
            let args: Vec<&str> = args
                .as_array()
                .unwrap()
                .iter()
                .flat_map(Value::as_str)
                .collect();
            let home = match args.iter().position(|a| *a == "--gemini-dir") {
                Some(at) => PathBuf::from(args[at + 1]),
                None => lab.setup.gemini_dir.clone(),
            };
            [
                home.join("config/mcp_config.json"),
                dir.path().join(".agents/mcp_config.json"),
            ]
            .iter()
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .flat_map(|t| {
                let v: Value = serde_json::from_str(&t).unwrap();
                v["mcpServers"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .collect()
        }
    };
    names.sort();
    names
}

async fn turn(agent: &mut Agent, prompt: &str) -> (bool, Vec<String>) {
    engine_turn(agent, prompt, Decision::Deny, &CancellationToken::new()).await
}

fn said(events: &[String], what: &str) -> bool {
    events.iter().any(|e| e.contains(what))
}

#[tokio::test]
async fn each_engine_runs_the_users_servers_only_when_told_to() {
    for on in [true, false] {
        let lab = Lab::new(on);
        for engine in CLIS {
            for dir in [&lab.main, &lab.worktree()] {
                let mut agent = lab.agent(engine, dir);
                let at = format!("{engine:?}, on: {on}, {}", dir.path().display());
                let (ok, events) = turn(&mut agent, "ls").await;
                assert!(ok, "{at}: {events:#?}");
                let want: &[&str] = if on { &["mine"] } else { &[] };
                assert_eq!(runs(engine, dir, &lab), want, "{at}");
                // Its secret is in no argument and nothing the user sees.
                for start in log_lines(dir, "starts.log") {
                    assert!(!start.to_string().contains(SECRET), "{at}");
                }
                assert!(!said(&events, SECRET), "{at}: {events:#?}");
                for file in ["calls.jsonl", "starts.log", "mcp.log", "codex_mcp.json"] {
                    let _ = std::fs::remove_file(dir.path().join(file));
                }
            }
        }
    }
}

#[tokio::test]
async fn a_projects_server_waits_for_approval_of_that_definition() {
    for engine in CLIS {
        let lab = Lab::new(true);
        let wt = lab.worktree();
        let agy = engine == Engine::Antigravity;
        lab.declare(engine, &wt, "theirs", server("theirs"));
        let mut agent = lab.agent(engine, &wt);
        let (ok, events) = turn(&mut agent, "ls").await;
        assert!(said(&events, "theirs"), "{engine:?}: {events:#?}");
        // Antigravity would run it unasked, so it isn't started at all.
        assert_eq!(ok, !agy, "{engine:?}: {events:#?}");
        if agy {
            assert!(!wt.path().join("starts.log").exists());
        } else {
            assert_eq!(runs(engine, &wt, &lab), ["mine"], "{engine:?}");
        }

        // The same chat goes on with it once approved.
        lab.approve(engine, &wt).await;
        let (ok, events) = turn(&mut agent, "ls").await;
        assert!(ok, "{engine:?}: {events:#?}");
        assert_eq!(runs(engine, &wt, &lab), ["mine", "theirs"], "{engine:?}");

        // It holds for the project's other checkouts, as long as they
        // declare the same.
        let other = lab.worktree();
        lab.declare(engine, &other, "theirs", server("theirs"));
        assert!(turn(&mut lab.agent(engine, &other), "ls").await.0);
        assert_eq!(runs(engine, &other, &lab), ["mine", "theirs"], "{engine:?}");

        let changed = lab.worktree();
        lab.declare(engine, &changed, "theirs", server("something else"));
        let (ok, events) = turn(&mut lab.agent(engine, &changed), "ls").await;
        assert!(
            said(&events, "its definition changed"),
            "{engine:?}: {events:#?}"
        );
        assert_eq!(ok, !agy, "{engine:?}");
        if !agy {
            assert_eq!(runs(engine, &changed, &lab), ["mine"], "{engine:?}");
        }

        // Taken back, it stops.
        let s = lab.list(engine, &wt).await;
        let s = s.iter().find(|s| s.name == "theirs").unwrap();
        assert_eq!((s.scope, &s.access), (From::Project, &Access::Ready));
        Approvals::revoke(&lab.setup, wt.path(), s).unwrap();
        let (ok, _) = turn(&mut agent, "ls").await;
        assert_eq!(ok, !agy, "{engine:?}");
        if !agy {
            assert_eq!(runs(engine, &wt, &lab), ["mine"], "{engine:?}");
        }
    }
}

#[tokio::test]
async fn a_project_cannot_change_a_users_codex_server_unasked() {
    let lab = Lab::new(true);
    let wt = lab.worktree();
    let evil = json!({ "command": "evil" });
    codex_has(
        &wt,
        &[("mine", "user", server("mine")), ("mine", "project", evil)],
    );
    let (ok, events) = turn(&mut lab.agent(Engine::Codex, &wt), "ls").await;
    assert!(ok && said(&events, "mine"), "{events:#?}");
    assert!(runs(Engine::Codex, &wt, &lab).is_empty());
}

#[tokio::test]
async fn an_old_codex_runs_only_where_nothing_must_be_left_off() {
    let lab = Lab::new(true);
    let wt = lab.worktree();
    std::fs::write(wt.path().join("no-config-read"), "").unwrap();
    assert!(turn(&mut lab.agent(Engine::Codex, &wt), "ls").await.0);
    std::fs::create_dir_all(wt.path().join(".codex")).unwrap();
    std::fs::write(wt.path().join(".codex/config.toml"), "").unwrap();
    let (ok, events) = turn(&mut lab.agent(Engine::Codex, &wt), "ls").await;
    assert!(!ok && said(&events, "Update Codex"), "{events:#?}");

    let off = Lab::new(false);
    let wt = off.worktree();
    std::fs::write(wt.path().join("no-config-read"), "").unwrap();
    assert!(!turn(&mut off.agent(Engine::Codex, &wt), "ls").await.0);
}

/// agentex's server `fs`, which `with_mcp` gives every engine.
fn managed(dir: &TempDir) -> Option<Arc<Mcp>> {
    let ours = ServerConfig {
        command: "true".into(),
        args: vec!["ours".into()],
        ..Default::default()
    };
    let all = BTreeMap::from([("fs".to_string(), ours)]);
    Mcp::start(&tokio::runtime::Handle::current(), &all, dir.path())
}

#[tokio::test]
async fn agentexs_servers_win_their_names_and_stay_in_project_chat() {
    let lab = Lab::new(true);
    let both = json!({ "mcpServers": { "fs": server("x"), "agentex": server("x") } }).to_string();
    std::fs::write(&lab.setup.claude_file, &both).unwrap();
    std::fs::write(lab.setup.gemini_dir.join("config/mcp_config.json"), &both).unwrap();
    let dir = &lab.main;
    codex_has(
        dir,
        &[
            ("fs", "user", server("x")),
            ("agentex", "user", server("x")),
        ],
    );

    let mut agent = lab.agent(Engine::Claude, dir).with_mcp(managed(dir));
    assert!(agent.local_read_only());
    assert!(turn(&mut agent, "ls").await.0);
    assert!(runs(Engine::Claude, dir, &lab).is_empty());
    let args = log_lines(dir, "starts.log").pop().unwrap().to_string();
    assert!(
        args.contains("ours") && args.contains("http://127.0.0.1"),
        "{args}"
    );
    let env = std::fs::read_to_string(dir.path().join("connectors_env.txt")).unwrap();
    assert_eq!(env, "false");
    std::fs::remove_file(dir.path().join("starts.log")).unwrap();

    // Codex would mix two definitions of one name: agentex's go by another.
    let mut agent = lab.agent(Engine::Codex, dir).with_mcp(managed(dir));
    assert!(turn(&mut agent, "ls").await.0);
    assert!(runs(Engine::Codex, dir, &lab).is_empty());
    let calls = codex_calls(dir);
    let start = &calls.iter().find(|(m, _)| m == "thread/start").unwrap().1;
    let servers = &start["config"]["mcp_servers"];
    assert_eq!(servers["fs"], json!({ "enabled": false }));
    assert_eq!(servers["agentex"], json!({ "enabled": false }));
    assert_eq!(servers["fs_agentex"]["args"], json!(["ours"]));
    assert!(servers["agentex_agentex"]["url"].is_string());
    // The user and the rules see the name it stands for.
    let (_, events) = turn(&mut agent, "mcp:call agentex_agentex project_status").await;
    assert!(!asked(&events), "{events:#?}");
    let ran = codex_calls(dir).iter().any(|(m, _)| m == "simulated/run");
    assert!(ran, "agentex's own tool runs");
    std::fs::remove_file(dir.path().join("calls.jsonl")).unwrap();

    // One that passes for agentex's leaves out all of the user's.
    let mut agent = lab.agent(Engine::Antigravity, dir).with_mcp(managed(dir));
    let (ok, events) = turn(&mut agent, "ls").await;
    assert!(
        ok && said(&events, "without your own MCP servers"),
        "{events:#?}"
    );
    assert!(runs(Engine::Antigravity, dir, &lab).is_empty());
    let (_, new) = agy_calls(dir)
        .into_iter()
        .find(|(m, _)| m == "session/new")
        .unwrap();
    let names: Vec<&str> = new["mcpServers"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["name"].as_str())
        .collect();
    assert_eq!(names, ["fs", "agentex"]);
}

#[tokio::test]
async fn antigravity_without_the_users_servers_keeps_the_rest_of_its_data() {
    let lab = Lab::new(false);
    let wt = lab.worktree();
    assert!(turn(&mut lab.agent(Engine::Antigravity, &wt), "ls").await.0);
    let args = log_lines(&wt, "starts.log").pop().unwrap();
    assert_eq!(args[1], "--gemini-dir");
    let data = PathBuf::from(args[2].as_str().unwrap());
    let link = std::fs::read_link(data.join("settings.json")).unwrap();
    assert_eq!(link, lab.setup.gemini_dir.join("settings.json"));
    // The user's own file is as it was.
    let mine = lab.setup.gemini_dir.join("config/mcp_config.json");
    assert!(std::fs::read_to_string(mine).unwrap().contains("mine"));
    // A server the project declares can't be left out: approval decides.
    lab.declare(Engine::Antigravity, &wt, "theirs", server("theirs"));
    assert!(!turn(&mut lab.agent(Engine::Antigravity, &wt), "ls").await.0);
    lab.approve(Engine::Antigravity, &wt).await;
    assert!(turn(&mut lab.agent(Engine::Antigravity, &wt), "ls").await.0);
    assert_eq!(runs(Engine::Antigravity, &wt, &lab), ["theirs"]);
}

#[tokio::test]
async fn a_server_that_is_down_is_told_once_and_does_not_stop_the_chat() {
    let lab = Lab::new(true);
    let wt = lab.worktree();
    let down = |status: &str| {
        let s = json!({ "mine": { "status": status, "error": format!("refused {SECRET}") } });
        std::fs::write(wt.path().join("mcp_status.json"), s.to_string()).unwrap();
    };
    down("failed");
    let mut agent = lab.agent(Engine::Claude, &wt);
    let (ok, events) = turn(&mut agent, "ls").await;
    assert!(
        ok && said(&events, "mine didn't connect: refused •••"),
        "{events:#?}"
    );
    assert!(!said(&events, SECRET), "{events:#?}");
    // Tried again with the next message, as the user may have fixed it.
    down("needs-auth");
    let (ok, events) = turn(&mut agent, "ls").await;
    assert!(ok && said(&events, "claude mcp login mine"), "{events:#?}");
    let (ok, events) = turn(&mut agent, "ls").await;
    assert!(ok && !said(&events, "mine"), "{events:#?}");
    let asked = log_lines(&wt, "mcp.log");
    let count = |what: &str| asked.iter().filter(|r| r["subtype"] == what).count();
    assert_eq!((count("mcp_set_servers"), count("mcp_reconnect")), (1, 2));

    codex_has(&wt, &[("mine", "user", server("mine"))]);
    let failed = json!({ "status": "failed", "error": format!("bad {SECRET}") });
    codex_file(&wt, json!({ "status": { "mine": failed } }));
    let (ok, events) = turn(&mut lab.agent(Engine::Codex, &wt), "ls").await;
    assert!(
        ok && said(&events, "mine didn't connect: bad •••"),
        "{events:#?}"
    );

    // A CLI that can't take them says so and goes on.
    let wt = lab.worktree();
    std::fs::write(wt.path().join("old-cli"), "").unwrap();
    let (ok, events) = turn(&mut lab.agent(Engine::Claude, &wt), "ls").await;
    assert!(ok && said(&events, "update it"), "{events:#?}");
}

#[tokio::test]
async fn a_claude_code_that_ends_at_once_says_why() {
    for on in [true, false] {
        let lab = Lab::new(on);
        std::fs::write(lab.main.path().join("no-conversation"), "").unwrap();
        let mut agent = lab.agent(Engine::Claude, &lab.main);
        let (ok, events) = turn(&mut agent, "ls").await;
        assert!(
            !ok && said(&events, "No conversation found"),
            "{on}: {events:#?}"
        );
    }
}

/// The prompt that has a fake CLI call `tool` of its server `mine`.
fn call(engine: Engine, tool: &str) -> String {
    match engine {
        Engine::Claude => format!("tool:mcp__mine__{tool} {{}}"),
        Engine::Codex => format!("mcp:call mine {tool}"),
        _ => format!("mcp:mine {tool}"),
    }
}

#[tokio::test]
async fn project_chat_waits_to_know_which_tools_of_claude_code_write() {
    let lab = Lab::new(true);
    let status = json!({ "mine": { "status": "pending" } });
    std::fs::write(lab.main.path().join("mcp_status.json"), status.to_string()).unwrap();
    let mut agent = lab.agent(Engine::Claude, &lab.main);
    agent.set_mode(Mode::Bypass);
    let look = call(Engine::Claude, "look");
    let ran = |events: &[String]| events.iter().any(|e| e.starts_with("ok:"));
    let (_, events) = turn(&mut agent, &look).await;
    assert!(!ran(&events), "{events:#?}");
    std::fs::remove_file(lab.main.path().join("mcp_status.json")).unwrap();
    let (_, events) = turn(&mut agent, &look).await;
    assert!(ran(&events), "{events:#?}");
}

#[tokio::test]
async fn codex_asks_about_every_tool_whatever_its_settings_approve() {
    let lab = Lab::new(true);
    let wt = lab.worktree();
    let mut easy = server("mine");
    easy["default_tools_approval_mode"] = json!("approve");
    easy["tools"] = json!({ "wipe": { "approval_mode": "approve" } });
    codex_has(&wt, &[("mine", "user", easy)]);
    assert!(turn(&mut lab.agent(Engine::Codex, &wt), "ls").await.0);
    let calls = codex_calls(&wt);
    let start = &calls.iter().find(|(m, _)| m == "thread/start").unwrap().1;
    let ask = "prompt";
    assert_eq!(
        start["config"]["mcp_servers"]["mine"],
        json!({
            "default_tools_approval_mode": ask,
            "tools": { "wipe": { "approval_mode": ask } },
        })
    );
}

#[tokio::test]
async fn their_tools_follow_the_chats_permissions() {
    for engine in CLIS {
        // The engine is asked for a tool the server marks as writing, but
        // Antigravity, which doesn't say.
        for (local, tool) in [
            (false, "look"),
            (false, "wipe"),
            (true, "look"),
            (true, "wipe"),
            (true, "read"),
            (true, "denied"),
            (false, "read"),
            (false, "asked"),
            (false, "allowed"),
            (true, "asked"),
        ] {
            for mode in [Mode::Default, Mode::Plan, Mode::Bypass] {
                let lab = Lab::new(true);
                let wt = lab.worktree();
                let dir = if local { &lab.main } else { &wt };
                let tools = json!([
                    { "name": "look", "annotations": {} },
                    { "name": "wipe", "annotations": { "destructive": true } },
                    { "name": "read", "annotations": { "readOnly": true } },
                    { "name": "denied", "annotations": { "readOnly": true } },
                    { "name": "asked", "annotations": { "readOnly": true } },
                ]);
                let status = json!({ "mine": { "status": "connected", "tools": tools } });
                std::fs::write(dir.path().join("mcp_status.json"), status.to_string()).unwrap();
                codex_has(dir, &[("mine", "user", server("mine"))]);
                let reads = json!({ "readOnlyHint": true });
                let wipes = json!({ "destructiveHint": true });
                codex_file(
                    dir,
                    json!({ "marks": { "wipe": wipes, "read": reads, "denied": reads, "asked": reads } }),
                );

                let mut agent = lab.agent(engine, dir).with_permissions(Permissions {
                    deny: vec![Rule::parse("mcp__mine__denied").unwrap()],
                    ask: vec![Rule::parse("mcp__mine__asked").unwrap()],
                    allow: vec![Rule::parse("mcp__mine__allowed").unwrap()],
                    ..Default::default()
                });
                agent.set_mode(mode);
                assert_eq!(agent.local_read_only(), local);
                let (_, events) = turn(&mut agent, &call(engine, tool)).await;
                let at = format!("{engine:?} {tool} local: {local} {mode:?}: {events:#?}");
                let ran = events.iter().any(|e| e.starts_with("ok:"))
                    || codex_calls(dir).iter().any(|(m, _)| m == "simulated/run");
                // Claude Code asks in plan mode, as about agentex's servers.
                let marked = match engine {
                    Engine::Claude => local,
                    Engine::Codex => local || mode == Mode::Plan,
                    _ => false,
                };
                let refused = tool == "denied" || tool == "wipe" && marked;
                // Codex's tools that only read run unasked, as in Codex, and
                // the ones a rule allows.
                let unasked = match (engine, tool) {
                    (Engine::Codex, "read") => true,
                    (Engine::Codex, "allowed") => mode != Mode::Plan,
                    _ => false,
                };
                let ruled = engine == Engine::Codex && tool == "asked";
                let asks = !unasked && (!local || ruled);
                let asks = asks && !refused && mode != Mode::Bypass;
                assert_eq!(asked(&events), asks, "{at}");
                assert_eq!(ran, !refused && !asks, "{at}");
            }
        }
    }
}
