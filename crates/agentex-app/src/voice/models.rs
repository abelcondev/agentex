//! The voice models on this Mac: whether they are here, and downloading
//! and removing them. Settings › Voice shows it; only a click there uses the
//! network.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use agentex_voice_input::{DownloadEvent, ModelStatus, ModelStore};
use agentex_voice_output::Model;
use futures::StreamExt as _;
use gpui_kit::{Context, SharedString, Task};

/// Each download has its own slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Which {
    /// What hears the user: Parakeet.
    Hearing,
    /// What reads Spanish replies aloud: Pocket TTS.
    Speech,
    /// The same for English.
    English,
}

impl Which {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Hearing => "Speech recognition",
            Self::Speech => "Spanish voice",
            Self::English => "English voice",
        }
    }
}

/// Where a model is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// `kept` bytes, of `total`, are left from a download that stopped.
    Missing {
        kept: u64,
        total: u64,
    },
    Downloading {
        done: u64,
        total: u64,
    },
    /// Everything arrived and is being checked.
    Verifying,
    Ready,
}

/// A download under way. Dropping it stops it.
struct Download {
    done: Arc<AtomicU64>,
    /// What it downloads, which may be only the voice.
    total: u64,
    verifying: bool,
    _task: Task<()>,
}

#[derive(Default)]
struct Slot {
    download: Option<Download>,
    /// Why the last download or removal failed.
    error: Option<SharedString>,
}

pub(crate) struct Models {
    rt: tokio::runtime::Handle,
    pub(crate) hearing: ModelStore,
    speech: Model,
    english: Model,
    slots: [Slot; 3],
}

impl Models {
    pub(crate) fn new(rt: tokio::runtime::Handle, data: &Path) -> Self {
        Self {
            rt,
            hearing: ModelStore::new(data.join("models")),
            speech: Model::new(data.join("voice/pocket-tts-es")),
            english: Model::english(data.join("voice/pocket-tts-en")),
            slots: Default::default(),
        }
    }

    /// The model `which` reads with, if it is one that reads.
    pub(crate) fn reader(&self, which: Which) -> Option<&Model> {
        match which {
            Which::Hearing => None,
            Which::Speech => Some(&self.speech),
            Which::English => Some(&self.english),
        }
    }

    /// Where `which` is.
    pub(crate) fn state(&self, which: Which) -> State {
        if let Some(d) = &self.slots[which as usize].download {
            if d.verifying {
                return State::Verifying;
            }
            return State::Downloading {
                done: d.done.load(Ordering::Relaxed),
                total: d.total,
            };
        }
        match self.reader(which) {
            None => match self.hearing.status() {
                ModelStatus::Ready => State::Ready,
                ModelStatus::Missing { downloaded } => State::Missing {
                    kept: downloaded,
                    total: self.bytes(which),
                },
            },
            Some(model) if model.is_installed() => State::Ready,
            // With the model here, only the voice is downloaded.
            Some(model) => State::Missing {
                kept: 0,
                total: model.missing_bytes(),
            },
        }
    }

    pub(crate) fn ready(&self, which: Which) -> bool {
        self.state(which) == State::Ready
    }

    pub(crate) fn error(&self, which: Which) -> Option<SharedString> {
        self.slots[which as usize].error.clone()
    }

    /// What `which` takes once installed.
    pub(crate) fn bytes(&self, which: Which) -> u64 {
        self.reader(which)
            .map_or(self.hearing.spec().bytes, |model| model.bytes())
    }

    /// Downloads what is missing, going on from where an earlier try stopped
    /// if the model allows it.
    pub(crate) fn download(&mut self, which: Which, cx: &mut Context<Self>) {
        let model = self.reader(which).cloned();
        let total = model
            .as_ref()
            .map_or_else(|| self.bytes(which), Model::missing_bytes);
        let slot = &mut self.slots[which as usize];
        if slot.download.is_some() {
            return;
        }
        slot.error = None;
        let done = Arc::new(AtomicU64::new(0));
        let task = match model {
            None => {
                let mut events = self.hearing.download();
                let done = done.clone();
                cx.spawn(async move |this, cx| {
                    while let Some(event) = events.next().await {
                        let alive = this.update(cx, |this, cx| {
                            match event {
                                DownloadEvent::Progress { done: got, .. } => {
                                    done.store(got, Ordering::Relaxed)
                                }
                                DownloadEvent::Verifying => this.verifying(which),
                                DownloadEvent::Ready => this.ended(which, Ok(())),
                                DownloadEvent::Failed(e) => this.ended(which, Err(e.to_string())),
                            }
                            cx.notify();
                        });
                        if alive.is_err() {
                            break;
                        }
                    }
                })
            }
            Some(model) => {
                let got = done.clone();
                let job = Abort(self.rt.spawn(async move {
                    model
                        .install(|bytes, _| got.store(bytes, Ordering::Relaxed))
                        .await
                }));
                cx.spawn(async move |this, cx| {
                    let mut job = job;
                    let tick = Duration::from_millis(250);
                    let result = loop {
                        // Redraw the progress while it downloads.
                        let timer = cx.background_executor().timer(tick);
                        match futures::future::select(&mut job.0, Box::pin(timer)).await {
                            futures::future::Either::Left((result, _)) => break result,
                            futures::future::Either::Right(_) => {
                                if this.update(cx, |_, cx| cx.notify()).is_err() {
                                    return;
                                }
                            }
                        }
                    };
                    let result = match result {
                        Ok(result) => result.map_err(|e| e.to_string()),
                        Err(e) => Err(e.to_string()),
                    };
                    let _ = this.update(cx, |this, cx| {
                        this.ended(which, result);
                        cx.notify();
                    });
                })
            }
        };
        self.slots[which as usize].download = Some(Download {
            done,
            total,
            verifying: false,
            _task: task,
        });
        cx.notify();
    }

    fn verifying(&mut self, which: Which) {
        if let Some(d) = &mut self.slots[which as usize].download {
            d.verifying = true;
        }
    }

    fn ended(&mut self, which: Which, result: Result<(), String>) {
        let slot = &mut self.slots[which as usize];
        slot.download = None;
        slot.error = result.err().map(Into::into);
    }

    /// Stops a download. Parakeet keeps what arrived for the next try.
    pub(crate) fn cancel(&mut self, which: Which, cx: &mut Context<Self>) {
        self.slots[which as usize].download = None;
        cx.notify();
    }

    /// Deletes a model's files. Whoever has it loaded lets go of it first.
    pub(crate) fn remove(&mut self, which: Which, cx: &mut Context<Self>) {
        let removed = match which {
            Which::Hearing => self.hearing.remove(),
            Which::Speech | Which::English => {
                match std::fs::remove_dir_all(if which == Which::English {
                    self.english.dir()
                } else {
                    self.speech.dir()
                }) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    other => other,
                }
            }
        };
        self.slots[which as usize].error = removed
            .err()
            .map(|e| format!("could not delete the model: {e}").into());
        cx.notify();
    }
}

/// Stops the tokio task when dropped: dropping its handle would not.
struct Abort<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for Abort<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}
