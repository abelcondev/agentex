//! The speech model on disk: whether it is there, and getting it.

use crate::Error;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures::channel::oneshot;
use futures::{Stream, StreamExt};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

/// A model file: where it comes from and what it must be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelSpec {
    pub name: &'static str,
    /// Show or link beside the download: its licence asks for attribution.
    pub credit: &'static str,
    pub file: &'static str,
    pub url: &'static str,
    pub bytes: u64,
    pub sha256: &'static str,
}

/// NVIDIA's multilingual Parakeet (25 European languages, Spanish among them),
/// converted for transcribe.cpp and quantized to 8 bits, at a fixed revision.
pub const PARAKEET_V3: ModelSpec = ModelSpec {
    name: "Parakeet TDT 0.6B v3",
    credit: "Parakeet TDT 0.6B v3 by NVIDIA, CC BY 4.0, converted to GGUF by handy-computer",
    file: "parakeet-tdt-0.6b-v3-Q8_0.gguf",
    url: "https://huggingface.co/handy-computer/parakeet-tdt-0.6b-v3-gguf/resolve/d8d8c32cb2017c57e5307767343e97870f8a7f53/parakeet-tdt-0.6b-v3-Q8_0.gguf",
    bytes: 739_508_576,
    sha256: "5859f77944efcd8eafa23a6350731960b2b55b2203df51f319665c807d802cc7",
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelStatus {
    Ready,
    /// `downloaded` bytes are kept from a download that stopped.
    Missing {
        downloaded: u64,
    },
}

/// The folder models are kept in.
#[derive(Debug, Clone)]
pub struct ModelStore {
    dir: PathBuf,
    spec: ModelSpec,
}

impl ModelStore {
    /// `dir` is created when something is downloaded into it.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self::with_spec(dir, PARAKEET_V3)
    }

    pub fn with_spec(dir: impl Into<PathBuf>, spec: ModelSpec) -> Self {
        Self {
            dir: dir.into(),
            spec,
        }
    }

    pub fn spec(&self) -> &ModelSpec {
        &self.spec
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(self.spec.file)
    }

    fn part(&self) -> PathBuf {
        self.dir.join(format!("{}.part", self.spec.file))
    }

    /// Looks at the file's size only: its contents were checked when it was
    /// downloaded. Cheap enough to call while drawing.
    pub fn status(&self) -> ModelStatus {
        let size = |path: &Path| fs::metadata(path).map_or(0, |m| m.len());
        if size(&self.path()) == self.spec.bytes {
            ModelStatus::Ready
        } else {
            ModelStatus::Missing {
                downloaded: size(&self.part()),
            }
        }
    }

    pub fn is_ready(&self) -> bool {
        self.status() == ModelStatus::Ready
    }

    /// Deletes the model and any partial download. Fails with
    /// [`io::ErrorKind::ResourceBusy`] while it is being downloaded.
    pub fn remove(&self) -> io::Result<()> {
        // Held while deleting, so that no download starts in between.
        let _part = match self.part().exists() {
            true => Some(self.lock_part()?),
            false => None,
        };
        for path in [self.path(), self.part()] {
            match fs::remove_file(path) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
        }
        Ok(())
    }

    /// Downloads the model on its own thread, resuming what an earlier try
    /// left. This is the only thing here that uses the network.
    pub fn download(&self) -> Download {
        let (tx, rx) = unbounded();
        let (stop_tx, stop) = oneshot::channel();
        let store = self.clone();
        let failed = tx.clone();
        let spawned = std::thread::Builder::new()
            .name("voice-model-download".into())
            .spawn(move || {
                let last = match store.fetch(&tx, stop) {
                    Ok(()) => DownloadEvent::Ready,
                    Err(e) => DownloadEvent::Failed(e),
                };
                let _ = tx.unbounded_send(last);
            });
        if let Err(e) = spawned {
            let e = Error::Download(e.to_string());
            let _ = failed.unbounded_send(DownloadEvent::Failed(e));
        }
        Download { rx, _stop: stop_tx }
    }

    /// Opens the partial download for this process alone, until it is closed.
    fn lock_part(&self) -> io::Result<File> {
        loop {
            let part = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(self.part())?;
            match part.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Err(io::ErrorKind::ResourceBusy.into()),
                Err(TryLockError::Error(e)) => return Err(e),
            }
            // It may have been deleted or renamed before it was locked.
            let named = fs::metadata(self.part()).map(|m| m.ino());
            if named.is_ok_and(|ino| part.metadata().is_ok_and(|m| m.ino() == ino)) {
                return Ok(part);
            }
        }
    }

    fn fetch(
        &self,
        events: &UnboundedSender<DownloadEvent>,
        stop: oneshot::Receiver<()>,
    ) -> Result<(), Error> {
        let failed = |e: io::Error| Error::Download(e.to_string());
        fs::create_dir_all(&self.dir).map_err(failed)?;
        let mut part = self.lock_part().map_err(|e| match e.kind() {
            io::ErrorKind::ResourceBusy => Error::DownloadBusy,
            _ => failed(e),
        })?;
        if self.is_ready() {
            // Another download finished between the click and the lock.
            let _ = fs::remove_file(self.part());
            return Ok(());
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(failed)?
            .block_on(async {
                tokio::select! {
                    result = self.transfer(&mut part, events) => result,
                    _ = stop => Err(Error::Download("cancelled".into())),
                }
            })?;
        let _ = events.unbounded_send(DownloadEvent::Verifying);
        if digest(&mut part).map_err(failed)? != self.spec.sha256 {
            let _ = fs::remove_file(self.part());
            return Err(Error::Download(
                "the file arrived damaged; download it again".into(),
            ));
        }
        part.sync_all().map_err(failed)?;
        fs::rename(self.part(), self.path()).map_err(failed)
    }

    async fn transfer(
        &self,
        part: &mut File,
        events: &UnboundedSender<DownloadEvent>,
    ) -> Result<(), Error> {
        let http = |e: reqwest::Error| Error::Download(e.without_url().to_string());
        let disk = |e: io::Error| Error::Download(e.to_string());
        let total = self.spec.bytes;
        let mut done = part.seek(SeekFrom::End(0)).map_err(disk)?;
        if done > total {
            part.set_len(0).map_err(disk)?;
            done = part.seek(SeekFrom::Start(0)).map_err(disk)?;
        }
        let progress = |done| {
            let _ = events.unbounded_send(DownloadEvent::Progress { done, total });
        };
        progress(done);
        if done == total {
            return Ok(());
        }
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(30))
            .build()
            .map_err(http)?;
        let mut request = client.get(self.spec.url);
        if done > 0 {
            request = request.header("Range", format!("bytes={done}-"));
        }
        let mut response = request
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(http)?;
        let resumed = response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
        let expected = if resumed { total - done } else { total };
        if response.content_length() != Some(expected) {
            // A proxy's page, say: it must not end up in the file.
            return Err(Error::Download(
                "the server answered with something else".into(),
            ));
        }
        if done > 0 && !resumed {
            // The server sends it whole.
            part.set_len(0).map_err(disk)?;
            done = part.seek(SeekFrom::Start(0)).map_err(disk)?;
        }
        let mut told = Instant::now();
        while let Some(bytes) = response.chunk().await.map_err(http)? {
            done += bytes.len() as u64;
            if done > total {
                break;
            }
            part.write_all(&bytes).map_err(disk)?;
            if told.elapsed() >= Duration::from_millis(100) {
                told = Instant::now();
                progress(done);
            }
        }
        if done != total {
            return Err(Error::Download(format!(
                "expected {total} bytes, got {done}"
            )));
        }
        progress(done);
        Ok(())
    }
}

fn digest(file: &mut File) -> io::Result<String> {
    file.seek(SeekFrom::Start(0))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadEvent {
    /// Bytes on disk, counting what an earlier try left.
    Progress {
        done: u64,
        total: u64,
    },
    /// Everything arrived and is being checked (a second or two).
    Verifying,
    Ready,
    Failed(Error),
}

/// A download under way: a [`Stream`] that ends after `Ready` or `Failed`.
/// Dropping it stops the download and keeps what arrived for the next try.
pub struct Download {
    rx: UnboundedReceiver<DownloadEvent>,
    /// Dropped with the download, which is what stops it.
    _stop: oneshot::Sender<()>,
}

impl Stream for Download {
    type Item = DownloadEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<DownloadEvent>> {
        self.rx.poll_next_unpin(cx)
    }
}

#[cfg(test)]
#[path = "model_tests.rs"]
mod tests;
