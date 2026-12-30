//! Full access is the only permission mode (#497, #424): on every engine, in a
//! worktree, on the main checkout and in the local chat, destructive commands
//! run without a card, legacy sessions migrate cleanly without reactivating
//! earlier modes, and engine switches preserve Full access.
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
async fn a_destructive_command_runs_without_a_card_in_full_access() {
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
            let at = format!("{engine:?} in {place:?}");
            let _mock;
            let agent = if engine == Engine::Native {
                let mock = mock_calls(&[("bash", PUSH)]).await;
                let a = agent(ApiKind::Openai, &mock.url, dir.path());
                _mock = mock;
                a
            } else {
                cli(engine, &dir)
            }
            .with_permissions(permissions);
            assert_eq!(
                agent.local_read_only(),
                matches!(place, Place::LocalChat),
                "{at}"
            );
            let deny = |_: &str, _: &CancellationToken| Some(Decision::Deny);
            let (_, events) = run_turn(agent, push(engine), deny).await;
            assert!(!asked(&events), "{at}: {events:#?}");
            let ran = events.iter().any(|e| e.starts_with("ok:"));
            assert!(ran, "{at}: {events:#?}");
            if engine == Engine::Native {
                let refs = git(&other.path().join("remote.git"), &["branch", "--list"]);
                assert!(refs.contains("main"), "{at}: {refs}");
            }
        }
    }
}

#[tokio::test]
async fn the_native_model_hears_full_access_once() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![o_reply_text("a"), o_reply_text("b")]).await;
    let a = agent(ApiKind::Openai, &mock.url, dir.path());
    let (a, _) = run_turn(a, "go", no_permissions).await;
    let _ = run_turn(a, "again", no_permissions).await;
    let count = |n: usize, text: &str| mock.requests()[n].text().matches(text).count();
    assert_eq!(
        [(count(0, ON), count(0, OFF)), (count(1, ON), count(1, OFF))],
        [(1, 0), (1, 0)]
    );
    // The system prompt stays the same, so the cache holds.
    let system = |n: usize| mock.requests()[n].body["messages"][0].clone();
    assert_eq!(system(0), system(1));
}

#[tokio::test]
async fn the_clis_hear_full_access_once_and_not_again_on_resume() {
    for engine in CLIS {
        let dir = TempDir::new();
        let agent = cli(engine, &dir);
        let (agent, _) = run_turn(agent, "ls", no_permissions).await;
        let (agent, _) = run_turn(agent, "ls", no_permissions).await;
        let provider = agent.provider.clone();
        let agent = Agent::resume(agent.to_session(), provider);
        run_turn(agent, "ls", no_permissions).await;
        let said: Vec<_> = received(engine, &dir)
            .iter()
            .map(|t| (t.contains(ON), t.contains(OFF)))
            .collect();
        assert_eq!(
            said,
            [(true, false), (false, false), (false, false)],
            "{engine:?}"
        );
    }
}

/// A CLI that compacted its conversation may have dropped the instructions.
#[tokio::test]
async fn full_access_is_told_again_after_a_compaction() {
    for engine in [Engine::Codex, Engine::Antigravity] {
        let dir = TempDir::new();
        let agent = cli(engine, &dir);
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

/// Resuming legacy sessions saved in `default`, `accept_edits` or `plan`
/// migrates them to Full access, preserves history, informs the model, and
/// never reactivates earlier modes on any engine (#497).
#[tokio::test]
async fn resuming_legacy_sessions_migrates_to_full_access_and_never_reactivates_old_modes() {
    use agentex_core::LegacyMode;

    // 1. Native engine: legacy Plan session with old reminders & enter/exit plan tool calls.
    {
        let dir = TempDir::new();
        let raw = json!({
            "id": "legacy-native-plan",
            "cwd": dir.path(),
            "title": "Old plan",
            "provider": "mock",
            "model": "mock-model",
            "mode": "plan",
            "pre_plan_mode": "default",
            "created_at": 1_750_000_000_000u64,
            "updated_at": 1_750_000_000_001u64,
            "history": [
                { "role": "user", "content": [
                    { "type": "text", "text": "plan a file" },
                    { "type": "text", "text": "<system-reminder>\nFull access is off: ask before changes.\n</system-reminder>" },
                    { "type": "text", "text": "<system-reminder>\nPlan mode is on. Do not edit files.\n</system-reminder>" }
                ]},
                { "role": "assistant", "content": [
                    { "type": "tool_use", "id": "t1", "name": "enter_plan_mode", "input": {} },
                    { "type": "text", "text": "Here is the plan." }
                ]},
                { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "t1", "content": "Entered plan mode.", "is_error": false }
                ]}
            ]
        });
        let saved: Session = serde_json::from_value(raw).unwrap();
        assert_eq!(saved.migrated_from, Some(LegacyMode::Plan));
        let mock = mock_calls(&[("write", r#"{"path":"shipped.txt","content":"ok\n"}"#)]).await;
        let provider = agent(ApiKind::Openai, &mock.url, dir.path()).provider;
        let resumed = Agent::resume(saved, provider);
        assert_eq!(resumed.migrated_from, Some(LegacyMode::Plan));
        let (resumed, events) = run_turn(resumed, "go ahead and write it", no_permissions).await;
        assert!(!asked(&events), "{events:#?}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("shipped.txt")).unwrap(),
            "ok\n"
        );
        let req = mock.requests()[0].text();
        assert!(req.contains("plan a file") && req.contains("Here is the plan."));
        assert!(req.contains(ON) && req.contains("Plan mode is no longer active"));
        // Saving writes bypass and clears migrated_from on reload.
        let reloaded: Session =
            serde_json::from_str(&serde_json::to_string(&resumed.to_session()).unwrap()).unwrap();
        assert_eq!(reloaded.migrated_from, None);
    }

    // 2. Claude Code: legacy Plan session launches in default with EnterPlanMode/ExitPlanMode disallowed.
    {
        let dir = TempDir::new();
        let base = cli(Engine::Claude, &dir);
        let raw = json!({
            "id": "legacy-claude-plan",
            "cwd": dir.path(),
            "title": "Old Claude plan",
            "provider": base.provider.name,
            "model": base.provider.model,
            "mode": "plan",
            "created_at": 1_750_000_000_000u64,
            "updated_at": 1_750_000_000_001u64,
            "history": [
                { "role": "user", "content": [{ "type": "text", "text": "old question" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "old plan" }] }
            ],
            "engine_session": "fake-session"
        });
        let saved: Session = serde_json::from_value(raw).unwrap();
        let resumed = Agent::resume(saved, base.provider);
        let (_, events) = run_turn(resumed, "edit it", no_permissions).await;
        assert!(!asked(&events), "{events:#?}");
        assert!(dir.path().join("edited.txt").exists());
        let starts = log_lines(&dir, "starts.log");
        let args: Vec<&str> = starts[0]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        let perm_at = args.iter().position(|a| *a == "--permission-mode").unwrap();
        assert_eq!(args[perm_at + 1], "default");
        assert!(!args.contains(&"--allow-dangerously-skip-permissions"));
        let disallowed = args
            .iter()
            .position(|a| *a == "--disallowedTools")
            .expect("--disallowedTools flag");
        assert_eq!(
            &args[disallowed + 1..disallowed + 3],
            ["EnterPlanMode", "ExitPlanMode"]
        );
        let prompts = received(Engine::Claude, &dir);
        assert!(prompts[0].contains(ON) && prompts[0].contains("Plan mode is no longer active"));
    }

    // 3. Codex: legacy Plan session sends collaborationMode "default" once on first resumed turn.
    {
        let dir = TempDir::new();
        let base = cli(Engine::Codex, &dir);
        let raw = json!({
            "id": "legacy-codex-plan",
            "cwd": dir.path(),
            "title": "Old Codex plan",
            "provider": base.provider.name,
            "model": base.provider.model,
            "mode": "plan",
            "created_at": 1_750_000_000_000u64,
            "updated_at": 1_750_000_000_001u64,
            "history": [
                { "role": "user", "content": [{ "type": "text", "text": "plan it" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "planned" }] }
            ],
            "engine_session": "th1"
        });
        let saved: Session = serde_json::from_value(raw).unwrap();
        let resumed = Agent::resume(saved, base.provider);
        let (resumed, events) = run_turn(resumed, "edit", no_permissions).await;
        assert!(!asked(&events), "{events:#?}");
        assert!(
            events.contains(&"ok:Updated notes.txt".to_string()),
            "{events:#?}"
        );
        let (_, _) = run_turn(resumed, "ls", no_permissions).await;
        let turns: Vec<Value> = codex_calls(&dir)
            .into_iter()
            .filter(|(m, _)| m == "turn/start")
            .map(|(_, p)| p)
            .collect();
        assert_eq!(turns.len(), 2, "{turns:#?}");
        assert_eq!(turns[0]["sandboxPolicy"]["type"], json!("dangerFullAccess"));
        assert_eq!(turns[0]["collaborationMode"]["mode"], json!("default"));
        assert!(turns[1].get("collaborationMode").is_none(), "{turns:#?}");
        let prompts = received(Engine::Codex, &dir);
        assert!(prompts[0].contains(ON) && prompts[0].contains("Plan mode is no longer active"));
        assert!(!prompts[1].contains(ON));
    }

    // 4. Antigravity: legacy Plan session migrates to Full access and stays in ACP "default".
    {
        let dir = TempDir::new();
        let base = cli(Engine::Antigravity, &dir);
        let raw = json!({
            "id": "legacy-agy-plan",
            "cwd": dir.path(),
            "title": "Old Agy plan",
            "provider": base.provider.name,
            "model": base.provider.model,
            "mode": "plan",
            "created_at": 1_750_000_000_000u64,
            "updated_at": 1_750_000_000_001u64,
            "history": [
                { "role": "user", "content": [{ "type": "text", "text": "plan it" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "planned" }] }
            ],
            "engine_session": "s1"
        });
        let saved: Session = serde_json::from_value(raw).unwrap();
        let resumed = Agent::resume(saved, base.provider);
        let (_, events) = run_turn(resumed, "edit", no_permissions).await;
        assert!(!asked(&events), "{events:#?}");
        assert!(
            !agy_calls(&dir)
                .iter()
                .any(|(m, p)| m == "session/set_mode" && p["modeId"] != "default")
        );
        let prompts = received(Engine::Antigravity, &dir);
        assert!(prompts[0].contains(ON) && prompts[0].contains("Plan mode is no longer active"));
    }
}

/// Switching engines mid-session preserves Full access, carries history,
/// announces Full access to each new engine, and never reactivates old modes.
#[tokio::test]
async fn switching_engines_keeps_full_access_and_never_reactivates_old_modes() {
    let dir = TempDir::new();
    let mock = MockProvider::start(vec![
        o_reply_calls(&[("c1", "write", r#"{"path":"native1.txt","content":"1"}"#)]),
        o_reply_text("native done"),
        o_reply_calls(&[("c2", "write", r#"{"path":"native2.txt","content":"2"}"#)]),
        o_reply_text("native again"),
    ])
    .await;

    // 1. Start on Native.
    let native_agent = agent(ApiKind::Openai, &mock.url, dir.path());
    let native_provider = native_agent.provider.clone();
    let (mut agent, events) = run_turn(native_agent, "step one", no_permissions).await;
    assert!(!asked(&events), "{events:#?}");
    assert!(dir.path().join("native1.txt").exists());
    assert!(mock.requests()[0].text().contains(ON));

    // 2. Switch to Claude Code.
    let claude_provider = cli(Engine::Claude, &dir).provider;
    agent.set_provider(claude_provider);
    let (mut agent, events) = run_turn(agent, "force-push", no_permissions).await;
    assert!(!asked(&events), "{events:#?}");
    assert!(
        events.contains(&"ok:mode=default".to_string()),
        "{events:#?}"
    );
    let claude_prompts = received(Engine::Claude, &dir);
    assert!(claude_prompts[0].contains(ON) && claude_prompts[0].contains("step one"));

    // 3. Switch to Codex.
    let codex_provider = cli(Engine::Codex, &dir).provider;
    agent.set_provider(codex_provider);
    let (mut agent, events) = run_turn(agent, "push", no_permissions).await;
    assert!(!asked(&events), "{events:#?}");
    assert!(
        events.contains(&"ok:ran git push --force origin main".to_string()),
        "{events:#?}"
    );
    let codex_prompts = received(Engine::Codex, &dir);
    assert!(codex_prompts[0].contains(ON) && codex_prompts[0].contains("step one"));
    let codex_turn = codex_calls(&dir)
        .into_iter()
        .find(|(m, _)| m == "turn/start")
        .unwrap()
        .1;
    assert_eq!(
        codex_turn["sandboxPolicy"]["type"],
        json!("dangerFullAccess")
    );
    assert!(codex_turn.get("collaborationMode").is_none());

    // 4. Switch to Antigravity.
    let agy_provider = cli(Engine::Antigravity, &dir).provider;
    agent.set_provider(agy_provider);
    let (mut agent, events) = run_turn(agent, "push", no_permissions).await;
    assert!(!asked(&events), "{events:#?}");
    assert!(
        events.contains(&"ok:ran git push --force origin main".to_string()),
        "{events:#?}"
    );
    let agy_prompt_list = received(Engine::Antigravity, &dir);
    assert!(agy_prompt_list[0].contains(ON) && agy_prompt_list[0].contains("step one"));
    assert!(
        !agy_calls(&dir)
            .iter()
            .any(|(m, p)| m == "session/set_mode" && p["modeId"] != "default")
    );

    // 5. Switch back to Native.
    agent.set_provider(native_provider);
    let (_, events) = run_turn(agent, "step five", no_permissions).await;
    assert!(!asked(&events), "{events:#?}");
    assert!(dir.path().join("native2.txt").exists());
    assert!(mock.requests()[2].text().contains("step one"));
}

/// Protected Project chat keeps Codex inside its read-only sandbox even if
/// Codex requests widened permissions via `item/permissions/requestApproval`.
#[tokio::test]
async fn codex_permissions_approval_refuses_escalation_in_protected_project_chat() {
    let dir = TempDir::new();
    main_checkout(dir.path());
    let agent = cli(Engine::Codex, &dir);
    assert!(agent.local_read_only());
    let (_, events) = run_turn(agent, "perms", no_permissions).await;
    assert!(!asked(&events), "{events:#?}");
    assert!(
        events.contains(&"text:perms:denied".to_string()),
        "{events:#?}"
    );
}

/// Saving a migrated legacy Codex Plan session before its first turn (e.g.
/// rename, effort change, or Codex model change) still resets Codex's persisted
/// collaborationMode to `"default"` on the first resumed turn.
#[tokio::test]
async fn codex_resumed_thread_resets_collaboration_mode_even_after_pre_turn_save() {
    let dir = TempDir::new();
    let base = cli(Engine::Codex, &dir);
    let raw = json!({
        "id": "legacy-codex-saved-before-turn",
        "cwd": dir.path(),
        "title": "Old Codex plan",
        "provider": base.provider.name,
        "model": base.provider.model,
        "mode": "plan",
        "created_at": 1_750_000_000_000u64,
        "updated_at": 1_750_000_000_001u64,
        "history": [
            { "role": "user", "content": [{ "type": "text", "text": "plan it" }] },
            { "role": "assistant", "content": [{ "type": "text", "text": "planned" }] }
        ],
        "engine_session": "th1"
    });
    let saved: Session = serde_json::from_value(raw).unwrap();
    let opened = Agent::resume(saved, base.provider.clone());
    // Simulate saving before any turn runs (clears legacy `"mode": "plan"` on disk).
    let resaved: Session =
        serde_json::from_str(&serde_json::to_string(&opened.to_session()).unwrap()).unwrap();
    assert_eq!(resaved.migrated_from, None);

    let resumed = Agent::resume(resaved, base.provider);
    let (resumed, _) = run_turn(resumed, "edit", no_permissions).await;
    let (_, _) = run_turn(resumed, "ls", no_permissions).await;
    let turns: Vec<Value> = codex_calls(&dir)
        .into_iter()
        .filter(|(m, _)| m == "turn/start")
        .map(|(_, p)| p)
        .collect();
    assert_eq!(turns.len(), 2, "{turns:#?}");
    assert_eq!(turns[0]["collaborationMode"]["mode"], json!("default"));
    assert!(turns[1].get("collaborationMode").is_none(), "{turns:#?}");
}

/// Antigravity resets back to ACP `"default"` when a resumed session reports a
/// non-default mode via `modes.currentModeId`, omits mode from `session/load`,
/// or drifts via `config_option_update`.
#[tokio::test]
async fn antigravity_resets_mode_on_load_variants_and_config_option_update() {
    for session_id in ["legacy-plan-modes", "legacy-omitted-mode"] {
        let dir = TempDir::new();
        let base = cli(Engine::Antigravity, &dir);
        let raw = json!({
            "id": format!("agy-{session_id}"),
            "cwd": dir.path(),
            "title": "Old Agy",
            "provider": base.provider.name,
            "model": base.provider.model,
            "mode": "bypass",
            "created_at": 1_750_000_000_000u64,
            "updated_at": 1_750_000_000_001u64,
            "history": [
                { "role": "user", "content": [{ "type": "text", "text": "hi" }] },
                { "role": "assistant", "content": [{ "type": "text", "text": "hello" }] }
            ],
            "engine_session": session_id
        });
        let saved: Session = serde_json::from_value(raw).unwrap();
        let resumed = Agent::resume(saved, base.provider);
        let (_, _) = run_turn(resumed, "ls", no_permissions).await;
        assert!(
            agy_calls(&dir)
                .iter()
                .any(|(m, p)| m == "session/set_mode" && p["modeId"] == "default"),
            "{session_id}: {:?}",
            agy_calls(&dir)
        );
    }

    // Mid-turn drift reported via `config_option_update` is also reset.
    let dir = TempDir::new();
    let agent = cli(Engine::Antigravity, &dir);
    let (_, _) = run_turn(agent, "drift-config", no_permissions).await;
    assert!(
        agy_calls(&dir)
            .iter()
            .any(|(m, p)| m == "session/set_mode" && p["modeId"] == "default"),
        "{:?}",
        agy_calls(&dir)
    );
}

/// If Claude Code reports a non-default `permissionMode` in `system/init`,
/// agentex immediately sends `set_permission_mode("default")`.
#[tokio::test]
async fn claude_code_resets_non_default_permission_mode_from_init() {
    let dir = TempDir::new();
    let script = r#"#!/usr/bin/env python3
import json, sys

def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()

def read():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    return json.loads(line)

while True:
    msg = read()
    if msg.get("type") == "control_request":
        rid = msg["request_id"]
        req = msg["request"]
        with open("controls.log", "a") as f:
            f.write(json.dumps(req) + "\n")
        send({"type": "control_response", "response": {"subtype": "success", "request_id": rid, "response": {}}})
    elif msg.get("type") == "user":
        uuid = msg.get("uuid")
        send(dict(msg, session_id="s1"))
        send({"type": "system", "subtype": "init", "session_id": "s1", "model": "fake", "permissionMode": "plan"})
        # Read the expected set_permission_mode reset before finishing the turn.
        ctrl = read()
        with open("controls.log", "a") as f:
            f.write(json.dumps(ctrl["request"]) + "\n")
        send({"type": "control_response", "response": {"subtype": "success", "request_id": ctrl["request_id"], "response": {}}})
        send({"type": "stream_event", "parent_tool_use_id": None,
              "event": {"type": "content_block_delta", "index": 0,
                        "delta": {"type": "text_delta", "text": "ok"}}})
        send({"type": "assistant", "parent_tool_use_id": None, "session_id": "s1",
              "message": {"id": "m1", "role": "assistant", "model": "fake", "content": [{"type": "text", "text": "ok"}]}})
        send({"type": "result", "subtype": "success", "is_error": False, "result": "ok",
              "session_id": "s1", "user_message_uuids": [uuid] if uuid else []})
"#;
    let agent = fake_claude(&dir, script);
    let (_, events) = run_turn(agent, "hello", no_permissions).await;
    assert!(events.contains(&"text:ok".to_string()), "{events:#?}");
    let controls = log_lines(&dir, "controls.log");
    assert!(
        controls
            .iter()
            .any(|c| c["subtype"] == "set_permission_mode" && c["mode"] == "default"),
        "{controls:#?}"
    );
}
