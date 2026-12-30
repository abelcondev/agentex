//! The inference thread: one per [`crate::VoiceInput`], so runs never overlap
//! and results come back in the order they were asked for.

use crate::{Engine, Error};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

/// Where a result goes. Always answers: with an error if the job is dropped,
/// so that nobody waits for a thread that is gone.
pub(crate) struct Reply<T>(Option<Answer<T>>);

type Answer<T> = Box<dyn FnOnce(Result<T, Error>) + Send>;

impl<T> Reply<T> {
    pub(crate) fn new(answer: impl FnOnce(Result<T, Error>) + Send + 'static) -> Self {
        Self(Some(Box::new(answer)))
    }

    fn send(mut self, result: Result<T, Error>) {
        if let Some(answer) = self.0.take() {
            answer(result);
        }
    }
}

impl<T> Drop for Reply<T> {
    fn drop(&mut self) {
        if let Some(answer) = self.0.take() {
            answer(Err(Error::Recognition("it was shut down".into())));
        }
    }
}

pub(crate) enum Job {
    /// Loads the model ahead of its first use.
    Load(Reply<()>),
    Run {
        pcm: Vec<f32>,
        /// Set once nobody wants the result: the run is skipped. One that has
        /// started cannot be stopped: Parakeet looks only before it begins.
        stale: Arc<AtomicBool>,
        reply: Reply<Ran>,
    },
    /// Frees the model; the next job loads it again.
    Unload,
    /// Frees the model, drops the sender to say so and ends the thread.
    Quit(Option<Sender<()>>),
}

pub(crate) struct Ran {
    pub(crate) text: String,
    pub(crate) took: Duration,
}

pub(crate) fn spawn(engine: Arc<dyn Engine>) -> Sender<Job> {
    let (tx, rx) = mpsc::channel();
    WORKERS.lock().unwrap().push(tx.clone());
    std::thread::Builder::new()
        .name("voice-inference".into())
        .spawn(move || run(engine, rx))
        .expect("spawn the voice inference thread");
    tx
}

fn run(engine: Arc<dyn Engine>, jobs: Receiver<Job>) {
    // Someone is waiting for these words: go before the builds and tests that
    // agents run at the same time.
    #[cfg(target_os = "macos")]
    // SAFETY: only changes the scheduling of the calling thread.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
    let mut loaded = None;
    for job in jobs {
        match job {
            Job::Load(reply) => {
                let result = match loaded {
                    Some(_) => Ok(()),
                    None => engine.load().map(|r| loaded = Some(r)),
                };
                reply.send(result);
            }
            Job::Run { pcm, stale, reply } => {
                if stale.load(Ordering::SeqCst) {
                    continue;
                }
                // Asked only to know that everything before it is done.
                if pcm.is_empty() {
                    reply.send(Ok(Ran {
                        text: String::new(),
                        took: Duration::ZERO,
                    }));
                    continue;
                }
                if loaded.is_none() {
                    match engine.load() {
                        Ok(r) => loaded = Some(r),
                        Err(e) => {
                            reply.send(Err(e));
                            continue;
                        }
                    }
                }
                let recognizer = loaded.as_mut().expect("loaded above");
                let started = Instant::now();
                reply.send(recognizer.transcribe(&pcm).map(|text| Ran {
                    text,
                    took: started.elapsed(),
                }));
            }
            Job::Quit(done) => {
                // Before the channel closes, which is what the exit handler
                // takes to mean that the model is gone.
                drop(loaded.take());
                drop(done);
                return;
            }
            Job::Unload => loaded = None,
        }
    }
}

static WORKERS: Mutex<Vec<Sender<Job>>> = Mutex::new(Vec::new());

/// Frees every model when the process exits: ggml aborts it if one is still
/// on the GPU by then, and an app that quits does not drop its globals.
///
/// Exit handlers run last registered first, and ggml registers its own the
/// first time the GPU is used: call this after that and before loading.
pub(crate) fn free_at_exit() {
    static REGISTER: Once = Once::new();

    extern "C" fn free() {
        let workers = match WORKERS.try_lock() {
            Ok(mut workers) => std::mem::take(&mut *workers),
            Err(_) => return,
        };
        for tx in workers {
            let (done, freed) = mpsc::channel();
            // Ends the thread, so that a session still open cannot make it load
            // the model again.
            if tx.send(Job::Quit(Some(done))).is_ok() {
                // A run that is under way takes well under a second.
                let _ = freed.recv_timeout(Duration::from_secs(3));
            }
        }
    }
    REGISTER.call_once(|| {
        // SAFETY: `free` is a plain function that does not unwind: it takes no
        // poisoned lock and ignores channel errors.
        unsafe { libc::atexit(free) };
    });
}
