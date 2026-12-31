//! Turns of speech: who may speak now, what is still to be said and played,
//! and the thread that does it.
//!
//! Three parties share a [`Sound`]: the app (any thread), the speech thread,
//! which turns text into samples, and the system's audio thread, which takes
//! them. Everything they agree on is behind one lock, held only to move
//! memory, so an interruption takes effect in the next few milliseconds of
//! audio whatever the model is doing.

use crate::model::Model;
use crate::output::{DefaultOutput, Output, hurry};
use crate::pocket::{Pocket, SAMPLE_RATE};
use crate::text::Sentences;
use crate::{Error, Result};
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Audio made ahead of what is playing. More would only be thrown away by an
/// interruption.
const AHEAD: usize = 10 * SAMPLE_RATE as usize;
/// Interruptions and pauses fade over 5 ms: a hard cut clicks.
const FADE: usize = SAMPLE_RATE as usize / 200;
/// How loud speech goes on while [ducked](Speaker::duck).
const DUCKED: f32 = 0.25;
/// Quiet time after which the sound output is released.
const REST: Duration = Duration::from_secs(3);
/// An output that asks for nothing for this long is gone.
const STALLED: Duration = Duration::from_secs(3);

/// Turns text into samples. The model, or a stand-in under test.
pub trait Voice {
    /// Says `text`, handing audio to `play` as it is made, until it returns
    /// false.
    fn speak(&mut self, text: &str, play: &mut dyn FnMut(&[f32]) -> bool) -> Result<()>;
}

/// One turn of speech: the session it belongs to and its place in the order
/// of turns.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TurnId {
    pub session: Arc<str>,
    pub number: u64,
}

/// What happened, in order. After `Finished`, `Stopped` or `Failed`, nothing
/// more is heard or reported of that turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The model is in memory, after [`Speaker::prepare`].
    Ready,
    /// The turn's first audio went to the output.
    Started(TurnId),
    /// All of the turn was played.
    Finished(TurnId),
    /// The turn was interrupted, by a stop or by a newer turn.
    Stopped(TurnId),
    /// The turn ended in an error; no turn if it was
    /// [`prepare`](Speaker::prepare) that failed.
    Failed { turn: Option<TurnId>, error: Error },
}

/// The [`Event`]s of a [`Speaker`]: a `futures` stream.
pub type Events = UnboundedReceiver<Event>;

/// What the speaker is doing now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// No turn is open.
    Idle,
    /// A turn is open, with nothing to play yet: the model is loading, or the
    /// text or its first audio has not arrived.
    Waiting,
    Speaking,
    /// A turn is open and held by [`Speaker::pause`].
    Paused,
}

/// Says one turn at a time, on a thread of its own. No method blocks.
///
/// Holds the model in memory from the first turn (or
/// [`prepare`](Self::prepare)) until it is dropped, which also stops it.
pub struct Speaker {
    sound: Arc<Sound>,
}

impl Speaker {
    /// Costs nothing until it is used: the model may even be installed later.
    pub fn new(model: Model) -> (Self, Events) {
        Self::open(
            model.english,
            move || Pocket::load(&model).map(|pocket| Box::new(pocket) as Box<dyn Voice>),
            |sound| Box::new(DefaultOutput::new(sound)),
        )
    }

    #[doc(hidden)]
    pub fn with_parts(
        english: bool,
        load: impl Fn() -> Result<Box<dyn Voice>> + Send + 'static,
        output: impl FnOnce(Arc<Sound>) -> Box<dyn Output> + Send + 'static,
    ) -> (Self, Events) {
        Self::open(english, load, output)
    }

    fn open(
        english: bool,
        load: impl Fn() -> Result<Box<dyn Voice>> + Send + 'static,
        output: impl FnOnce(Arc<Sound>) -> Box<dyn Output> + Send + 'static,
    ) -> (Self, Events) {
        let (events, received) = unbounded();
        let sound = Arc::new(Sound::new(events));
        let shared = sound.clone();
        std::thread::Builder::new()
            .name("agentex-voice-output".into())
            .spawn(move || {
                hurry();
                let output = output(shared.clone());
                Worker {
                    sound: shared,
                    output,
                    playing: false,
                    since: Instant::now(),
                    renders: 0,
                }
                .run(load, english);
            })
            .expect("could not start the speech thread");
        (Self { sound }, received)
    }

    /// Loads the model ahead of the first turn; answers with
    /// [`Event::Ready`] or [`Event::Failed`].
    pub fn prepare(&self) {
        self.sound.lock().prepare = true;
        self.sound.changed.notify_all();
    }

    /// Opens a turn for `session`, interrupting the one before, whichever
    /// session it was from.
    #[must_use = "dropping the turn ends it"]
    pub fn begin(&self, session: impl Into<Arc<str>>) -> Turn {
        let mut state = self.sound.lock();
        state.interrupt();
        state.turns += 1;
        let id = TurnId {
            session: session.into(),
            number: state.turns,
        };
        state.turn = Some(Open {
            id: id.clone(),
            text: String::new(),
            written: false,
            spoken: false,
            started: false,
        });
        drop(state);
        self.sound.changed.notify_all();
        Turn {
            sound: self.sound.clone(),
            id,
        }
    }

    /// Silences whatever is being said and forgets the rest of it.
    pub fn stop(&self) {
        self.sound.stop(None);
    }

    /// Holds playback where it is. It lasts until [`resume`](Self::resume),
    /// also for turns opened meanwhile.
    pub fn pause(&self) {
        self.set_paused(true);
    }

    pub fn resume(&self) {
        self.set_paused(false);
    }

    fn set_paused(&self, paused: bool) {
        self.sound.lock().paused = paused;
        self.sound.changed.notify_all();
    }

    /// Goes on in a low voice, or back to normal: someone may have started to
    /// talk, and it isn't known yet whether it is worth stopping for. It lasts
    /// as [`pause`](Self::pause) does.
    pub fn duck(&self, ducked: bool) {
        self.sound.lock().ducked = ducked;
    }

    pub fn state(&self) -> State {
        let state = self.sound.lock();
        match &state.turn {
            None => State::Idle,
            Some(_) if state.paused => State::Paused,
            Some(_) if state.samples.is_empty() => State::Waiting,
            Some(_) => State::Speaking,
        }
    }

    /// The turn being said, if any.
    pub fn current(&self) -> Option<TurnId> {
        self.sound.lock().turn.as_ref().map(|t| t.id.clone())
    }

    /// Loudness of what is playing right now, as linear RMS: 0 in silence,
    /// mostly 0.02 to 0.2 in speech. Made to be read on every frame of an
    /// animation.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.sound.level.load(Ordering::Relaxed))
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        let mut state = self.sound.lock();
        state.interrupt();
        state.closing = true;
        drop(state);
        self.sound.changed.notify_all();
    }
}

/// An open turn, to write its text into. Dropping it is the same as
/// [`finish`](Self::finish): what was written is still said.
///
/// Once interrupted it stays so: it can't speak over the turns that follow.
pub struct Turn {
    sound: Arc<Sound>,
    id: TurnId,
}

impl Turn {
    pub fn id(&self) -> &TurnId {
        &self.id
    }

    /// Adds text, in pieces of any size: each sentence is said once it is
    /// complete. Returns false, ignoring it, if the turn is over.
    pub fn push(&self, text: &str) -> bool {
        self.write(|turn| turn.text.push_str(text))
    }

    /// Nothing more will be written: says what is left and ends.
    pub fn finish(self) {}

    /// Interrupts this turn, and only this one.
    pub fn stop(&self) {
        self.sound.stop(Some(self.id.number));
    }

    fn write(&self, change: impl FnOnce(&mut Open)) -> bool {
        let mut state = self.sound.lock();
        let open = state
            .turn
            .as_mut()
            .filter(|t| t.id.number == self.id.number);
        let written = open.map(change).is_some();
        drop(state);
        self.sound.changed.notify_all();
        written
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        self.write(|turn| turn.written = true);
    }
}

/// What the app, the speech thread and the audio thread share.
pub struct Sound {
    state: Mutex<Shared>,
    /// Something changed that the speech thread may be waiting for.
    changed: Condvar,
    /// `f32` bits.
    level: AtomicU32,
}

struct Shared {
    turn: Option<Open>,
    /// How many turns there have been: the number of the last.
    turns: u64,
    /// Audio of the open turn still to be played, or the fading end of the
    /// one just interrupted.
    samples: VecDeque<f32>,
    paused: bool,
    ducked: bool,
    /// Goes to 0 when paused, to [`DUCKED`] when ducked, and back to 1.
    gain: f32,
    /// Times the output asked for audio: whether it is alive.
    renders: u64,
    prepare: bool,
    closing: bool,
    events: UnboundedSender<Event>,
}

struct Open {
    id: TurnId,
    /// Not yet taken by the speech thread.
    text: String,
    /// No more text will come.
    written: bool,
    /// All the text is in `samples`, or was.
    spoken: bool,
    started: bool,
}

impl Sound {
    fn new(events: UnboundedSender<Event>) -> Self {
        Self {
            state: Mutex::new(Shared {
                turn: None,
                turns: 0,
                samples: VecDeque::with_capacity(AHEAD + SAMPLE_RATE as usize),
                paused: false,
                ducked: false,
                gain: 1.0,
                renders: 0,
                prepare: false,
                closing: false,
                events,
            }),
            changed: Condvar::new(),
            level: AtomicU32::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stop(&self, only: Option<u64>) {
        let mut state = self.lock();
        if only.is_none() || only == state.number() {
            state.interrupt();
        }
        drop(state);
        self.changed.notify_all();
    }

    /// Fills `out` with what comes next, or silence. Runs on the audio thread.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn render(&self, out: &mut [f32]) {
        let mut state = self.lock();
        state.renders += 1;
        let target = match (state.paused, state.ducked) {
            (true, _) => 0.0,
            (false, true) => DUCKED,
            (false, false) => 1.0,
        };
        let mut energy = 0.0;
        for sample in out.iter_mut() {
            let step = 1.0 / FADE as f32;
            state.gain += (target - state.gain).clamp(-step, step);
            *sample = if state.gain == 0.0 {
                0.0
            } else {
                state.samples.pop_front().unwrap_or(0.0) * state.gain
            };
            energy += *sample * *sample;
        }
        drop(state);
        let level = (energy / out.len().max(1) as f32).sqrt();
        self.level.store(level.to_bits(), Ordering::Relaxed);
    }
}

impl Shared {
    fn number(&self) -> Option<u64> {
        self.turn.as_ref().map(|t| t.id.number)
    }

    fn emit(&self, event: Event) {
        let _ = self.events.unbounded_send(event);
    }

    /// Ends the open turn, leaving only a few samples to fade out.
    fn interrupt(&mut self) {
        let Some(turn) = self.turn.take() else {
            return;
        };
        self.samples
            .truncate(if self.gain == 0.0 { 0 } else { FADE });
        let len = self.samples.len() as f32;
        for (i, sample) in self.samples.iter_mut().enumerate() {
            *sample *= 1.0 - (i + 1) as f32 / len;
        }
        self.emit(Event::Stopped(turn.id));
    }

    fn fail(&mut self, error: Error) {
        let turn = self.turn.take().map(|t| t.id);
        self.samples.clear();
        self.emit(Event::Failed { turn, error });
    }

    /// As [`fail`](Self::fail), unless turn `number` is already over.
    fn fail_turn(&mut self, number: Option<u64>, error: Error) {
        if number.is_some() && self.number() == number {
            self.fail(error);
        } else if self.turn.is_none() {
            // The fading end of an interrupted turn, or the output would be
            // opened again and again for it.
            self.samples.clear();
        }
    }

    /// Closes the open turn once its last sample has been taken.
    fn end_if_played(&mut self) {
        if self.samples.is_empty()
            && let Some(turn) = self.turn.take_if(|t| t.spoken)
        {
            self.emit(Event::Finished(turn.id));
        }
    }
}

enum Job {
    Load,
    Say {
        number: u64,
        text: String,
        last: bool,
    },
}

/// The speech thread.
struct Worker {
    sound: Arc<Sound>,
    output: Box<dyn Output>,
    /// Whether the output is started.
    playing: bool,
    /// Since when the output has had nothing to do, or not asked for audio.
    since: Instant,
    /// `Shared::renders` at `since`.
    renders: u64,
}

impl Worker {
    fn run(mut self, load: impl Fn() -> Result<Box<dyn Voice>>, english: bool) {
        let mut voice: Option<Box<dyn Voice>> = None;
        let mut sentences = Sentences::new(english);
        let mut turn = 0;
        while let Some(job) = self.next(voice.is_some()) {
            match job {
                Job::Load => match guarded(&load) {
                    Ok(loaded) => voice = Some(loaded),
                    Err(error) => {
                        let mut state = self.sound.lock();
                        state.prepare = false;
                        state.fail(error);
                    }
                },
                Job::Say { number, text, last } => {
                    let Some(voice) = &mut voice else { continue };
                    if turn != number {
                        turn = number;
                        sentences = Sentences::new(english);
                    }
                    let ready = guarded(|| {
                        Ok(if last {
                            sentences.finish(&text)
                        } else {
                            sentences.push(&text)
                        })
                    });
                    let ready = ready.unwrap_or_else(|error| {
                        self.sound.lock().fail_turn(Some(number), error);
                        vec![]
                    });
                    for sentence in ready {
                        let play = &mut |audio: &[f32]| self.play(number, audio);
                        if let Err(error) = guarded(|| voice.speak(&sentence, play)) {
                            self.sound.lock().fail_turn(Some(number), error);
                        }
                        if self.sound.lock().number() != Some(number) {
                            break;
                        }
                    }
                    if last && let Some(open) = &mut self.sound.lock().turn {
                        open.spoken = open.spoken || open.id.number == number;
                    }
                }
            }
        }
        self.output.stop();
    }

    /// Waits for something to do; `None` when the speaker is gone.
    fn next(&mut self, loaded: bool) -> Option<Job> {
        let sound = self.sound.clone();
        let mut state = sound.lock();
        loop {
            if state.closing {
                return None;
            }
            if !loaded && (state.prepare || state.turn.is_some()) {
                return Some(Job::Load);
            }
            if std::mem::take(&mut state.prepare) {
                state.emit(Event::Ready);
            }
            state.end_if_played();
            if let Some(turn) = &mut state.turn
                && !turn.spoken
                && (turn.written || !turn.text.is_empty())
            {
                return Some(Job::Say {
                    number: turn.id.number,
                    text: std::mem::take(&mut turn.text),
                    last: turn.written,
                });
            }
            state = self.wait(&sound, state);
        }
    }

    /// Queues audio of a turn, waiting while there is plenty. False if the
    /// turn is over: the audio is dropped.
    fn play(&mut self, number: u64, audio: &[f32]) -> bool {
        let sound = self.sound.clone();
        let mut state = sound.lock();
        while state.number() == Some(number) && state.samples.len() > AHEAD {
            state = self.wait(&sound, state);
        }
        let Some(turn) = state.turn.as_mut().filter(|t| t.id.number == number) else {
            return false;
        };
        if !std::mem::replace(&mut turn.started, true) {
            let id = turn.id.clone();
            state.emit(Event::Started(id));
        }
        state.samples.extend(audio);
        if !self.playing && !state.paused {
            // Not waiting yet: this only starts the output.
            state = self.wait(&sound, state);
        }
        state.number() == Some(number)
    }

    /// Starts the output when there is audio, releases it when there has been
    /// none for a while, or else waits for a change.
    fn wait<'a>(
        &mut self,
        sound: &'a Sound,
        mut state: MutexGuard<'a, Shared>,
    ) -> MutexGuard<'a, Shared> {
        // Not while the agent works in silence: that can take minutes.
        let needed = !state.samples.is_empty() && !state.paused;
        // An error of the output is of the turn that needed it, not of one that
        // began while the lock was released.
        let number = state.number();
        if needed && !self.playing {
            drop(state);
            let started = self.output.start();
            state = sound.lock();
            match started {
                Ok(()) => self.playing = true,
                Err(error) => state.fail_turn(number, error),
            }
            (self.since, self.renders) = (Instant::now(), state.renders);
            return state;
        }
        if self.playing {
            // While needed, asking for audio is a sign of life. Otherwise the
            // clock just runs from when it stopped being needed.
            if needed && state.renders != self.renders {
                (self.since, self.renders) = (Instant::now(), state.renders);
            }
            let limit = if needed { STALLED } else { REST };
            if self.since.elapsed() > limit {
                drop(state);
                self.output.stop();
                self.playing = false;
                sound.level.store(0, Ordering::Relaxed);
                state = sound.lock();
                if needed {
                    state.fail_turn(
                        number,
                        Error::Output("the sound output stopped responding".into()),
                    );
                }
                return state;
            }
        }
        let ending = needed && state.turn.as_ref().is_some_and(|t| t.spoken);
        let timeout = if ending {
            Duration::from_millis(10)
        } else if self.playing {
            Duration::from_millis(200)
        } else {
            Duration::MAX
        };
        let waited = sound
            .changed
            .wait_timeout(state, timeout.min(Duration::from_secs(3600)));
        waited.unwrap_or_else(|e| e.into_inner()).0
    }
}

/// Runs the model, turning a panic inside it into an error: the thread must
/// outlive it, or the speaker would go quiet for good.
fn guarded<T>(run: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(run))
        .unwrap_or_else(|_| Err(Error::Synthesis("the speech engine crashed".into())))
}

#[cfg(test)]
mod tests;
