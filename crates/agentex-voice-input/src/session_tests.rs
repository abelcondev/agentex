use super::*;
use crate::{Recognizer, SAMPLE_RATE};
use futures::StreamExt;
use futures::executor::block_on;
use std::sync::atomic::AtomicUsize;
use std::time::Instant;

/// A microphone the test speaks into.
#[derive(Default)]
struct Mic {
    denied: bool,
    /// Never answers the permission question.
    asking: bool,
    broken: bool,
    sinks: Mutex<Vec<Sink>>,
    open: Arc<AtomicUsize>,
}

struct Capture(Arc<AtomicUsize>);

impl Drop for Capture {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Microphone for Mic {
    fn authorize(&self, reply: Box<dyn FnOnce(Result<(), Error>) + Send>) {
        if self.asking {
            return;
        }
        reply(if self.denied {
            Err(Error::PermissionDenied)
        } else {
            Ok(())
        });
    }

    fn open(&self, sink: Sink) -> Result<Box<dyn Any + Send>, Error> {
        if self.broken {
            return Err(Error::Microphone("no input device".into()));
        }
        self.sinks.lock().unwrap().push(sink);
        self.open.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Capture(self.open.clone())))
    }
}

impl Mic {
    fn sink(&self) -> Sink {
        self.sinks.lock().unwrap().last().unwrap().clone()
    }

    fn speak(&self, value: f32, seconds: f32) {
        say(&self.sink(), value, seconds);
    }

    fn is_open(&self) -> bool {
        self.open.load(Ordering::SeqCst) > 0
    }
}

/// Speaks in chunks of 10 ms. The fake recognizer "hears" the value.
fn say(sink: &Sink, value: f32, seconds: f32) {
    for _ in 0..(seconds * 100.0).round() as usize {
        sink.push(vec![value; 160], SAMPLE_RATE);
    }
}

/// Writes what it hears as the distinct loud values, in tenths: "2 3".
#[derive(Default)]
struct Engine {
    missing: bool,
    invalid: bool,
    fails: bool,
    phrases: &'static [&'static str],
    /// Holds each run until the test lets it go.
    gate: Option<Arc<Mutex<()>>>,
    longest: Arc<AtomicUsize>,
    runs: Arc<AtomicUsize>,
}

struct Fake {
    fails: bool,
    phrases: &'static [&'static str],
    gate: Option<Arc<Mutex<()>>>,
    longest: Arc<AtomicUsize>,
    runs: Arc<AtomicUsize>,
}

impl crate::Engine for Engine {
    fn check(&self) -> Result<(), Error> {
        if self.missing {
            Err(Error::ModelMissing)
        } else {
            Ok(())
        }
    }

    fn load(&self) -> Result<Box<dyn Recognizer>, Error> {
        if self.invalid {
            return Err(Error::ModelInvalid("bad magic".into()));
        }
        Ok(Box::new(Fake {
            fails: self.fails,
            phrases: self.phrases,
            gate: self.gate.clone(),
            longest: self.longest.clone(),
            runs: self.runs.clone(),
        }))
    }
}

impl Recognizer for Fake {
    fn transcribe(&mut self, pcm: &[f32]) -> Result<String, Error> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.gate {
            drop(gate.lock().unwrap());
        }
        if self.fails {
            return Err(Error::Recognition("boom".into()));
        }
        self.longest.fetch_max(pcm.len(), Ordering::SeqCst);
        let mut heard: Vec<i32> = pcm.iter().map(|s| (s * 10.0).round() as i32).collect();
        heard.retain(|v| *v > 1);
        heard.dedup();
        // A cough: loud, but no words.
        heard.retain(|v| *v != 9);
        if !self.phrases.is_empty() {
            return Ok(heard
                .iter()
                .map(|v| self.phrases[*v as usize - 2])
                .collect::<Vec<_>>()
                .join(" "));
        }
        let words: Vec<_> = heard.iter().map(i32::to_string).collect();
        Ok(words.join(" "))
    }
}

fn voice(mic: Mic, engine: Engine) -> (Arc<Mic>, VoiceInput) {
    let mic = Arc::new(mic);
    let voice = VoiceInput::build(mic.clone(), Arc::new(engine), || Detector::Loudness);
    (mic, voice)
}

/// The next event that is not a partial.
fn next(events: &mut Events) -> Option<Event> {
    loop {
        match block_on(events.next()) {
            Some(Event::Partial { .. }) => {}
            other => return other,
        }
    }
}

fn all(events: Events) -> Vec<Event> {
    block_on(events.collect())
}

fn finals(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Final { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(10), "{what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

const LISTENING: Option<Event> = Some(Event::State(State::Listening));

#[test]
fn a_conversation_has_one_final_text_per_turn() {
    let (mic, voice) = voice(Mic::default(), Engine::default());
    let (session, mut events) = voice.start("a", Options::conversation()).unwrap();
    assert_eq!(session.chat(), "a");
    assert_eq!(next(&mut events), LISTENING);
    mic.speak(0.2, 1.0);
    // A pause to think does not end the turn.
    mic.speak(0.0, 0.5);
    mic.speak(0.3, 1.0);
    mic.speak(0.0, 1.0);
    let text = |turn, text: &str| {
        Some(Event::Final {
            turn,
            text: text.into(),
        })
    };
    assert_eq!(next(&mut events), Some(Event::SpeechStarted));
    assert_eq!(next(&mut events), Some(Event::SpeechEnded));
    assert_eq!(next(&mut events), text(1, "2 3"));
    assert!(mic.is_open(), "it keeps listening");
    mic.speak(0.4, 1.0);
    mic.speak(0.0, 1.0);
    assert_eq!(next(&mut events), Some(Event::SpeechStarted));
    assert_eq!(next(&mut events), Some(Event::SpeechEnded));
    assert_eq!(next(&mut events), text(2, "4"));
}

#[test]
fn dictation_is_one_turn_with_live_text() {
    let (mic, voice) = voice(Mic::default(), Engine::default());
    let (session, mut events) = voice.start("a", Options::dictation()).unwrap();
    assert_eq!(next(&mut events), LISTENING);
    mic.speak(0.2, 1.0);
    let partial = block_on(events.next());
    assert_eq!(partial, Some(Event::SpeechStarted));
    let Some(Event::Partial { turn: 1, text }) = block_on(events.next()) else {
        panic!("live text while speaking");
    };
    assert_eq!(text, "2");
    mic.speak(0.0, 65.0);
    mic.speak(0.3, 1.0);
    session.finish();
    let events = all(events);
    assert_eq!(finals(&events), ["2 3"]);
    assert_eq!(events.last(), Some(&Event::Finished));
    assert!(!mic.is_open());
}

#[test]
fn a_long_dictation_is_transcribed_in_parts() {
    let engine = Engine::default();
    let longest = engine.longest.clone();
    let (mic, voice) = voice(Mic::default(), engine);
    let (session, mut events) = voice.start("a", Options::dictation()).unwrap();
    assert_eq!(next(&mut events), LISTENING);
    for value in [0.2, 0.3, 0.4, 0.5, 0.6] {
        mic.speak(value, 11.0);
        mic.speak(0.0, 0.3);
    }
    session.finish();
    let events = all(events);
    assert_eq!(finals(&events).len(), 1);
    let mut words: Vec<_> = finals(&events)[0].split(' ').collect();
    // A cut inside a stretch of the same value repeats it.
    words.dedup();
    assert_eq!(words, ["2", "3", "4", "5", "6"]);
    assert!(longest.load(Ordering::SeqCst) <= 20 * SAMPLE_RATE as usize + 8_000);
}

#[test]
fn a_pause_in_a_long_dictation_shows_every_word() {
    let (mic, voice) = voice(Mic::default(), Engine::default());
    let (_session, mut events) = voice.start("a", Options::dictation()).unwrap();
    assert_eq!(next(&mut events), LISTENING);
    mic.speak(0.2, 11.0);
    // Too short for a partial of its own.
    mic.speak(0.3, 0.1);
    mic.speak(0.0, 1.0);
    loop {
        match block_on(events.next()) {
            Some(Event::Partial { text, .. }) if text == "2 3" => break,
            Some(_) => {}
            None => panic!("the last words are never shown"),
        }
    }
}

#[test]
fn a_session_outlives_the_voice_input_it_came_from() {
    let (mic, voice) = voice(Mic::default(), Engine::default());
    let (session, mut events) = voice.start("a", Options::dictation()).unwrap();
    assert_eq!(next(&mut events), LISTENING);
    drop(voice);
    mic.speak(0.2, 1.0);
    session.finish();
    assert_eq!(finals(&all(events)), ["2"]);
}

#[test]
fn silence_says_nothing() {
    let engine = Engine::default();
    let runs = engine.runs.clone();
    let (mic, voice) = voice(Mic::default(), engine);
    for options in [Options::dictation(), Options::conversation()] {
        let (session, mut events) = voice.start("a", options).unwrap();
        assert_eq!(next(&mut events), LISTENING);
        mic.speak(0.0, 5.0);
        session.finish();
        let rest = [Event::State(State::Finishing), Event::Finished];
        assert_eq!(all(events), rest);
    }
    assert_eq!(runs.load(Ordering::SeqCst), 0);
}

#[test]
fn a_noise_without_words_is_not_a_final_text() {
    let engine = Engine::default();
    let runs = engine.runs.clone();
    let (mic, voice) = voice(Mic::default(), engine);
    let (_session, mut events) = voice.start("a", Options::conversation()).unwrap();
    assert_eq!(next(&mut events), LISTENING);
    mic.speak(0.9, 1.0);
    mic.speak(0.0, 1.0);
    assert_eq!(next(&mut events), Some(Event::SpeechStarted));
    assert_eq!(next(&mut events), Some(Event::SpeechEnded));
    assert_eq!(next(&mut events), Some(Event::NothingSaid { turn: 1 }));

    // A knock does not even reach the model, which would make a word up.
    let before = runs.load(Ordering::SeqCst);
    mic.speak(0.5, 0.12);
    mic.speak(0.0, 1.0);
    assert_eq!(next(&mut events), Some(Event::SpeechStarted));
    assert_eq!(next(&mut events), Some(Event::SpeechEnded));
    assert_eq!(next(&mut events), Some(Event::NothingSaid { turn: 2 }));
    assert_eq!(runs.load(Ordering::SeqCst), before);
}

#[test]
fn cancelling_discards_everything_and_frees_the_microphone() {
    let gate = Arc::new(Mutex::new(()));
    let engine = Engine {
        gate: Some(gate.clone()),
        ..Engine::default()
    };
    let runs = engine.runs.clone();
    let (mic, voice) = voice(Mic::default(), engine);
    let (session, mut events) = voice.start("a", Options::conversation()).unwrap();
    assert_eq!(next(&mut events), LISTENING);
    let held = gate.lock().unwrap();
    mic.speak(0.2, 1.0);
    mic.speak(0.0, 1.0);
    // The recognizer is in the middle of a run and there are events unread.
    eventually("a run starts", || runs.load(Ordering::SeqCst) == 1);
    session.cancel();
    assert_eq!(block_on(events.next()), None);
    eventually("the microphone is released", || !mic.is_open());
    assert_eq!(session.level(), 0.0);
    drop(held);

    // Neither the late result nor late audio reaches the next session.
    let old = mic.sink();
    let (_next, mut events) = voice.start("b", Options::conversation()).unwrap();
    assert_eq!(next(&mut events), LISTENING);
    say(&old, 0.5, 1.0);
    mic.speak(0.3, 1.0);
    mic.speak(0.0, 1.0);
    assert_eq!(next(&mut events), Some(Event::SpeechStarted));
    assert_eq!(next(&mut events), Some(Event::SpeechEnded));
    let last = next(&mut events);
    assert!(matches!(last, Some(Event::Final { turn: 1, text }) if text == "3"));
}

#[test]
fn starting_another_chat_or_dropping_the_session_cancels() {
    let (mic, voice) = voice(Mic::default(), Engine::default());
    let (_a, mut a_events) = voice.start("a", Options::dictation()).unwrap();
    assert_eq!(next(&mut a_events), LISTENING);
    mic.speak(0.2, 1.0);
    let (b, mut b_events) = voice.start("b", Options::dictation()).unwrap();
    assert_eq!(block_on(a_events.next()), None);
    assert_eq!(next(&mut b_events), LISTENING);
    eventually("only one microphone", || {
        mic.open.load(Ordering::SeqCst) == 1
    });
    drop(b);
    assert_eq!(block_on(b_events.next()), None);
    eventually("the microphone is released", || !mic.is_open());
}

#[test]
fn a_pause_frees_the_microphone_and_keeps_the_turn() {
    let (mic, voice) = voice(Mic::default(), Engine::default());
    let (session, mut events) = voice.start("a", Options::conversation()).unwrap();
    assert_eq!(next(&mut events), LISTENING);
    mic.speak(0.2, 1.0);
    let before = mic.sink();
    session.pause();
    assert_eq!(next(&mut events), Some(Event::SpeechStarted));
    assert_eq!(next(&mut events), Some(Event::State(State::Paused)));
    assert!(!mic.is_open());
    assert_eq!(session.level(), 0.0);
    session.pause();
    session.resume();
    session.resume();
    assert_eq!(next(&mut events), LISTENING);
    assert_eq!(mic.open.load(Ordering::SeqCst), 1);
    // Late audio of the capture that was closed.
    say(&before, 0.5, 1.0);
    mic.speak(0.3, 1.0);
    mic.speak(0.0, 1.0);
    assert_eq!(next(&mut events), Some(Event::SpeechEnded));
    let last = next(&mut events);
    assert!(matches!(last, Some(Event::Final { turn: 1, text }) if text == "2 3"));

    // Finishing while paused needs no microphone.
    session.pause();
    session.finish();
    let events = all(events);
    assert_eq!(events.last(), Some(&Event::Finished));
    assert!(!mic.is_open());
}

#[test]
fn a_muted_session_drops_the_turn_and_keeps_the_microphone() {
    let (mic, voice) = voice(Mic::default(), Engine::default());
    let (session, mut events) = voice.start("a", Options::conversation()).unwrap();
    assert_eq!(next(&mut events), Some(Event::State(State::Listening)));
    mic.speak(0.2, 0.5);
    assert_eq!(next(&mut events), Some(Event::SpeechStarted));
    session.mute(true);
    let dropped = std::iter::from_fn(|| next(&mut events))
        .find(|e| !matches!(e, Event::Partial { .. } | Event::SpeechEnded));
    assert_eq!(dropped, Some(Event::NothingSaid { turn: 1 }));
    mic.speak(0.3, 2.0);
    mic.speak(0.0, 1.0);
    assert!(mic.is_open());
    session.mute(false);
    mic.speak(0.4, 0.5);
    mic.speak(0.0, 1.0);
    session.finish();
    assert_eq!(finals(&all(events)), ["4"]);
}

#[test]
fn it_takes_a_clearer_voice_while_the_app_speaks() {
    let (mic, voice) = voice(Mic::default(), Engine::default());
    let options = Options {
        // 0.3 is -10 dBFS and 0.5 is -6.
        least_level: -12.0,
        ..Options::conversation()
    };
    let (session, mut events) = voice.start("a", options).unwrap();
    assert_eq!(next(&mut events), Some(Event::State(State::Listening)));
    let turn = |value: f32| {
        mic.speak(value, 0.5);
        mic.speak(0.0, 1.0);
    };
    turn(0.2);
    turn(0.3);
    session.over_playback(true);
    turn(0.4);
    turn(0.7);
    session.over_playback(false);
    turn(0.5);
    session.finish();
    assert_eq!(finals(&all(events)), ["3", "7", "5"]);
}

#[test]
fn problems_are_reported_and_a_new_session_can_start() {
    let missing = Engine {
        missing: true,
        ..Engine::default()
    };
    let (_, v) = voice(Mic::default(), missing);
    let started = v.start("a", Options::dictation());
    assert_eq!(started.err(), Some(Error::ModelMissing));

    let invalid = Engine {
        invalid: true,
        ..Engine::default()
    };
    let (mic, v) = voice(Mic::default(), invalid);
    let (_s, events) = v.start("a", Options::dictation()).unwrap();
    let error = Error::ModelInvalid("bad magic".into());
    assert_eq!(all(events).last(), Some(&Event::Failed(error)));
    assert!(!mic.is_open());

    let denied = Mic {
        denied: true,
        ..Mic::default()
    };
    let (_, v) = voice(denied, Engine::default());
    let (_s, events) = v.start("a", Options::dictation()).unwrap();
    assert_eq!(all(events), [Event::Failed(Error::PermissionDenied)]);

    let broken = Mic {
        broken: true,
        ..Mic::default()
    };
    let (_, v) = voice(broken, Engine::default());
    let (_s, events) = v.start("a", Options::dictation()).unwrap();
    let error = Error::Microphone("no input device".into());
    assert_eq!(all(events), [Event::Failed(error)]);

    let fails = Engine {
        fails: true,
        ..Engine::default()
    };
    let runs = fails.runs.clone();
    let (mic, v) = voice(Mic::default(), fails);
    let (_s, mut events) = v.start("a", Options::conversation()).unwrap();
    assert_eq!(next(&mut events), LISTENING);
    mic.speak(0.2, 1.0);
    // Live text that fails is not worth ending the session for.
    assert_eq!(next(&mut events), Some(Event::SpeechStarted));
    eventually("a partial fails", || runs.load(Ordering::SeqCst) > 0);
    assert!(mic.is_open());
    mic.speak(0.0, 1.0);
    let error = Error::Recognition("boom".into());
    assert_eq!(all(events).last(), Some(&Event::Failed(error)));
    eventually("the microphone is released", || !mic.is_open());

    // The device goes away: what was said is delivered. Plugged in again, the
    // next session works.
    let (mic, v) = voice(Mic::default(), Engine::default());
    let (_s, mut events) = v.start("a", Options::dictation()).unwrap();
    assert_eq!(next(&mut events), LISTENING);
    mic.speak(0.2, 1.0);
    mic.sink().lost("unplugged".into());
    let events = all(events);
    assert_eq!(finals(&events), ["2"]);
    let error = Error::Microphone("unplugged".into());
    assert_eq!(events.last(), Some(&Event::Failed(error)));
    assert!(!mic.is_open());
    let (s, mut events) = v.start("a", Options::dictation()).unwrap();
    assert_eq!(next(&mut events), LISTENING);
    mic.speak(0.2, 1.0);
    s.finish();
    assert_eq!(finals(&all(events)), ["2"]);
}

#[test]
fn finishing_while_macos_asks_for_the_microphone_just_ends() {
    let mic = Mic {
        asking: true,
        ..Mic::default()
    };
    let (mic, voice) = voice(mic, Engine::default());
    let (session, events) = voice.start("a", Options::dictation()).unwrap();
    session.finish();
    let expected = [Event::State(State::Finishing), Event::Finished];
    assert_eq!(all(events), expected);
    assert!(!mic.is_open());
}

#[test]
fn levels_follow_the_voice() {
    assert_eq!(loudness(&[]), 0.0);
    assert_eq!(loudness(&[0.0; 160]), 0.0);
    let quiet = loudness(&[0.01; 160]);
    let loud = loudness(&[0.2; 160]);
    assert!(0.0 < quiet && quiet < loud && loud < 1.0);
    assert_eq!(loudness(&[1.0; 160]), 1.0);
}

#[test]
fn loud_onset_cannot_admit_a_faint_turn_but_endings_can_fade() {
    let (mic, voice) = voice(Mic::default(), Engine::default());
    let (session, mut events) = voice
        .start(
            "a",
            Options {
                least_level: -12.,
                ..Options::conversation()
            },
        )
        .unwrap();
    assert_eq!(next(&mut events), LISTENING);
    mic.speak(0.3, 0.1);
    mic.speak(0.2, 1.);
    mic.speak(0., 1.);
    mic.speak(0.3, 0.5);
    mic.speak(0.2, 0.2);
    session.finish();
    let events = all(events);
    assert!(events.contains(&Event::NothingSaid { turn: 1 }));
    assert_eq!(finals(&events), ["3 2"]);
}

#[test]
fn meter_respects_denial_and_releases_on_drop() {
    for denied in [true, false] {
        let mic = Mic {
            denied,
            ..Mic::default()
        };
        let open = mic.open.clone();
        let mut meter = crate::meter::Meter::start(mic).unwrap();
        if denied {
            assert!(block_on(meter.readings.next()).is_none());
        } else {
            eventually("meter opens", || open.load(Ordering::SeqCst) == 1);
        }
        drop(meter);
        eventually("meter closes", || open.load(Ordering::SeqCst) == 0);
    }
}

#[test]
fn a_pause_allows_the_user_back_but_not_a_faint_second_voice() {
    let (mic, voice) = voice(Mic::default(), Engine::default());
    let (session, mut events) = voice
        .start(
            "a",
            Options {
                least_level: -12.,
                ..Options::conversation()
            },
        )
        .unwrap();
    assert_eq!(next(&mut events), LISTENING);
    mic.speak(0.5, 0.4);
    mic.speak(0., 0.24);
    mic.speak(0.2, 0.32);
    mic.speak(0.4, 0.4);
    mic.speak(0., 0.24);
    mic.speak(0.2, 1.);
    session.finish();
    assert_eq!(finals(&all(events)), ["5 4"]);
}

const SPANISH: &[&str] = &["Quiero que… eh…", "revises este cambio."];
const ENGLISH: &[&str] = &["Could you, um?", "review this change?"];

fn talk(
    phrases: &'static [&'static str],
    ms: u64,
    gate: Option<Arc<Mutex<()>>>,
) -> (Arc<Mic>, Session, Events) {
    let (mic, voice) = voice(
        Mic::default(),
        Engine {
            phrases,
            gate,
            ..Engine::default()
        },
    );
    let options = Options {
        end_silence: Duration::from_millis(ms),
        ..Options::conversation()
    };
    let (session, mut events) = voice.start("talk", options).unwrap();
    assert_eq!(next(&mut events), LISTENING);
    (mic, session, events)
}

#[test]
fn resumed_speech_joins_even_when_recognition_is_behind() {
    for phrases in [
        SPANISH,
        ENGLISH,
        &["Este.", "hazlo."],
        &["Mmm.", "go ahead."],
        &["Quiero que.", "vengas."],
        &["Could you?", "help me?"],
    ] {
        for gap in [1.5, 4.97, 5.1] {
            let gate = Arc::new(Mutex::new(()));
            let locked = gate.lock().unwrap();
            let (mic, session, mut events) = talk(phrases, 1000, Some(gate.clone()));
            mic.sink().push(vec![0.2; 32 * FRAME], SAMPLE_RATE);
            mic.speak(0., gap);
            mic.speak(0.3, 0.6);
            mic.speak(0., 1.1);
            assert!(finals(&through_pause(&session, &mut events)).is_empty());
            session.finish();
            drop(locked);
            let events = all(events);
            if gap < 5. {
                assert_eq!(finals(&events), [phrases.join(" ")]);
            } else {
                assert_eq!(finals(&events), phrases);
            }
        }
    }
}

// Pause is a barrier on the audio thread. It doesn't close an open turn.
fn through_pause(session: &Session, events: &mut Events) -> Vec<Event> {
    session.pause();
    let mut seen = Vec::new();
    while let Some(event) = block_on(events.next()) {
        if event == Event::State(State::Paused) {
            return seen;
        }
        seen.push(event);
    }
    panic!("session ended before pause")
}

#[test]
fn complete_turns_finish_at_the_configured_frame_and_hesitations_at_five_seconds() {
    for phrases in [SPANISH, ENGLISH, &["Necesito esto para.", "¡Para!"]] {
        for ms in [400, 1000, 1500, 2000] {
            let (mic, session, mut events) = talk(phrases, ms, None);
            let frames = |value, n| mic.sink().push(vec![value; n * FRAME], SAMPLE_RATE);
            let baseline = ms as usize / 16;
            frames(0.3, 32);
            frames(0., baseline - 1);
            assert_eq!(through_pause(&session, &mut events), [Event::SpeechStarted]);
            session.resume();
            assert_eq!(next(&mut events), LISTENING);
            // Resume restarts the silence counter.
            frames(0., baseline);
            assert_eq!(next(&mut events), Some(Event::SpeechEnded));
            assert_eq!(
                next(&mut events),
                Some(Event::Final {
                    turn: 1,
                    text: phrases[1].into()
                })
            );
            frames(0.2, 32);
            frames(0., baseline);
            assert_eq!(next(&mut events), Some(Event::SpeechStarted));
            assert_eq!(next(&mut events), Some(Event::SpeechEnded));
            assert_eq!(
                block_on(events.next()),
                Some(Event::Partial {
                    turn: 2,
                    text: phrases[0].into()
                })
            );
            frames(0., 311 - baseline);
            assert!(through_pause(&session, &mut events).is_empty());
            session.resume();
            assert_eq!(next(&mut events), LISTENING);
            frames(0., 1);
            assert_eq!(
                through_pause(&session, &mut events),
                [Event::Final {
                    turn: 2,
                    text: phrases[0].into()
                }]
            );
        }
    }
}

#[test]
fn a_held_transcript_can_resume_finish_or_be_muted() {
    for action in ["resume", "finish", "mute"] {
        let (mic, session, mut events) = talk(SPANISH, 1000, None);
        mic.speak(0.2, 0.5);
        mic.speak(0., 1.5);
        assert_eq!(next(&mut events), Some(Event::SpeechStarted));
        assert_eq!(next(&mut events), Some(Event::SpeechEnded));
        assert_eq!(
            block_on(events.next()),
            Some(Event::Partial {
                turn: 1,
                text: SPANISH[0].into()
            })
        );
        match action {
            "resume" => {
                mic.speak(0., 3.47);
                mic.speak(0.3, 0.5);
                mic.speak(0., 1.1);
            }
            "mute" => session.mute(true),
            _ => {}
        }
        session.finish();
        let events = all(events);
        match action {
            "resume" => assert_eq!(finals(&events), [SPANISH.join(" ")]),
            "mute" => assert!(finals(&events).is_empty()),
            _ => assert_eq!(finals(&events), [SPANISH[0]]),
        }
    }
}

#[test]
fn a_faint_continuation_does_not_erase_clear_speech() {
    let (mic, voice) = voice(
        Mic::default(),
        Engine {
            phrases: &["noise", "Quiero que."],
            ..Engine::default()
        },
    );
    let options = Options {
        least_level: -12.,
        ..Options::conversation()
    };
    let (session, mut events) = voice.start("talk", options).unwrap();
    assert_eq!(next(&mut events), LISTENING);
    mic.speak(0.3, 0.5);
    mic.speak(0., 1.);
    assert_eq!(next(&mut events), Some(Event::SpeechStarted));
    assert_eq!(next(&mut events), Some(Event::SpeechEnded));
    assert!(matches!(
        block_on(events.next()),
        Some(Event::Partial { .. })
    ));
    mic.speak(0.3, 0.1);
    mic.speak(0.2, 1.);
    mic.speak(0., 1.);
    session.finish();
    assert_eq!(finals(&all(events)), ["Quiero que."]);
}
