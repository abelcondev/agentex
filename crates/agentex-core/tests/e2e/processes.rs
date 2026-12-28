//! Every engine is told to stop the servers it starts, and takes them with it
//! when it ends (#481).
use super::full_access::{Engine, cli};
use super::*;
use agentex_core::prompt::PROCESSES;

#[tokio::test]
async fn each_engine_is_told_to_stop_what_it_starts() {
    for engine in [
        Engine::Native,
        Engine::Claude,
        Engine::Codex,
        Engine::Antigravity,
    ] {
        let dir = TempDir::new();
        let mock = MockProvider::start(vec![o_reply_text("a")]).await;
        let mut agent = match engine {
            Engine::Native => agent(ApiKind::Openai, &mock.url, dir.path(), Mode::Bypass),
            _ => cli(engine, &dir),
        };
        agent.set_mode(Mode::Bypass);
        run_turn(agent, "ls", no_permissions).await;
        let param = |calls: Vec<(String, Value)>, method: &str, at: &str| {
            let (_, params) = calls.into_iter().find(|(m, _)| m == method).unwrap();
            params.pointer(at).unwrap().as_str().unwrap().to_string()
        };
        let told = match engine {
            Engine::Native => mock.requests()[0].prompt(),
            Engine::Claude => {
                let args = log_lines(&dir, "starts.log").remove(0);
                let args = args.as_array().unwrap();
                let flag = args.iter().position(|a| a == "--append-system-prompt");
                args[flag.unwrap() + 1].as_str().unwrap().to_string()
            }
            Engine::Codex => param(codex_calls(&dir), "thread/start", "/developerInstructions"),
            Engine::Antigravity => param(
                agy_calls(&dir),
                "session/new",
                "/_meta/antigravity/systemPrompt/append",
            ),
        };
        assert_eq!(told.matches(PROCESSES).count(), 1, "{engine:?}: {told}");
    }
}

/// Claude Code runs each shell in a process group of its own.
#[cfg(unix)]
#[tokio::test]
async fn an_engine_that_ends_takes_the_servers_under_it() {
    let dir = TempDir::new();
    let script = include_str!("../fixtures/fake_claude.py").replacen(
        "import sys\n",
        "import sys, subprocess\n\
         server = subprocess.Popen(['sh', '-c', 'sleep 300; :'], start_new_session=True)\n\
         open('server.pid', 'w').write(str(server.pid))\n",
        1,
    );
    let mut agent = fake_claude(&dir, &script);
    agent.set_mode(Mode::Bypass);
    let (agent, _) = run_turn(agent, "ls", no_permissions).await;
    let pid = std::fs::read_to_string(dir.path().join("server.pid")).unwrap();
    let pid: i32 = pid.parse().unwrap();
    // SAFETY: signal 0 only asks whether the group has a process left.
    let alive = || unsafe { libc::killpg(pid, 0) } == 0;
    assert!(alive());
    drop(agent);
    for _ in 0..100 {
        if !alive() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    unsafe { libc::killpg(pid, libc::SIGKILL) };
    panic!("the server outlived its engine");
}

/// Antigravity restarts when its tools change, as when Project chat's
/// checkout becomes protected.
#[tokio::test]
async fn an_antigravity_restart_says_that_it_stopped_commands() {
    for server in [false, true] {
        let dir = TempDir::new();
        main_checkout(dir.path());
        let mut agent = cli(Engine::Antigravity, &dir);
        if server {
            let path = dir.path().join("fake-agy");
            let script = std::fs::read_to_string(&path).unwrap().replacen(
                "import sys\n",
                "import sys, subprocess\n\
                 subprocess.Popen(['sleep', '300'], start_new_session=True)\n",
                1,
            );
            std::fs::write(&path, script).unwrap();
        }
        agent.set_mode(Mode::Bypass);
        let never = CancellationToken::new();
        let mut said = Vec::new();
        for edits in [true, false] {
            agent = agent.with_permissions(Permissions {
                local_edits: edits,
                ..Default::default()
            });
            let (_, seen) = engine_turn(&mut agent, "ls", Decision::Allow, &never).await;
            said.push(seen.iter().any(|s| s.contains("Antigravity restarted")));
        }
        let starts = agy_calls(&dir);
        let starts = starts.iter().filter(|(m, _)| m == "initialize").count();
        assert_eq!((starts, said), (2, vec![false, server]), "server: {server}");
    }
}
