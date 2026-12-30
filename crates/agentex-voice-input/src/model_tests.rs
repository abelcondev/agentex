use super::*;
use futures::executor::block_on;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU32, Ordering};

const BODY: &[u8] = b"not really a model";
const SHA256: &str = "29a6a9f19463c8e9c592d2f06fa009fe46e351b618667e95eac63df77c56f404";

/// A folder of its own, deleted at the end.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let name = format!("agentex-voice-{}-{n}", std::process::id());
        Self(std::env::temp_dir().join(name))
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Answers one request per item with that status, announced length and body,
/// and returns the `Range` header of each.
fn serve(
    answers: Vec<(&'static str, usize, &'static [u8])>,
) -> (&'static str, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/model", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let mut ranges = Vec::new();
        for (status, length, body) in answers {
            let (mut stream, _) = listener.accept().unwrap();
            let mut range = String::new();
            for line in BufReader::new(stream.try_clone().unwrap()).lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some(value) = line.to_lowercase().strip_prefix("range: ") {
                    range = value.to_string();
                }
            }
            ranges.push(range);
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
            stream.write_all(body).unwrap();
        }
        ranges
    });
    (Box::leak(url.into_boxed_str()), server)
}

fn store(dir: &Dir, url: &'static str) -> ModelStore {
    ModelStore::with_spec(
        &dir.0,
        ModelSpec {
            file: "model.gguf",
            url,
            bytes: BODY.len() as u64,
            sha256: SHA256,
            ..PARAKEET_V3
        },
    )
}

fn last(download: Download) -> DownloadEvent {
    block_on(download.collect::<Vec<_>>()).pop().unwrap()
}

#[test]
fn downloads_checks_and_removes_the_model() {
    let dir = Dir::new();
    let (url, server) = serve(vec![("200 OK", 18, BODY)]);
    let store = store(&dir, url);
    assert_eq!(store.status(), ModelStatus::Missing { downloaded: 0 });
    let total = BODY.len() as u64;
    let events: Vec<_> = block_on(store.download().collect());
    assert_eq!(
        events,
        [
            DownloadEvent::Progress { done: 0, total },
            DownloadEvent::Progress { done: total, total },
            DownloadEvent::Verifying,
            DownloadEvent::Ready,
        ]
    );
    assert!(store.is_ready());
    assert_eq!(fs::read(store.path()).unwrap(), BODY);
    assert_eq!(server.join().unwrap(), [""]);
    // Nothing to fetch: the server is gone.
    assert_eq!(last(store.download()), DownloadEvent::Ready);
    store.remove().unwrap();
    assert_eq!(store.status(), ModelStatus::Missing { downloaded: 0 });
    store.remove().unwrap();
}

#[test]
fn a_cut_download_resumes() {
    let dir = Dir::new();
    let (url, server) = serve(vec![
        ("200 OK", 18, &BODY[..7]),
        ("206 Partial Content", 11, &BODY[7..]),
    ]);
    let store = store(&dir, url);
    let cut = last(store.download());
    assert!(matches!(cut, DownloadEvent::Failed(Error::Download(_))));
    assert_eq!(store.status(), ModelStatus::Missing { downloaded: 7 });
    assert_eq!(last(store.download()), DownloadEvent::Ready);
    assert_eq!(fs::read(store.path()).unwrap(), BODY);
    assert_eq!(server.join().unwrap(), ["", "bytes=7-"]);
}

#[test]
fn a_server_that_cannot_resume_starts_over() {
    let dir = Dir::new();
    let (url, _server) = serve(vec![("200 OK", 18, BODY)]);
    let store = store(&dir, url);
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(store.part(), b"garbage").unwrap();
    assert_eq!(last(store.download()), DownloadEvent::Ready);
    assert_eq!(fs::read(store.path()).unwrap(), BODY);
}

#[test]
fn a_damaged_or_refused_download_is_not_a_model() {
    let dir = Dir::new();
    let damaged = b"NOT really a model";
    let (url, _server) = serve(vec![("200 OK", 18, damaged), ("404 Not Found", 0, b"")]);
    let store = store(&dir, url);
    for _ in 0..2 {
        let end = last(store.download());
        assert!(matches!(end, DownloadEvent::Failed(Error::Download(_))));
        assert_eq!(store.status(), ModelStatus::Missing { downloaded: 0 });
    }
}

#[test]
fn a_page_instead_of_the_model_does_not_spoil_what_was_downloaded() {
    let dir = Dir::new();
    let (url, _server) = serve(vec![
        ("200 OK", 9, b"<html>..."),
        ("206 Partial Content", 11, &BODY[7..]),
    ]);
    let store = store(&dir, url);
    fs::create_dir_all(&dir.0).unwrap();
    fs::write(store.part(), &BODY[..7]).unwrap();
    let page = last(store.download());
    assert!(matches!(page, DownloadEvent::Failed(Error::Download(_))));
    assert_eq!(store.status(), ModelStatus::Missing { downloaded: 7 });
    assert_eq!(last(store.download()), DownloadEvent::Ready);
}

#[test]
fn only_one_download_at_a_time_and_dropping_it_stops_it() {
    let dir = Dir::new();
    // Accepts the connection and never answers.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/model", listener.local_addr().unwrap());
    let store = store(&dir, Box::leak(url.into_boxed_str()));
    let mut first = store.download();
    // Its first event comes once it holds the lock.
    assert!(block_on(first.next()).is_some());
    let second = last(store.download());
    assert_eq!(second, DownloadEvent::Failed(Error::DownloadBusy));
    let removed = store.remove().unwrap_err();
    assert_eq!(removed.kind(), io::ErrorKind::ResourceBusy);
    drop(first);
    let started = Instant::now();
    while store.remove().is_err() {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(5));
    }
}
