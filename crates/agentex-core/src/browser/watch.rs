//! Shows what a chat's agent does in ego lite, live. A script of agentex's
//! own ([`SCRIPT`]) runs in ego next to the agent's and sends the page's
//! frames over a socket only this user can open: ego gives a script's output
//! back when it ends, not as it is written. Frames stay in memory.
//!
//! It only looks, and never starts ego: a [`Watch`] waits for it to open.
//! The script ends when the socket closes, however agentex ends.

use std::io::{Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{CLI_TIMEOUT, State, answers, cli, ego_socket, enabled, override_cli, session_state};

const SCRIPT: &str = include_str!("watch.js");
/// How long the script has to connect.
const CONNECT: Duration = Duration::from_secs(15);
/// How long the CLI has to end once the socket is closed.
const END: Duration = Duration::from_secs(2);
/// How often a closed ego is looked for.
const EGO_CHECK: Duration = Duration::from_secs(1);
/// How long ego must answer before a script runs: it still does while it
/// quits, and the CLI would open it again.
const SETTLED: Duration = Duration::from_millis(500);
/// How many times in a row a stream that breaks is started again.
const RESTARTS: usize = 2;
/// A stream that lasted this long broke for a new reason.
const LASTED: Duration = Duration::from_secs(30);
const MAX_HEAD: usize = 1 << 20;
const MAX_FRAME: usize = 32 << 20;

/// An `ego-browser` that is ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cli {
    path: PathBuf,
    /// The socket that answers while ego is open; `None` takes it as open.
    ego: Option<PathBuf>,
}

impl Cli {
    /// The user's, when the browser is on and ready. Runs the CLI.
    pub fn find() -> Option<Self> {
        let path = cli().filter(|_| enabled())?;
        let state = session_state(Some(path.clone()), CLI_TIMEOUT);
        let ego = override_cli().is_none().then(ego_socket).flatten();
        matches!(state, State::Ready { .. }).then_some(Self { path, ego })
    }

    pub fn at(path: PathBuf, ego: Option<PathBuf>) -> Self {
        Self { path, ego }
    }

    fn ego_open(&self) -> bool {
        self.ego.as_deref().is_none_or(answers)
    }

    /// Whether the agent has a page open in `space`, also one it handed to
    /// the user. Never starts ego. Runs the CLI.
    pub fn page_open(&self, space: &str) -> bool {
        if !self.ego_open() {
            return false;
        }
        if self.ego.is_some() {
            std::thread::sleep(SETTLED);
            if !self.ego_open() {
                return false;
            }
        }
        let mut command = Command::new(&self.path);
        command.args(["nodejs", "-e", &open_script(space)]);
        crate::git::run_timed_for(command, CLI_TIMEOUT)
            .is_ok_and(|out| out.stdout.lines().any(|l| l == PAGE_OPEN))
    }
}

const PAGE_OPEN: &str = "agentex: page open";

fn open_script(space: &str) -> String {
    let space = serde_json::Value::from(space);
    format!(
        "const named = (await listTaskSpaces()).filter((s) => s.name === {space});\n\
         const mine = named.find((s) => s.ownership === \"agent\");\n\
         const {{ tabs = [] }} = mine ? await ego.listTabs(mine.id) : {{}};\n\
         const open = tabs.some((t) => t.url && t.url !== \"about:blank\");\n\
         if (open || named.some((s) => s.ownership === \"agentDelegatedToUser\"))\n\
         \x20 console.log(\"{PAGE_OPEN}\");\n"
    )
}

/// What to show.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct View {
    /// The page's [`Page::id`]; `None` follows the one the agent used last.
    pub pick: Option<String>,
    /// The most a frame may measure, in pixels.
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Page {
    pub id: String,
    pub title: String,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Starting,
    /// It goes on by itself when ego opens.
    EgoClosed,
    NoPage,
    /// The agent had pages and has none now.
    Closed,
    /// The user has the space, in ego.
    UserControl,
    Live {
        /// The [`Page::id`] the frames are of.
        shown: String,
        pages: Vec<Page>,
    },
    /// It ended, and why.
    Failed(String),
}

/// Watches one chat's space until dropped.
pub struct Watch(Arc<Shared>);

struct Shared {
    inner: Mutex<Inner>,
    stop: Condvar,
    wake: Box<dyn Fn() + Send + Sync>,
}

struct Inner {
    status: Status,
    /// The newest frame, a JPEG, until it is taken: one that comes before
    /// that takes its place.
    frame: Option<Vec<u8>>,
    view: View,
    stream: Option<UnixStream>,
    stopped: bool,
}

impl Watch {
    /// `space` gives the chat's [`super::space_name`], off this thread;
    /// `wake` is called when there is a new status or frame to take.
    pub fn start(
        cli: Cli,
        space: impl FnOnce() -> String + Send + 'static,
        view: View,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner {
                status: Status::Starting,
                frame: None,
                view,
                stream: None,
                stopped: false,
            }),
            stop: Condvar::new(),
            wake: Box::new(wake),
        });
        let run = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("browser-watch".into())
            .spawn(move || run.run(&cli, &space()));
        if let Err(e) = spawned {
            shared.lock().status = Status::Failed(e.to_string());
        }
        Self(shared)
    }

    pub fn status(&self) -> Status {
        self.0.lock().status.clone()
    }

    pub fn take_frame(&self) -> Option<Vec<u8>> {
        self.0.lock().frame.take()
    }

    pub fn set_view(&self, view: View) {
        let mut inner = self.0.lock();
        if inner.view != view {
            inner.view = view;
            inner.send_view();
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let mut inner = self.0.lock();
        inner.stopped = true;
        if let Some(stream) = inner.stream.take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        self.0.stop.notify_all();
    }
}

impl Inner {
    fn send_view(&mut self) {
        if let Some(stream) = &mut self.stream {
            let line = serde_json::to_string(&self.view).expect("a view is JSON");
            let _ = stream.write_all(format!("{line}\n").as_bytes());
        }
    }
}

/// Why a stream did.
enum Ended {
    /// It was going, and its connection closed.
    Broke,
    Failed(String),
}

/// What the script says before each frame, or instead.
#[derive(Deserialize)]
#[serde(untagged)]
enum Head {
    /// The page's id.
    Frame {
        frame: String,
    },
    Error {
        error: String,
    },
    Live {
        shown: String,
        pages: Vec<Page>,
    },
    State {
        state: String,
    },
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set(&self, status: Status) {
        let mut inner = self.lock();
        if inner.stopped || inner.status == status {
            return;
        }
        // A frame of another page, or of one that is gone.
        let shown = |s: &Status| match s {
            Status::Live { shown, .. } => Some(shown.clone()),
            _ => None,
        };
        if shown(&inner.status) != shown(&status) {
            inner.frame = None;
        }
        inner.status = status;
        drop(inner);
        (self.wake)();
    }

    fn run(&self, cli: &Cli, space: &str) {
        let mut had_pages = false;
        let mut restarts = 0;
        loop {
            while !cli.ego_open() {
                self.set(Status::EgoClosed);
                if self.stopped_within(EGO_CHECK) {
                    return;
                }
            }
            let settle = if cli.ego.is_some() {
                SETTLED
            } else {
                Duration::ZERO
            };
            if self.stopped_within(settle) {
                return;
            }
            if !cli.ego_open() {
                continue;
            }
            let started = Instant::now();
            let ended = self.stream(cli, space, &mut had_pages);
            // It may be quitting, or opening again after an update.
            if self.stopped_within(EGO_CHECK) {
                return;
            }
            if started.elapsed() > LASTED {
                restarts = 0;
            }
            match ended {
                _ if !cli.ego_open() => {}
                Ended::Broke if restarts < RESTARTS => restarts += 1,
                Ended::Broke => {
                    return self.set(Status::Failed("The connection to ego closed".into()));
                }
                Ended::Failed(why) => return self.set(Status::Failed(why)),
            }
        }
    }

    /// Waits for `time`, or until the watch is stopped; whether it is.
    fn stopped_within(&self, time: Duration) -> bool {
        let wait = self
            .stop
            .wait_timeout_while(self.lock(), time, |i| !i.stopped);
        wait.unwrap_or_else(|e| e.into_inner()).0.stopped
    }

    /// Runs the script until it or the watch ends; why it did.
    fn stream(&self, cli: &Cli, space: &str, had_pages: &mut bool) -> Ended {
        let (listener, dir) = match listen() {
            Ok(l) => l,
            Err(e) => return Ended::Failed(format!("Could not open a socket: {e}")),
        };
        let view = self.lock().view.clone();
        let child = Command::new(&cli.path)
            .args(["nodejs", "-e", &script(&dir.socket(), space, &view)])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn();
        let mut child = match child {
            Ok(child) => Script(child),
            Err(e) => return Ended::Failed(format!("Could not run ego-browser: {e}")),
        };
        let stream = self.accept(&listener, &mut child);
        // Nobody else can connect, and nothing is left on the disk.
        drop((listener, dir));
        let ended = match stream {
            Ok(stream) => self.read(stream, &view, had_pages),
            Err(e) => Ended::Failed(e),
        };
        if let Some(stream) = self.lock().stream.take() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
        ended
    }

    fn accept(&self, listener: &UnixListener, child: &mut Script) -> Result<UnixStream, String> {
        let deadline = Instant::now() + CONNECT;
        loop {
            match listener.accept() {
                Ok((stream, _)) => return Ok(stream),
                Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => return Err(e.to_string()),
                Err(_) => {}
            }
            if self.lock().stopped {
                return Err(String::new());
            }
            if let Ok(Some(_)) = child.0.try_wait() {
                return Err("ego-browser ended before it showed anything".into());
            }
            if Instant::now() >= deadline {
                return Err("ego-browser took too long to answer".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn read(&self, mut stream: UnixStream, sent: &View, had_pages: &mut bool) -> Ended {
        // It is accepted as the listener is: without waiting.
        let ready = stream
            .set_nonblocking(false)
            .and_then(|()| stream.set_write_timeout(Some(Duration::from_secs(1))))
            .and_then(|()| stream.try_clone());
        match ready {
            Ok(clone) => {
                let mut inner = self.lock();
                if inner.stopped {
                    return Ended::Broke;
                }
                inner.stream = Some(clone);
                if inner.view != *sent {
                    inner.send_view();
                }
            }
            Err(e) => return Ended::Failed(e.to_string()),
        }
        loop {
            let (head, body) = match message(&mut stream) {
                Ok(message) => message,
                Err(_) => return Ended::Broke,
            };
            let status = match head {
                Head::Frame { frame } => {
                    let mut inner = self.lock();
                    let current =
                        matches!(&inner.status, Status::Live { shown, .. } if *shown == frame);
                    if current {
                        inner.frame = Some(body);
                        drop(inner);
                        (self.wake)();
                    }
                    continue;
                }
                Head::Error { error } => return Ended::Failed(error),
                Head::Live { shown, pages } => Status::Live { shown, pages },
                Head::State { state } if state == "user" => Status::UserControl,
                Head::State { .. } if *had_pages => Status::Closed,
                Head::State { .. } => Status::NoPage,
            };
            *had_pages |= matches!(status, Status::Live { .. } | Status::UserControl);
            self.set(status);
        }
    }
}

/// `head` and its bytes, each with its length before.
fn message(stream: &mut impl Read) -> std::io::Result<(Head, Vec<u8>)> {
    let mut sizes = [0; 8];
    stream.read_exact(&mut sizes)?;
    let size = |at: usize| u32::from_be_bytes(sizes[at..at + 4].try_into().unwrap()) as usize;
    let (head, body) = (size(0), size(4));
    if head > MAX_HEAD || body > MAX_FRAME {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; head + body];
    stream.read_exact(&mut bytes)?;
    let frame = bytes.split_off(head);
    Ok((serde_json::from_slice(&bytes)?, frame))
}

fn script(socket: &Path, space: &str, view: &View) -> String {
    let setup = serde_json::json!({ "socket": socket, "space": space, "view": view });
    SCRIPT.replacen("AGENTEX_WATCH", &setup.to_string(), 1)
}

/// The CLI. Ends by itself when the socket closes; dropped, it is made to.
struct Script(Child);

impl Drop for Script {
    fn drop(&mut self) {
        let deadline = Instant::now() + END;
        while Instant::now() < deadline {
            if !matches!(self.0.try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        unsafe { libc::killpg(self.0.id() as i32, libc::SIGKILL) };
        let _ = self.0.wait();
    }
}

/// A folder only this user can enter, gone when dropped.
struct PrivateDir(PathBuf);

impl PrivateDir {
    fn socket(&self) -> PathBuf {
        self.0.join("s")
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.socket());
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn listen() -> std::io::Result<(UnixListener, PrivateDir)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = format!(
        "agentex-{}-{id}-{}",
        std::process::id(),
        crate::session::now_ms()
    );
    // A socket's path has a limit, of about 100 bytes.
    let mut parent = std::env::temp_dir();
    if parent.as_os_str().len() + name.len() > 90 {
        parent = "/tmp".into();
    }
    let dir = parent.join(name);
    // Fails if it is there: nobody else made it.
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let dir = PrivateDir(dir);
    let listener = UnixListener::bind(dir.socket())?;
    listener.set_nonblocking(true)?;
    Ok((listener, dir))
}

#[cfg(test)]
mod tests;
