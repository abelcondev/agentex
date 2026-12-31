//! The speaker with a stand-in for the model and the test in the place of the
//! audio thread: it asks for audio when it wants some played.

use super::*;
use futures::StreamExt;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::mpsc;

const FRAME: usize = 1920;

/// Says each sentence as frames whose samples all have one value, counting up
/// by 0.001 from sentence to sentence: what is played tells what was said.
struct Fake {
    said: Arc<Mutex<Vec<String>>>,
    frames: usize,
    /// Waits for a message before each frame, when there is one.
    gate: Option<mpsc::Receiver<()>>,
}

impl Voice for Fake {
    fn speak(&mut self, text: &str, play: &mut dyn FnMut(&[f32]) -> bool) -> Result<()> {
        assert!(!text.contains("pánico"));
        if text.contains("fallo") {
            return Err(Error::Synthesis("fallo".into()));
        }
        let mut said = self.said.lock().unwrap();
        said.push(text.to_string());
        let value = said.len() as f32 / 1000.0;
        drop(said);
        for _ in 0..self.frames {
            if let Some(gate) = &self.gate {
                gate.recv().unwrap();
            }
            if !play(&[value; FRAME]) {
                break;
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Switch {
    on: AtomicBool,
    starts: AtomicUsize,
    broken: AtomicBool,
    /// Makes opening it last until this is false.
    stuck: AtomicBool,
    tries: AtomicUsize,
}

struct FakeOutput(Arc<Switch>);

impl Output for FakeOutput {
    fn start(&mut self) -> Result<()> {
        self.0.tries.fetch_add(1, Ordering::SeqCst);
        while self.0.stuck.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        if self.0.broken.load(Ordering::SeqCst) {
            return Err(Error::Output("no hay altavoz".into()));
        }
        self.0.on.store(true, Ordering::SeqCst);
        self.0.starts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn stop(&mut self) {
        self.0.on.store(false, Ordering::SeqCst);
    }
}

struct Rig {
    speaker: Speaker,
    events: Events,
    said: Arc<Mutex<Vec<String>>>,
    output: Arc<Switch>,
    /// Whether the model can be loaded.
    installed: Arc<AtomicBool>,
}

fn rig(frames: usize, gate: Option<mpsc::Receiver<()>>) -> Rig {
    let said = Arc::new(Mutex::new(vec![]));
    let output = Arc::new(Switch::default());
    let installed = Arc::new(AtomicBool::new(true));
    let (log, switch, here) = (said.clone(), output.clone(), installed.clone());
    let gate = Mutex::new(gate);
    let (speaker, events) = Speaker::with_parts(
        false,
        move || {
            if !here.load(Ordering::SeqCst) {
                return Err(Error::ModelMissing);
            }
            let gate = gate.lock().unwrap().take();
            Ok(Box::new(Fake {
                said: log.clone(),
                frames,
                gate,
            }) as Box<dyn Voice>)
        },
        move |_| Box::new(FakeOutput(switch)),
    );
    Rig {
        speaker,
        events,
        said,
        output,
        installed,
    }
}

impl Rig {
    /// Plays until the next event, returning it with what was heard.
    fn play_to_event(&mut self) -> (Event, Vec<f32>) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut heard = vec![];
        loop {
            if let Ok(event) = self.events.try_recv() {
                return (event, heard);
            }
            assert!(
                Instant::now() < deadline,
                "no event; heard {} samples",
                heard.len()
            );
            heard.extend(self.hear(480));
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn event(&mut self) -> Event {
        futures::executor::block_on(self.events.next()).unwrap()
    }

    fn hear(&self, samples: usize) -> Vec<f32> {
        let mut out = vec![9.0; samples];
        self.speaker.sound.render(&mut out);
        out
    }

    fn wait_for(&self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(self) {
            assert!(Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn buffered(&self) -> usize {
        self.speaker.sound.lock().samples.len()
    }
}

/// The values heard, once each, in order, without the silence.
fn values(heard: &[f32]) -> Vec<i32> {
    let mut values: Vec<i32> = heard.iter().map(|s| (s * 1000.0).round() as i32).collect();
    values.retain(|v| *v != 0);
    values.dedup();
    values
}

#[test]
fn sentences_play_in_order_and_whole() {
    let mut rig = rig(3, None);
    let turn = rig.speaker.begin("a");
    let id = turn.id().clone();
    for piece in [
        "Primero reviso ",
        "el código. Luego paso",
        " las pruebas. Y al final te aviso",
    ] {
        assert!(turn.push(piece));
    }
    turn.finish();
    let (event, mut heard) = rig.play_to_event();
    assert_eq!(event, Event::Started(id.clone()));
    let (event, rest) = rig.play_to_event();
    assert_eq!(event, Event::Finished(id));
    heard.extend(rest);
    assert_eq!(values(&heard), [1, 2, 3]);
    assert_eq!(heard.iter().filter(|s| **s != 0.0).count(), 9 * FRAME);
    assert_eq!(
        *rig.said.lock().unwrap(),
        [
            "Primero reviso el código.",
            "Luego paso las pruebas.",
            "Y al final te aviso."
        ]
    );
    assert_eq!(rig.speaker.state(), State::Idle);
}

#[test]
fn a_stop_is_heard_at_once_and_late_audio_is_dropped() {
    let (go, gate) = mpsc::channel();
    let mut rig = rig(100, Some(gate));
    let turn = rig.speaker.begin("a");
    let id = turn.id().clone();
    turn.push("Esto es una frase muy larga. Y esto otra más. ");
    go.send(()).unwrap();
    assert_eq!(rig.event(), Event::Started(id.clone()));
    rig.wait_for("audio", |r| r.buffered() > 0);
    assert!(rig.hear(480).iter().all(|s| *s != 0.0));
    assert!(rig.speaker.level() > 0.0);
    assert_eq!(rig.speaker.state(), State::Speaking);

    rig.speaker.stop();
    assert_eq!(rig.event(), Event::Stopped(id));
    assert_eq!(rig.speaker.state(), State::Idle);
    // Five milliseconds going down, then nothing.
    let heard = rig.hear(480);
    assert!(heard[..FADE].windows(2).all(|w| w[1] < w[0]));
    assert!(heard[FADE - 1..].iter().all(|s| *s == 0.0));

    // The model finishes the frame it was on: too late.
    go.send(()).unwrap();
    assert!(!turn.push("Nadie oirá esto. "));
    let next = rig.speaker.begin("a");
    next.push("Seguimos con otra cosa. ");
    for _ in 0..100 {
        go.send(()).unwrap();
    }
    let started = rig.event();
    assert_eq!(started, Event::Started(next.id().clone()));
    assert_eq!(values(&rig.hear(FRAME)), [2]);
    assert_eq!(
        *rig.said.lock().unwrap(),
        ["Esto es una frase muy larga.", "Seguimos con otra cosa."]
    );
}

#[test]
fn a_new_turn_replaces_the_old_whoever_holds_it() {
    let mut rig = rig(1, None);
    let old = rig.speaker.begin("a");
    let new = rig.speaker.begin("b");
    assert_eq!(rig.event(), Event::Stopped(old.id().clone()));
    assert!(!old.push("De la otra conversación. "));
    old.stop();
    drop(old);
    assert_eq!(rig.speaker.current().as_ref(), Some(new.id()));
    let id = new.id().clone();
    assert!(new.push("De esta conversación."));
    new.finish();
    assert_eq!(rig.play_to_event().0, Event::Started(id.clone()));
    assert_eq!(rig.play_to_event().0, Event::Finished(id.clone()));
    assert_eq!(&*id.session, "b");
    assert_eq!(*rig.said.lock().unwrap(), ["De esta conversación."]);
}

#[test]
fn a_pause_holds_the_audio_and_loses_none() {
    let mut rig = rig(2, None);
    let turn = rig.speaker.begin("a");
    turn.push("Una frase cualquiera aquí.");
    turn.finish();
    assert!(matches!(rig.event(), Event::Started(_)));
    rig.wait_for("audio", |r| r.buffered() == 2 * FRAME);
    rig.speaker.pause();
    assert_eq!(rig.speaker.state(), State::Paused);
    rig.hear(FADE + 1);
    let left = rig.buffered();
    assert!(left >= 2 * FRAME - FADE - 1);
    assert!(rig.hear(48_000).iter().all(|s| *s == 0.0));
    assert_eq!(rig.buffered(), left);
    assert_eq!(rig.speaker.level(), 0.0);

    rig.speaker.resume();
    let (event, heard) = rig.play_to_event();
    assert!(matches!(event, Event::Finished(_)));
    assert_eq!(values(&heard).last(), Some(&1));
}

#[test]
fn ducking_lowers_the_voice_and_loses_nothing() {
    let mut rig = rig(4, None);
    let turn = rig.speaker.begin("a");
    turn.push("Una frase cualquiera aquí.");
    turn.finish();
    assert!(matches!(rig.event(), Event::Started(_)));
    rig.wait_for("audio", |r| r.buffered() == 4 * FRAME);
    assert_eq!(rig.hear(FRAME).last(), Some(&0.001));
    rig.speaker.duck(true);
    let heard = rig.hear(FRAME);
    assert!((heard[FRAME - 1] - 0.001 * DUCKED).abs() < 1e-7);
    assert_eq!(rig.speaker.state(), State::Speaking);
    rig.speaker.duck(false);
    assert_eq!(rig.hear(FRAME).last(), Some(&0.001));
    assert_eq!(rig.buffered(), FRAME);
}

#[test]
fn a_turn_begun_while_paused_waits_for_resume() {
    let mut rig = rig(1, None);
    rig.speaker.pause();
    let turn = rig.speaker.begin("a");
    turn.push("Una frase cualquiera aquí.");
    turn.finish();
    assert!(matches!(rig.event(), Event::Started(_)));
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(rig.output.starts.load(Ordering::SeqCst), 0);
    rig.speaker.resume();
    assert!(matches!(rig.play_to_event().0, Event::Finished(_)));
    assert_eq!(rig.output.starts.load(Ordering::SeqCst), 1);
}

#[test]
fn a_missing_model_fails_the_turn_and_can_be_installed_later() {
    let mut rig = rig(1, None);
    rig.installed.store(false, Ordering::SeqCst);
    rig.speaker.prepare();
    let error = Error::ModelMissing;
    assert_eq!(
        rig.event(),
        Event::Failed {
            turn: None,
            error: error.clone()
        }
    );
    let turn = rig.speaker.begin("a");
    let id = turn.id().clone();
    assert_eq!(
        rig.event(),
        Event::Failed {
            turn: Some(id),
            error
        }
    );
    assert!(!turn.push("Hola. "));

    rig.installed.store(true, Ordering::SeqCst);
    rig.speaker.prepare();
    assert_eq!(rig.event(), Event::Ready);
    let turn = rig.speaker.begin("a");
    turn.push("Ahora sí se oye.");
    turn.finish();
    assert!(matches!(rig.play_to_event().0, Event::Started(_)));
    assert!(matches!(rig.play_to_event().0, Event::Finished(_)));
}

#[test]
fn errors_and_panics_end_the_turn_but_not_the_speaker() {
    let mut rig = rig(1, None);
    for bad in ["Esto es un fallo claro.", "Esto es un pánico claro."] {
        let turn = rig.speaker.begin("a");
        turn.push(bad);
        turn.finish();
        let event = rig.play_to_event().0;
        assert!(
            matches!(
                event,
                Event::Failed {
                    turn: Some(_),
                    error: Error::Synthesis(_)
                }
            ),
            "{event:?}"
        );
    }
    let turn = rig.speaker.begin("a");
    turn.push("Y sigue funcionando bien.");
    turn.finish();
    assert!(matches!(rig.play_to_event().0, Event::Started(_)));
    assert!(matches!(rig.play_to_event().0, Event::Finished(_)));
}

#[test]
fn a_broken_output_is_reported_and_tried_again() {
    let mut rig = rig(1, None);
    rig.output.broken.store(true, Ordering::SeqCst);
    let turn = rig.speaker.begin("a");
    turn.push("Una frase cualquiera aquí. ");
    assert!(matches!(rig.event(), Event::Started(_)));
    let event = rig.event();
    assert!(
        matches!(
            event,
            Event::Failed {
                error: Error::Output(_),
                ..
            }
        ),
        "{event:?}"
    );
    rig.output.broken.store(false, Ordering::SeqCst);
    let turn = rig.speaker.begin("a");
    // Nothing to play yet: the output is left alone.
    std::thread::sleep(Duration::from_millis(50));
    assert!(!rig.output.on.load(Ordering::SeqCst));
    turn.push("Una frase cualquiera aquí. ");
    rig.wait_for("output", |r| r.output.on.load(Ordering::SeqCst));
}

#[test]
fn a_stop_while_a_broken_output_opens_is_not_a_failure() {
    let mut rig = rig(1, None);
    rig.output.broken.store(true, Ordering::SeqCst);
    rig.output.stuck.store(true, Ordering::SeqCst);
    let turn = rig.speaker.begin("a");
    turn.push("Una frase cualquiera aquí. ");
    assert!(matches!(rig.event(), Event::Started(_)));
    rig.wait_for("opening", |r| r.output.tries.load(Ordering::SeqCst) == 1);
    rig.speaker.stop();
    assert!(matches!(rig.event(), Event::Stopped(_)));
    rig.output.stuck.store(false, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(50));
    assert!(rig.events.try_recv().is_err());
    assert_eq!(rig.output.tries.load(Ordering::SeqCst), 1);
}

#[test]
fn an_output_that_stops_asking_for_audio_fails_the_turn() {
    let mut rig = rig(1, None);
    let turn = rig.speaker.begin("a");
    turn.push("Una frase cualquiera aquí.");
    turn.finish();
    assert!(matches!(rig.event(), Event::Started(_)));
    // Nobody plays it.
    let event = rig.event();
    assert!(
        matches!(
            event,
            Event::Failed {
                error: Error::Output(_),
                ..
            }
        ),
        "{event:?}"
    );
    assert!(!rig.output.on.load(Ordering::SeqCst));
}

#[test]
fn the_output_is_released_when_there_is_nothing_to_play() {
    let mut rig = rig(1, None);
    let turn = rig.speaker.begin("a");
    turn.push(" 🎉 ");
    turn.finish();
    assert!(matches!(rig.play_to_event().0, Event::Finished(_)));

    // An open turn with nothing more to say doesn't hold the output either.
    let turn = rig.speaker.begin("a");
    turn.push("Ahora trabajo un buen rato. ");
    assert!(matches!(rig.play_to_event().0, Event::Started(_)));
    rig.wait_for("output", |r| r.output.on.load(Ordering::SeqCst));
    rig.wait_for("silence", |r| {
        r.hear(480);
        r.buffered() == 0
    });
    assert_eq!(rig.speaker.state(), State::Waiting);
    rig.wait_for("release", |r| !r.output.on.load(Ordering::SeqCst));
}

#[test]
fn audio_is_not_made_far_ahead_of_what_is_heard() {
    let mut rig = rig(1000, None);
    let turn = rig.speaker.begin("a");
    turn.push("Una frase cualquiera aquí. ");
    assert!(matches!(rig.event(), Event::Started(_)));
    rig.wait_for("buffer", |r| r.buffered() > AHEAD);
    std::thread::sleep(Duration::from_millis(50));
    assert!(rig.buffered() <= AHEAD + FRAME);
}

#[test]
fn dropping_the_speaker_stops_everything() {
    let mut rig = rig(1000, None);
    let turn = rig.speaker.begin("a");
    turn.push("Una frase cualquiera aquí. ");
    assert!(matches!(rig.event(), Event::Started(_)));
    let output = rig.output.clone();
    drop(rig.speaker);
    assert!(matches!(
        futures::executor::block_on(rig.events.next()),
        Some(Event::Stopped(_))
    ));
    assert!(!turn.push("Nada. "));
    drop(turn);
    // The thread let go of its end: the stream is over.
    assert_eq!(futures::executor::block_on(rig.events.next()), None);
    assert!(!output.on.load(Ordering::SeqCst));
}

/// Through the real sound output, too quiet to hear.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "needs a sound output"]
fn the_default_output_plays_a_turn_in_real_time() {
    let said = Arc::new(Mutex::new(vec![]));
    let log = said.clone();
    let (speaker, mut events) = Speaker::with_parts(
        false,
        move || {
            Ok(Box::new(Fake {
                said: log.clone(),
                frames: 12,
                gate: None,
            }) as Box<dyn Voice>)
        },
        |sound| Box::new(DefaultOutput::new(sound)),
    );
    let mut next = || futures::executor::block_on(events.next()).unwrap();
    let opening = Instant::now();
    let mut output = DefaultOutput::new(speaker.sound.clone());
    output.start().unwrap();
    println!("the output opens in {:?}", opening.elapsed());
    drop(output);
    for _ in 0..2 {
        let begun = Instant::now();
        let turn = speaker.begin("a");
        turn.push("Casi un segundo de audio.");
        turn.finish();
        assert!(matches!(next(), Event::Started(_)));
        let started = begun.elapsed();
        std::thread::sleep(Duration::from_millis(300));
        assert!(speaker.level() > 0.0);
        assert!(matches!(next(), Event::Finished(_)));
        let took = begun.elapsed();
        println!("started after {started:?}, finished after {took:?}");
        let audio = Duration::from_millis(12 * 80);
        assert!(took > audio - Duration::from_millis(100), "{took:?}");
        assert!(took < audio + Duration::from_secs(1), "{took:?}");
    }
}

/// The model, a thousand times quieter.
#[cfg(target_os = "macos")]
struct Quiet(Pocket);

#[cfg(target_os = "macos")]
impl Voice for Quiet {
    fn speak(&mut self, text: &str, play: &mut dyn FnMut(&[f32]) -> bool) -> Result<()> {
        self.0.speak(text, &mut |audio| {
            play(&audio.iter().map(|s| s / 1000.0).collect::<Vec<_>>())
        })
    }
}

/// The whole path, inaudibly. `AGENTEX_VOICE_MODEL` is an installed model.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "needs the model and a sound output"]
fn the_real_model_speaks_is_interrupted_and_starts_again() {
    let model = Model::new(std::env::var("AGENTEX_VOICE_MODEL").unwrap());
    let (speaker, mut events) = Speaker::with_parts(
        false,
        move || Pocket::load(&model).map(|p| Box::new(Quiet(p)) as Box<dyn Voice>),
        |sound| Box::new(DefaultOutput::new(sound)),
    );
    let mut next = || futures::executor::block_on(events.next()).unwrap();
    let mut clock = Instant::now();
    let mut lap = |what: &str| {
        println!("{:>5} ms  {what}", clock.elapsed().as_millis());
        clock = Instant::now();
    };
    speaker.prepare();
    assert_eq!(next(), Event::Ready);
    lap("load the model");
    let first = speaker.begin("a");
    first.push("He terminado de refactorizar el módulo de autenticación. Ahora paso los tests. ");
    assert_eq!(next(), Event::Started(first.id().clone()));
    lap("text to first audio");
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(speaker.state(), State::Speaking);

    lap("(speaking)");
    let second = speaker.begin("b");
    second.push("Dime, te escucho.");
    let id = second.id().clone();
    second.finish();
    assert_eq!(next(), Event::Stopped(first.id().clone()));
    lap("interrupted");
    assert_eq!(next(), Event::Started(id.clone()));
    lap("interruption to the next turn's audio");
    assert_eq!(next(), Event::Finished(id));
    lap("finished");
}
