//! The model's files: what they are, whether they are here, and downloading
//! them. This is the only part of the crate that uses the network.

use crate::{Error, Result};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Kyutai's repository without the voice cloning encoder: public, with no
/// account or terms gate. Pinned, so an install is reproducible.
const SOURCE: &str = "https://huggingface.co/kyutai/pocket-tts-without-voice-cloning/resolve/0fc18535ef60b43603130f82832a2b6dbbe6b04b/languages";

/// The credit the model's license (CC BY 4.0) asks for. Show it or link
/// directly to it beside the download.
pub const ATTRIBUTION: &str =
    "Pocket TTS by Kyutai, CC BY 4.0. Voice: Lola, from Mozilla Common Voice (CC0).";

/// Untouched for this long, a partial file has nobody writing it.
const LEFTOVER: Duration = Duration::from_secs(10 * 60);

struct File {
    /// Its path in the repository.
    source: &'static str,
    name: &'static str,
    size: u64,
    sha256: &'static str,
}

const WEIGHTS: File = File {
    source: "model.safetensors",
    name: "model.safetensors",
    size: 219_029_196,
    sha256: "c4988ff376692f2ab1e85b17350755b08f16e49c0b5f0de8b271efa9abd71de7",
};
const TOKENIZER: File = File {
    source: "tokenizer.json",
    name: "tokenizer.json",
    size: 246_610,
    sha256: "9ade09bbdc64ab2b59952b90773fa0890b780ece4fd5aef0d36a00c6ad5f0531",
};
const VOICE: File = File {
    source: "embeddings/lola.safetensors",
    name: "lola.safetensors",
    size: 5_457_720,
    sha256: "967b8f08639345ff5ad1a912a5542fe421518c3f80b87d52078c6726348ab1e7",
};
const FILES: [&File; 3] = [&WEIGHTS, &TOKENIZER, &VOICE];

/// Bytes [`Model::install`] downloads into an empty folder.
pub const DOWNLOAD_BYTES: u64 = WEIGHTS.size + TOKENIZER.size + VOICE.size;

const EN_WEIGHTS: File = File {
    source: "model.safetensors",
    name: "model.safetensors",
    size: 219_029_196,
    sha256: "4c56cbd171c63e8a26ea61f5d48b8a0cd8f3c51f4652c0ab9a19bfcced8c931d",
};
const EN_TOKENIZER: File = File {
    source: "tokenizer.json",
    name: "tokenizer.json",
    size: 245_020,
    sha256: "f498428e1eafee50492f7be13dc9bfafcfc12e508cd0eb1b01c92ecd5d8c6687",
};
const EN_VOICE: File = File {
    source: "embeddings/alba.safetensors",
    name: "alba.safetensors",
    size: 6_244_152,
    sha256: "5850f417028fb2bf6de31e5e395e56ee7a21ac0e52ef31aebd4a6a2847d72e9c",
};
const EN_FILES: [&File; 3] = [&EN_WEIGHTS, &EN_TOKENIZER, &EN_VOICE];

/// Bytes [`Model::install`] downloads into an empty folder.
pub const EN_DOWNLOAD_BYTES: u64 = EN_WEIGHTS.size + EN_TOKENIZER.size + EN_VOICE.size;

pub const EN_ATTRIBUTION: &str = "Pocket TTS by Kyutai, CC BY 4.0. Voice: Alba MacKenna.";

/// One native model and its matching voice.
#[derive(Debug, Clone)]
pub struct Model {
    dir: PathBuf,
    pub(crate) english: bool,
}

impl Model {
    /// The model in `dir`, which doesn't need to exist yet.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            english: false,
        }
    }

    pub fn english(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            english: true,
        }
    }

    fn files(&self) -> [&'static File; 3] {
        if self.english { EN_FILES } else { FILES }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether every file is here, by size: cheap enough to ask while drawing.
    /// [`install`](Self::install) is what checks their contents.
    pub fn is_installed(&self) -> bool {
        self.files()
            .iter()
            .all(|f| has_size(&self.dir.join(f.name), f.size))
    }

    /// Downloads what is missing or damaged, calling `progress` with the bytes
    /// ready so far, out of [`DOWNLOAD_BYTES`]. Needs a tokio runtime.
    ///
    /// Each file only takes its place once its SHA-256 matches, so dropping
    /// the future cancels cleanly.
    pub async fn install(&self, progress: impl Fn(u64)) -> Result<()> {
        let language = if self.english { "english" } else { "spanish" };
        self.install_from(&format!("{SOURCE}/{language}"), &self.files(), progress)
            .await
    }

    async fn install_from(
        &self,
        source: &str,
        files: &[&File],
        progress: impl Fn(u64),
    ) -> Result<()> {
        std::fs::create_dir_all(&self.dir).map_err(failed)?;
        remove_leftovers(&self.dir);
        let client = reqwest::Client::builder()
            .user_agent("agentex")
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(60))
            .build()
            .map_err(failed)?;
        let mut done = 0;
        for file in files {
            if !self.is_intact(file).await {
                self.fetch(&client, source, file, |got| progress(done + got))
                    .await?;
            }
            done += file.size;
            progress(done);
        }
        Ok(())
    }

    async fn is_intact(&self, file: &File) -> bool {
        let path = self.dir.join(file.name);
        if !has_size(&path, file.size) {
            return false;
        }
        // Reading 219 MB: off the caller's thread.
        let (tx, rx) = futures::channel::oneshot::channel();
        std::thread::spawn(move || tx.send(sha256_of(&path)));
        matches!(rx.await, Ok(Ok(sum)) if sum == file.sha256)
    }

    async fn fetch(
        &self,
        client: &reqwest::Client,
        source: &str,
        file: &File,
        progress: impl Fn(u64),
    ) -> Result<()> {
        let mut response = client
            .get(format!("{source}/{}", file.source))
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| failed(e.without_url()))?;
        let part = Part::new(&self.dir, file.name);
        let mut out = std::fs::File::create(&part.0).map_err(failed)?;
        let (mut hash, mut got) = (Sha256::new(), 0);
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| failed(e.without_url()))?
        {
            got += chunk.len() as u64;
            if got > file.size {
                break;
            }
            hash.update(&chunk);
            out.write_all(&chunk).map_err(failed)?;
            progress(got);
        }
        if got != file.size || hex(&hash.finalize()) != file.sha256 {
            return Err(Error::Download(
                "the downloaded file arrived damaged".into(),
            ));
        }
        out.sync_all().map_err(failed)?;
        std::fs::rename(&part.0, self.dir.join(file.name)).map_err(failed)
    }

    pub(crate) fn weights(&self) -> PathBuf {
        self.dir.join(WEIGHTS.name)
    }

    pub(crate) fn tokenizer(&self) -> PathBuf {
        self.dir.join(TOKENIZER.name)
    }

    pub(crate) fn voice(&self) -> PathBuf {
        self.dir.join(self.files()[2].name)
    }
}

/// A file being downloaded, removed unless it was renamed into place.
struct Part(PathBuf);

impl Part {
    fn new(dir: &Path, name: &str) -> Self {
        // Unique, so two installs at once don't write into each other's file.
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(dir.join(format!(".{name}.{}-{n}.part", std::process::id())))
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Removes the partial files of an app that was killed while downloading. One
/// still being written is never this old: the download gives up long before.
fn remove_leftovers(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok());
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') && name.ends_with(".part") && age.is_some_and(|a| a > LEFTOVER) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The whole chain of causes: reqwest's own message leaves out the useful part.
fn failed(e: impl std::error::Error) -> Error {
    let mut why = e.to_string();
    let mut source = e.source();
    while let Some(e) = source {
        why = format!("{why}: {e}");
        source = e.source();
    }
    Error::Download(why)
}

fn has_size(path: &Path, size: u64) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == size)
}

fn sha256_of(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 1 << 20];
    loop {
        match file.read(&mut buf)? {
            0 => return Ok(hex(&hash.finalize())),
            n => hash.update(&buf[..n]),
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const HELLO: File = File {
        source: "sub/hello.txt",
        name: "hello.txt",
        size: 5,
        sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
    };

    /// Serves `body` for every request; returns its URL and the paths asked.
    async fn serve(body: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(vec![]));
        let log = asked.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = [0; 2048];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = head.split(' ').nth(1).unwrap_or("").to_string();
                log.lock().unwrap().push(path);
                let reply = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        (url, asked)
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "agentex-voice-output-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn names(dir: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(dir).unwrap();
        entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into())
            .collect()
    }

    #[tokio::test]
    async fn installs_once_and_replaces_a_damaged_file() {
        let (url, asked) = serve("hello").await;
        let model = Model::new(temp("install"));
        let seen = Mutex::new(vec![]);
        let progress = |n| seen.lock().unwrap().push(n);
        model.install_from(&url, &[&HELLO], progress).await.unwrap();
        assert_eq!(
            std::fs::read(model.dir().join("hello.txt")).unwrap(),
            b"hello"
        );
        assert_eq!(names(model.dir()), ["hello.txt"]);
        assert_eq!(seen.lock().unwrap().last(), Some(&5));

        model.install_from(&url, &[&HELLO], |_| {}).await.unwrap();
        assert_eq!(asked.lock().unwrap().as_slice(), ["/sub/hello.txt"]);

        // The right size with the wrong contents: only the hash can tell.
        std::fs::write(model.dir().join("hello.txt"), "jello").unwrap();
        model.install_from(&url, &[&HELLO], |_| {}).await.unwrap();
        assert_eq!(
            std::fs::read(model.dir().join("hello.txt")).unwrap(),
            b"hello"
        );
        std::fs::remove_dir_all(model.dir()).unwrap();
    }

    #[tokio::test]
    async fn a_wrong_download_leaves_nothing_behind() {
        for body in ["jello", "hell", "hello, but longer"] {
            let (url, _) = serve(body).await;
            let model = Model::new(temp("damaged"));
            let error = model
                .install_from(&url, &[&HELLO], |_| {})
                .await
                .unwrap_err();
            assert!(matches!(error, Error::Download(_)), "{error}");
            assert!(!error.to_string().contains(HELLO.name));
            assert!(names(model.dir()).is_empty());
            std::fs::remove_dir_all(model.dir()).unwrap();
        }
    }

    #[tokio::test]
    async fn only_abandoned_partial_files_are_removed() {
        let (url, _) = serve("hello").await;
        let model = Model::new(temp("leftovers"));
        std::fs::create_dir_all(model.dir()).unwrap();
        let old = std::fs::File::create(model.dir().join(".hello.txt.1-0.part")).unwrap();
        old.set_modified(std::time::SystemTime::now() - 2 * LEFTOVER)
            .unwrap();
        std::fs::write(model.dir().join(".hello.txt.2-0.part"), "hel").unwrap();
        model.install_from(&url, &[&HELLO], |_| {}).await.unwrap();
        let mut left = names(model.dir());
        left.sort();
        assert_eq!(left, [".hello.txt.2-0.part", "hello.txt"]);
        std::fs::remove_dir_all(model.dir()).unwrap();
    }

    #[test]
    fn an_empty_folder_is_not_installed() {
        assert!(!Model::new(temp("none")).is_installed());
    }
}
