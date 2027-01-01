//! Sessions: what a chat holds while the user talks to it.

use crate::audio::{Microphone, Sink, SystemMicrophone};
use crate::resample::Resampler;
use crate::segment::{Detector, FRAME, ONSET, Segmenter, Step, decibels};
use crate::turns::{Turn, join};
use crate::worker::{self, Job, Ran, Reply};
use crate::{Engine, Error, ModelStore};
use futures::Stream;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use std::any::Any;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

/// Through speakers, with nobody talking, the echo left of the app's voice was
/// at -62 dBFS (median of the frames that sound like a voice).
const LEAST_LEVEL: f32 = -45.0;
/// While that voice plays, moments of its echo reach -41 dBFS. Whoever talks
/// over someone else raises their voice.
const OVER_PLAYBACK: f32 = 8.0;

/// How turns end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Everything said until [`Session::finish`] is one turn, pauses included.
    Dictation,
    /// After [`Options::end_silence`], unfinished turns can wait up to five seconds total.
    Conversation,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Options {
    pub mode: Mode,
    /// The silence that counts as having stopped speaking.
    pub end_silence: Duration,
    /// The quietest voice that starts a turn, in dBFS. What an [echo
    /// canceller](crate::EchoCancellingMicrophone) leaves of the app's own
    /// voice still sounds like one, only fainter than anybody's.
    pub least_level: f32,
}

impl Options {
    pub fn dictation() -> Self {
        Self {
            mode: Mode::Dictation,
            end_silence: Duration::from_millis(500),
            // Dictation stays editable, so even a whisper counts.
            least_level: -100.0,
        }
    }

    pub fn conversation() -> Self {
        Self {
            mode: Mode::Conversation,
            end_silence: Duration::from_millis(800),
            least_level: LEAST_LEVEL,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// The microphone is on.
    Listening,
    /// The microphone is released; the open turn is kept.
    Paused,
    /// The microphone is released (by [`Session::finish`], or because it went
    /// away); the last text is on its way.
    Finishing,
}

/// What happens in a session, in order. The stream ends after `Finished` or
/// `Failed`, or without either once the session is cancelled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    State(State),
    SpeechStarted,
    SpeechEnded,
    /// The whole text of the turn so far. Replaces the previous one: words
    /// already shown may change.
    Partial {
        turn: u64,
        text: String,
    },
    /// The definitive text of the turn, never empty.
    Final {
        turn: u64,
        text: String,
    },
    /// The turn ended without words (a cough, a noise): drop its partials.
    NothingSaid {
        turn: u64,
    },
    Finished,
    Failed(Error),
}

/// The app's voice input: the model, the inference thread and the microphone.
/// Create one and clone it. The model is freed once every clone
/// and [`Session`] is dropped.
#[derive(Clone)]
pub struct VoiceInput {
    inner: Arc<Inner>,
}

struct Inner {
    microphone: Arc<dyn Microphone>,
    engine: Arc<dyn Engine>,
    jobs: Sender<Job>,
    active: Mutex<Option<Handle>>,
    detector: fn() -> Detector,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.jobs.send(Job::Quit(None));
    }
}

impl VoiceInput {
    /// Uses the system microphone and the model in `store`. Loads nothing yet.
    pub fn new(store: ModelStore) -> Self {
        Self::with_parts(Arc::new(SystemMicrophone), Arc::new(store))
    }

    /// Uses another source of audio or another recognizer, as tests do.
    pub fn with_parts(microphone: Arc<dyn Microphone>, engine: Arc<dyn Engine>) -> Self {
        Self::build(microphone, engine, Detector::voice)
    }

    fn build(
        microphone: Arc<dyn Microphone>,
        engine: Arc<dyn Engine>,
        detector: fn() -> Detector,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                jobs: worker::spawn(engine.clone()),
                microphone,
                engine,
                active: Mutex::new(None),
                detector,
            }),
        }
    }

    /// Starts listening for `chat`, asking for the microphone if needed. There
    /// is one microphone: a session that was still open, in any chat, is
    /// cancelled. Fails right away only when the model is missing; what
    /// goes wrong later arrives as [`Event::Failed`].
    pub fn start(
        &self,
        chat: impl Into<String>,
        options: Options,
    ) -> Result<(Session, Events), Error> {
        self.inner.engine.check()?;
        let (tx, rx) = channel();
        let (events_tx, events_rx) = unbounded();
        let handle = Handle {
            tx: tx.clone(),
            shared: Arc::default(),
        };
        let previous = self.inner.active.lock().unwrap().replace(handle.clone());
        if let Some(previous) = previous {
            previous.cancel();
        }
        let mut run = Run {
            mode: options.mode,
            tx,
            events: events_tx,
            shared: handle.shared.clone(),
            microphone: self.inner.microphone.clone(),
            jobs: self.inner.jobs.clone(),
            allowed: false,
            paused: false,
            muted: false,
            finishing: false,
            failure: None,
            capture: None,
            captures: 0,
            resampler: None,
            pending: Vec::new(),
            segmenter: Segmenter::new(
                (self.inner.detector)(),
                options.end_silence,
                options.least_level,
            ),
            turn: None,
            turns: 0,
            dropped: 0,
            texts: HashMap::new(),
            pauses: HashMap::new(),
            extra: 0,
            held: None,
            partial: None,
            runs: 0,
            took: Duration::ZERO,
            waiting: 0,
        };
        run.segmenter.conversation = options.mode == Mode::Conversation;
        std::thread::Builder::new()
            .name("voice-session".into())
            .spawn(move || run.run(rx))
            .map_err(|e| Error::Microphone(e.to_string()))?;
        let events = Events {
            rx: events_rx,
            shared: handle.shared.clone(),
        };
        let chat = chat.into();
        let _voice = self.inner.clone();
        let session = Session {
            chat,
            handle,
            _voice,
        };
        Ok((session, events))
    }

    /// Loads the model now (about half a second) so the first words don't wait.
    /// [`VoiceInput::start`] does it too.
    pub fn preload(&self) {
        let _ = self.inner.jobs.send(Job::Load(Reply::new(|_| {})));
    }

    /// Frees the model's memory (about 0.8 GB). It loads again when needed.
    pub fn unload(&self) {
        let _ = self.inner.jobs.send(Job::Unload);
    }
}

/// An open microphone session of one chat. Dropping it cancels it. No method
/// blocks.
pub struct Session {
    chat: String,
    handle: Handle,
    /// Keeps the inference thread for as long as there may be work for it.
    _voice: Arc<Inner>,
}

impl Session {
    /// The chat it was started for: its text belongs nowhere else.
    pub fn chat(&self) -> &str {
        &self.chat
    }

    /// Releases the microphone and keeps the turn that was open.
    pub fn pause(&self) {
        self.handle.send(Msg::Pause);
    }

    /// Takes the microphone again and goes on with the open turn.
    pub fn resume(&self) {
        self.handle.send(Msg::Resume);
    }

    /// Stops hearing without releasing the microphone, or hears again. What was
    /// being said is dropped, with a [`Event::NothingSaid`].
    ///
    /// For the first seconds an [echo canceller](crate::EchoCancellingMicrophone)
    /// spends learning the room: it learns only from an open microphone, and
    /// until then what it lets through is not the user.
    pub fn mute(&self, muted: bool) {
        self.handle.send(Msg::Mute(muted));
    }

    /// Tells whether the app is playing speech. Meanwhile, it takes a clearer
    /// voice to start a turn: part of what is heard may be its echo.
    pub fn over_playback(&self, playing: bool) {
        self.handle.send(Msg::OverPlayback(playing));
    }

    /// Releases the microphone, delivers the text of what was said and ends
    /// with [`Event::Finished`]. Keep the session until then.
    pub fn finish(&self) {
        self.handle.send(Msg::Finish);
    }

    /// Releases the microphone and discards everything: from this call on,
    /// [`Events`] delivers nothing, not even what was already queued.
    pub fn cancel(&self) {
        self.handle.cancel();
    }

    /// How loud the microphone is right now, from 0 to 1. Meant to be read on
    /// every frame of an animation; 0 when nothing is being captured.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.handle.shared.level.load(Ordering::Relaxed))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// The events of one session, as a [`Stream`] any executor can poll.
pub struct Events {
    rx: UnboundedReceiver<Event>,
    shared: Arc<Shared>,
}

impl Stream for Events {
    type Item = Event;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Event>> {
        if self.shared.cancelled.load(Ordering::SeqCst) {
            return Poll::Ready(None);
        }
        Pin::new(&mut self.rx).poll_next(cx)
    }
}

#[derive(Default)]
struct Shared {
    cancelled: Arc<AtomicBool>,
    /// The bits of an `f32`.
    level: AtomicU32,
}

#[derive(Clone)]
struct Handle {
    tx: Sender<Msg>,
    shared: Arc<Shared>,
}

impl Handle {
    fn send(&self, msg: Msg) {
        // Fails once the session is over, when there is nothing to do.
        let _ = self.tx.send(msg);
    }

    fn cancel(&self) {
        self.shared.cancelled.store(true, Ordering::SeqCst);
        self.send(Msg::Cancel);
    }
}

pub(crate) enum Msg {
    Allowed(Result<(), Error>),
    Loaded(Result<(), Error>),
    Audio {
        capture: u64,
        samples: Vec<f32>,
        rate: u32,
    },
    Lost {
        capture: u64,
        reason: String,
    },
    Ran {
        run: u64,
        kind: Kind,
        turn: u64,
        result: Result<Ran, Error>,
    },
    Pause,
    Resume,
    Mute(bool),
    OverPlayback(bool),
    Finish,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The live text of the open part.
    Partial,
    /// A closed part of a turn that goes on.
    Part,
    /// The last part of a turn.
    Last,
}

/// The session over: `Some` if something went wrong.
struct Over(Option<Error>);

/// Audio and recognition can reach a boundary in either order. Absence
/// means the deadline passed or the turn was complete.
enum Pause {
    Listening,
    Resumed,
    Muted,
}

struct Transcript {
    turn: u64,
    text: String,
    /// Bytes from earlier segments that already passed the volume check.
    accepted: usize,
}

/// The session's own thread: owns the capture and decides, one message at a
/// time, what each piece of audio and each result means.
struct Run {
    mode: Mode,
    tx: Sender<Msg>,
    events: UnboundedSender<Event>,
    shared: Arc<Shared>,
    microphone: Arc<dyn Microphone>,
    jobs: Sender<Job>,
    allowed: bool,
    paused: bool,
    muted: bool,
    finishing: bool,
    /// What to report once the last text is out.
    failure: Option<Error>,
    /// The open microphone: dropping it releases the device.
    capture: Option<Box<dyn Any + Send>>,
    /// Captures opened so far. Audio of any but the last is late.
    captures: u64,
    resampler: Option<(u32, Resampler)>,
    /// Audio at 16 kHz that does not fill a frame yet.
    pending: Vec<f32>,
    segmenter: Segmenter,
    turn: Option<Turn>,
    turns: u64,
    /// The last turn dropped by muting: late text of its parts is ignored.
    dropped: u64,
    /// The text of the closed parts of each turn without a final text.
    // Indexed by audio segment. Keep the first segment's ID across a pause.
    texts: HashMap<u64, Transcript>,
    pauses: HashMap<u64, Pause>,
    /// Frames since SpeechEnded, beyond the configured threshold.
    extra: usize,
    /// Only the latest pause can still be waiting for speech.
    held: Option<(u64, String)>,
    /// The partial being worked on: its run, and what tells it is stale.
    partial: Option<(u64, Arc<AtomicBool>)>,
    runs: u64,
    took: Duration,
    /// Parts whose text has not arrived. They are never skipped.
    waiting: usize,
}

impl Run {
    fn run(mut self, rx: Receiver<Msg>) {
        let tx = self.tx.clone();
        self.microphone.authorize(Box::new(move |allowed| {
            let _ = tx.send(Msg::Allowed(allowed));
        }));
        let tx = self.tx.clone();
        let _ = self.jobs.send(Job::Load(Reply::new(move |loaded| {
            let _ = tx.send(Msg::Loaded(loaded));
        })));
        let over = loop {
            // `self.tx` keeps the channel open.
            let Ok(msg) = rx.recv() else { break Over(None) };
            if self.shared.cancelled.load(Ordering::SeqCst) {
                break Over(None);
            }
            if let Err(over) = self.handle(msg) {
                break over;
            }
        };
        self.release();
        self.drop_partial();
        let last = match over.0 {
            Some(e) => Event::Failed(e),
            None => Event::Finished,
        };
        // Not delivered if the session was cancelled.
        self.emit(last);
    }

    fn handle(&mut self, msg: Msg) -> Result<(), Over> {
        match msg {
            Msg::Allowed(result) => {
                result.map_err(|e| Over(Some(e)))?;
                self.allowed = true;
                self.listen()?;
            }
            Msg::Loaded(result) => result.map_err(|e| Over(Some(e)))?,
            Msg::Audio {
                capture,
                samples,
                rate,
            } => {
                if self.capture.is_some() && capture == self.captures {
                    self.audio(&samples, rate);
                }
            }
            Msg::Lost { capture, reason } => {
                if self.capture.is_some() && capture == self.captures {
                    // What was said before is not lost with it.
                    self.failure = Some(Error::Microphone(reason));
                    self.finish();
                }
            }
            Msg::Ran {
                run,
                kind,
                turn,
                result,
            } => self.ran(run, kind, turn, result)?,
            Msg::Pause => {
                if !self.paused && !self.finishing {
                    self.paused = true;
                    self.release();
                    self.emit(Event::State(State::Paused));
                }
            }
            Msg::Resume => {
                if self.paused && !self.finishing {
                    self.paused = false;
                    self.listen()?;
                }
            }
            Msg::Mute(muted) => {
                if muted && !self.muted && !self.finishing {
                    self.resolve_pause(Some(Pause::Muted));
                    self.drop_turn(false);
                }
                self.muted = muted;
            }
            Msg::OverPlayback(playing) => {
                self.segmenter
                    .raise(if playing { OVER_PLAYBACK } else { 0.0 })
            }
            Msg::Finish => self.finish(),
            Msg::Cancel => return Err(Over(None)),
        }
        if self.finishing && self.waiting == 0 {
            return Err(Over(self.failure.take()));
        }
        Ok(())
    }

    fn finish(&mut self) {
        if !self.finishing {
            self.finishing = true;
            self.release();
            self.emit(Event::State(State::Finishing));
            self.resolve_pause(None);
            self.end_turn();
        }
    }

    /// Forgets the open turn as if nothing had been said.
    fn drop_turn(&mut self, too_faint: bool) {
        if self.segmenter.reset() {
            self.emit(Event::SpeechEnded);
        }
        self.pending.clear();
        self.shared.level.store(0, Ordering::Relaxed);
        self.drop_partial();
        if let Some(turn) = self.turn.take() {
            self.dropped = turn.id;
            // A rejected continuation cannot invalidate earlier speech.
            // Muting, on the other hand, discards the whole open message.
            let previous = turn.id - 1;
            if matches!(self.pauses.get(&previous), Some(Pause::Resumed)) {
                if too_faint {
                    self.pauses.remove(&previous);
                } else {
                    self.pauses.insert(previous, Pause::Muted);
                }
            }
            let mut id = turn.id;
            if let Some(mut transcript) = self.texts.remove(&turn.id) {
                id = transcript.turn;
                if too_faint && transcript.accepted > 0 {
                    transcript.text.truncate(transcript.accepted);
                    self.emit(Event::Final {
                        turn: id,
                        text: transcript.text,
                    });
                    return;
                }
            }
            self.emit(Event::NothingSaid { turn: id });
        }
    }

    fn emit(&self, event: Event) {
        let _ = self.events.unbounded_send(event);
    }

    /// Opens the microphone if it should be on.
    fn listen(&mut self) -> Result<(), Over> {
        if !self.allowed || self.paused || self.finishing || self.capture.is_some() {
            return Ok(());
        }
        self.captures += 1;
        let sink = Sink {
            tx: self.tx.clone(),
            capture: self.captures,
        };
        let capture = self.microphone.open(sink).map_err(|e| Over(Some(e)))?;
        self.capture = Some(capture);
        self.emit(Event::State(State::Listening));
        Ok(())
    }

    fn release(&mut self) {
        self.capture = None;
        self.shared.level.store(0, Ordering::Relaxed);
        self.resampler = None;
        self.pending.clear();
        self.segmenter.interrupted();
    }

    fn audio(&mut self, samples: &[f32], rate: u32) {
        if self.muted {
            return;
        }
        self.shared
            .level
            .store(loudness(samples).to_bits(), Ordering::Relaxed);
        if self.resampler.as_ref().is_none_or(|(r, _)| *r != rate) {
            self.resampler = Some((rate, Resampler::new(rate)));
        }
        let (_, resampler) = self.resampler.as_mut().expect("set above");
        let mut pending = std::mem::take(&mut self.pending);
        resampler.push(samples, &mut pending);
        let whole = pending.len() / FRAME * FRAME;
        for frame in pending[..whole].as_chunks::<FRAME>().0 {
            self.frame(frame);
        }
        pending.drain(..whole);
        self.pending = pending;
    }

    fn frame(&mut self, frame: &[f32]) {
        match self.segmenter.frame(frame) {
            Step::Quiet => {
                if self.held.is_some()
                    || matches!(self.pauses.get(&self.turns), Some(Pause::Listening))
                {
                    self.extra += 1;
                    if !self.segmenter.can_resume(self.extra) {
                        self.resolve_pause(None);
                    }
                }
                return;
            }
            Step::Started(audio) => {
                self.emit(Event::SpeechStarted);
                if self.turn.is_none() {
                    self.resolve_pause(Some(Pause::Resumed));
                    self.turns += 1;
                    self.turn = Some(Turn::new(self.turns));
                }
                self.push(&audio, ONSET as usize * FRAME);
            }
            Step::Speech { voiced } => self.push(
                if self.segmenter.suppress {
                    &[0.; FRAME]
                } else {
                    frame
                },
                if voiced { FRAME } else { 0 },
            ),
            Step::Ended => {
                self.push(frame, 0);
                self.emit(Event::SpeechEnded);
                match self.mode {
                    Mode::Conversation => {
                        if !self.segmenter.too_faint() && self.segmenter.can_resume(0) {
                            self.extra = 0;
                            self.pauses.insert(self.turns, Pause::Listening);
                        }
                        self.end_turn();
                    }
                    Mode::Dictation => {
                        let part = self.turn.as_mut().and_then(|t| Some((t.id, t.paused()?)));
                        if let Some((turn, pcm)) = part {
                            self.ask(Kind::Part, turn, pcm);
                        }
                    }
                }
            }
        }
        let Some(turn) = &mut self.turn else { return };
        let id = turn.id;
        if let Some(pcm) = turn.overlong() {
            self.ask(Kind::Part, id, pcm);
        } else if !self.segmenter.too_faint()
            && self.partial.is_none()
            && let Some(pcm) = turn.partial(self.took)
        {
            self.ask(Kind::Partial, id, pcm);
        }
    }

    fn push(&mut self, audio: &[f32], voice: usize) {
        if let Some(turn) = &mut self.turn {
            turn.push(audio, voice);
        }
    }

    /// None closes the window (timeout or explicit finish).
    fn resolve_pause(&mut self, action: Option<Pause>) {
        if let Some((turn, text)) = self.held.take() {
            if let Some(action) = action {
                self.continue_turn(self.turns, turn, text, action);
            } else {
                self.emit(Event::Final { turn, text });
            }
        } else if matches!(self.pauses.get(&self.turns), Some(Pause::Listening)) {
            // Remember what happened until the recognizer catches up.
            self.pauses.remove(&self.turns);
            if let Some(action) = action {
                self.pauses.insert(self.turns, action);
            }
        }
    }

    fn continue_turn(&mut self, segment: u64, turn: u64, text: String, action: Pause) {
        match action {
            Pause::Listening => {
                self.emit(Event::Partial {
                    turn,
                    text: text.clone(),
                });
                self.held = Some((turn, text));
            }
            Pause::Resumed => {
                // Recognition results arrive in order, before any of the next segment.
                self.texts.insert(
                    segment + 1,
                    Transcript {
                        turn,
                        accepted: text.len(),
                        text,
                    },
                );
            }
            Pause::Muted => self.emit(Event::NothingSaid { turn }),
        }
    }

    fn end_turn(&mut self) {
        if self.segmenter.too_faint() {
            self.drop_turn(true);
            return;
        }
        if let Some(mut turn) = self.turn.take() {
            // Asked for even if empty: the text of its other parts may still
            // be on its way, and results come in order.
            self.ask(Kind::Last, turn.id, turn.close());
        }
    }

    fn ask(&mut self, kind: Kind, turn: u64, pcm: Vec<f32>) {
        // A partial still waiting would only delay this.
        self.drop_partial();
        self.runs += 1;
        let run = self.runs;
        let stale = if kind == Kind::Partial {
            let stale = Arc::new(AtomicBool::new(false));
            self.partial = Some((run, stale.clone()));
            stale
        } else {
            self.waiting += 1;
            self.shared.cancelled.clone()
        };
        let tx = self.tx.clone();
        let reply = Reply::new(move |result| {
            let _ = tx.send(Msg::Ran {
                run,
                kind,
                turn,
                result,
            });
        });
        // If the thread is gone, the reply says so.
        let _ = self.jobs.send(Job::Run { pcm, stale, reply });
    }

    fn drop_partial(&mut self) {
        if let Some((_, stale)) = self.partial.take() {
            stale.store(true, Ordering::SeqCst);
        }
    }

    fn ran(
        &mut self,
        run: u64,
        kind: Kind,
        turn: u64,
        result: Result<Ran, Error>,
    ) -> Result<(), Over> {
        if kind == Kind::Partial {
            if self.partial.as_ref().is_none_or(|(p, _)| *p != run) {
                return Ok(());
            }
            self.partial = None;
            if let Err(Error::Recognition(_)) = result {
                // The next one covers the same words. If it keeps failing, the
                // definitive text reports it.
                return Ok(());
            }
        } else {
            self.waiting -= 1;
        }
        let ran = result.map_err(|e| Over(Some(e)))?;
        if kind == Kind::Part && turn == self.dropped {
            return Ok(());
        }
        let segment = turn;
        let (turn, before, accepted) = self
            .texts
            .get(&segment)
            .map_or((segment, "", 0), |t| (t.turn, t.text.as_str(), t.accepted));
        let text = join(before, &ran.text);
        match kind {
            Kind::Partial => {
                self.took = ran.took;
                if !text.is_empty() {
                    self.emit(Event::Partial { turn, text });
                }
            }
            Kind::Part => {
                // The words that no partial had time to show. With more speech
                // under way, the next partial brings them.
                let quiet = |t: &Turn| t.id == segment && t.is_closed();
                if !text.is_empty() && self.turn.as_ref().is_some_and(quiet) {
                    let text = text.clone();
                    self.emit(Event::Partial { turn, text });
                }
                self.texts.insert(
                    segment,
                    Transcript {
                        turn,
                        text,
                        accepted,
                    },
                );
            }
            Kind::Last => {
                self.texts.remove(&segment);
                let pause = self.pauses.remove(&segment);
                if let Some(action) = pause
                    && crate::turns::unfinished(&text)
                {
                    self.continue_turn(segment, turn, text, action);
                    return Ok(());
                }
                self.emit(if text.is_empty() {
                    Event::NothingSaid { turn }
                } else {
                    Event::Final { turn, text }
                });
            }
        }
        Ok(())
    }
}

/// How loud `samples` are, from 0 (a quiet room) to 1 (speaking up close).
fn loudness(samples: &[f32]) -> f32 {
    ((decibels(samples) + 55.0) / 45.0).clamp(0.0, 1.0)
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
