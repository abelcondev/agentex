use super::*;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::AtomicUsize;

use base64::Engine as _;
use serde_json::{Value, json};

const FAKE: &str = include_str!("../../../tests/fixtures/fake_ego.py");

/// A fake `ego-browser` in a folder of its own.
struct Fake {
    dir: PathBuf,
    woken: Arc<AtomicUsize>,
}

impl Fake {
    fn new() -> Self {
        // Short: a socket's path has a limit.
        let dir = PathBuf::from(format!("/tmp/agentex-watch-{}", crate::session::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cli = dir.join("ego-browser");
        std::fs::write(&cli, FAKE).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self {
            dir,
            woken: Default::default(),
        }
    }

    fn cli(&self) -> Cli {
        Cli::at(self.dir.join("ego-browser"), None)
    }

    fn watch_with(&self, cli: Cli) -> Watch {
        let woken = self.woken.clone();
        Watch::start(
            cli,
            || "proj/t".into(),
            view(None),
            move || {
                woken.fetch_add(1, Ordering::SeqCst);
            },
        )
    }

    fn play(&self, step: Value) {
        let mut scene = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("scene"))
            .unwrap();
        writeln!(scene, "{step}").unwrap();
    }

    fn frame(&self, page: &str, body: &str, times: usize) {
        let body = base64::engine::general_purpose::STANDARD.encode(body);
        self.play(json!({ "head": { "frame": page }, "body": body, "times": times }));
    }

    fn calls(&self) -> Vec<String> {
        let calls = std::fs::read_to_string(self.dir.join("calls")).unwrap_or_default();
        calls.lines().map(String::from).collect()
    }

    fn pid(&self) -> i32 {
        let calls = self.calls();
        let start = calls.iter().rev().find_map(|l| l.strip_prefix("start "));
        start.expect("started").parse().unwrap()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn view(pick: Option<&str>) -> View {
    View {
        pick: pick.map(String::from),
        width: 800,
        height: 600,
    }
}

fn live(shown: &str, pages: &[&str]) -> Value {
    let page = |id: &&str| json!({ "id": id, "title": format!("Page {id}"), "url": "http://l/" });
    let pages: Vec<Value> = pages.iter().map(page).collect();
    json!({ "head": { "state": "live", "shown": shown, "pages": pages } })
}

fn wait(what: &str, done: impl Fn() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn shows(watch: &Watch, page: &str) -> bool {
    matches!(watch.status(), Status::Live { shown, .. } if shown == page)
}

fn gone(pid: i32) -> bool {
    // SAFETY: signal 0 only asks.
    unsafe { libc::kill(pid, 0) != 0 }
}

#[test]
fn it_shows_the_page_and_leaves_nothing_behind() {
    let fake = Fake::new();
    let watch = fake.watch_with(fake.cli());
    assert_eq!(watch.status(), Status::Starting);
    fake.play(live("a", &["a", "b"]));
    fake.frame("a", "one", 1);
    wait("live", || shows(&watch, "a"));
    let Status::Live { pages, .. } = watch.status() else {
        panic!("live")
    };
    assert_eq!((pages.len(), pages[1].title.as_str()), (2, "Page b"));
    wait("a frame", || watch.0.lock().frame.is_some());
    assert_eq!(watch.take_frame().as_deref(), Some(&b"one"[..]));
    assert!(fake.woken.load(Ordering::SeqCst) >= 2);
    assert_eq!(watch.take_frame(), None);
    assert!(fake.calls().contains(&"space proj/t".to_string()));

    // What to show is said to the running script, once.
    watch.set_view(view(Some("b")));
    watch.set_view(view(Some("b")));
    let told = r#"view {"pick":"b","width":800,"height":600}"#;
    wait("the pick", || fake.calls().iter().any(|l| l == told));
    assert_eq!(fake.calls().iter().filter(|l| *l == told).count(), 1);

    let pid = fake.pid();
    drop(watch);
    wait("the script's end", || gone(pid));
    assert_eq!(fake.calls().last().unwrap(), "end");
}

#[test]
fn late_frames_are_dropped() {
    let fake = Fake::new();
    let watch = fake.watch_with(fake.cli());
    fake.play(live("a", &["a"]));
    fake.frame("a", "old", 200);
    fake.frame("a", "new", 1);
    wait("the last frame", || {
        watch.0.lock().frame.as_deref() == Some(b"new")
    });
    assert!(watch.take_frame().is_some());
    assert_eq!(watch.take_frame(), None);

    // Neither one of a page left behind, nor one waiting when it changes.
    fake.frame("a", "of a", 1);
    fake.play(live("b", &["a", "b"]));
    fake.frame("a", "late", 1);
    wait("the other page", || shows(&watch, "b"));
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(watch.take_frame(), None);
}

#[test]
fn each_state_is_told() {
    let fake = Fake::new();
    let watch = fake.watch_with(fake.cli());
    let state = |s: &str| json!({ "head": { "state": s } });
    fake.play(state("none"));
    wait("no page", || watch.status() == Status::NoPage);
    fake.play(live("a", &["a"]));
    wait("live", || shows(&watch, "a"));
    fake.play(state("user"));
    wait("the user", || watch.status() == Status::UserControl);
    fake.play(state("none"));
    wait("closed", || watch.status() == Status::Closed);
    fake.play(json!({ "head": { "error": "no such thing" } }));
    let failed = Status::Failed("no such thing".into());
    wait("an error", || watch.status() == failed);
    wait("the script's end", || gone(fake.pid()));
}

#[test]
fn a_stream_that_keeps_dying_says_so() {
    let fake = Fake::new();
    let watch = fake.watch_with(fake.cli());
    fake.play(live("a", &["a"]));
    wait("live", || shows(&watch, "a"));
    fake.play(json!({ "die": true }));
    wait("it failed", || matches!(watch.status(), Status::Failed(_)));
    let starts = |l: &&String| l.starts_with("start");
    assert_eq!(fake.calls().iter().filter(starts).count(), 1 + RESTARTS);

    let missing = fake.watch_with(Cli::at(fake.dir.join("none"), None));
    wait("no CLI", || matches!(missing.status(), Status::Failed(_)));
}

#[test]
fn a_stream_that_breaks_once_goes_on() {
    let fake = Fake::new();
    let watch = fake.watch_with(fake.cli());
    fake.play(live("a", &["a"]));
    wait("live", || shows(&watch, "a"));
    std::fs::write(fake.dir.join("scene"), "").unwrap();
    // SAFETY: the fake this test started.
    unsafe { libc::kill(fake.pid(), libc::SIGKILL) };
    fake.play(live("b", &["b"]));
    wait("live again", || shows(&watch, "b"));
}

#[test]
fn a_script_that_hangs_is_killed() {
    let fake = Fake::new();
    std::fs::write(fake.dir.join("hang"), "").unwrap();
    let watch = fake.watch_with(fake.cli());
    wait("its start", || !fake.calls().is_empty());
    let pid = fake.pid();
    drop(watch);
    wait("its end", || gone(pid));
}

#[test]
fn ego_is_waited_for_and_never_started() {
    let fake = Fake::new();
    std::fs::write(fake.dir.join("open"), "").unwrap();
    let ego = fake.dir.join("ego");
    let cli = Cli::at(fake.dir.join("ego-browser"), Some(ego.clone()));
    let watch = fake.watch_with(cli.clone());
    wait("closed", || watch.status() == Status::EgoClosed);
    assert!(!cli.page_open("proj/t"));
    assert_eq!(fake.calls(), Vec::<String>::new());

    let open = UnixListener::bind(&ego).unwrap();
    fake.play(live("a", &["a"]));
    wait("live", || shows(&watch, "a"));
    assert!(cli.page_open("proj/t"));

    // It quits, and the stream with it.
    drop(open);
    std::fs::remove_file(&ego).unwrap();
    fake.play(json!({ "die": true }));
    wait("closed again", || watch.status() == Status::EgoClosed);
}

#[test]
fn a_page_is_open_or_not() {
    let fake = Fake::new();
    assert!(!fake.cli().page_open("proj/t"));
    std::fs::write(fake.dir.join("open"), "").unwrap();
    assert!(fake.cli().page_open("proj/t"));
    assert_eq!(fake.calls(), ["look", "look"]);
}

#[test]
fn the_script_takes_any_name_and_only_looks() {
    let text = script(Path::new("/t/s"), "a\"b\\", &view(None));
    assert!(text.contains(r#""space":"a\"b\\""#), "{text}");
    assert!(open_script("a\"b").contains(r#"s.name === "a\"b""#));
    let code: String = SCRIPT
        .lines()
        .filter(|l| !l.starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(code.matches("AGENTEX_WATCH").count(), 1);
    // What would drop the agent's refs, or change its page or its space.
    for word in [
        "page.",
        "await useTaskSpace",
        "claimTaskSpace",
        "takeOverTaskSpace",
        "finish",
        "handOff",
        "Input.",
        "Runtime.",
        "Emulation.",
        "bringToFront",
        "activateTarget",
    ] {
        assert!(!code.contains(word), "{word}");
    }
}
