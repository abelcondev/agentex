//! What gets through a conversation's checks without the user speaking (#524).
//!
//!   cargo run --release -p agentex-voice-input --example false_turns -- <folder> [group…]
//!
//! `<folder>` is where the model is kept. Groups: `noise`, `far`, `playback`,
//! `tail`, `short`, `speech`; all of them by default.
//!
//! The optional `pauses` group replays Spanish and English in real time.
//! Other groups run faster than real time. All use synthetic voices with the
//! real detector and model. The bench opens no microphone and knows no chat. A
//! "message" here is an [`Event::Final`], excluding interjections left as drafts.
//! Voices come from macOS `say`, written to a temporary folder.
//!
//! One line per clip, separated by tabs: group, what it is, its level in dBFS,
//! the least level, times speech started, messages, the least and mean token
//! confidence, and the text. Speech that starts is what lowers or pauses a reply.

use agentex_voice_input::*;
use futures::StreamExt;
use futures::executor::block_on;
use std::any::Any;
use std::f32::consts::TAU;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use transcribe_cpp::{Model, RunOptions, SessionOptions, TimestampKind};

const RATE: usize = SAMPLE_RATE as usize;
/// The noise of a quiet room, under everything.
const ROOM: f32 = -65.0;
/// What the app asks for unless Settings › Voice says otherwise, which is not
/// the crate's own default.
const END_SILENCE: Duration = Duration::from_secs(1);

/// Hands the test the way in to each session.
struct Line(Mutex<Sender<Sink>>);

impl Microphone for Line {
    fn authorize(&self, reply: Box<dyn FnOnce(Result<(), Error>) + Send>) {
        reply(Ok(()));
    }

    fn open(&self, sink: Sink) -> Result<Box<dyn Any + Send>, Error> {
        let _ = self.0.lock().unwrap().send(sink);
        Ok(Box::new(()))
    }
}

/// The text of a run and how sure the model was of each token.
type Runs = Arc<Mutex<Vec<(String, Vec<f32>)>>>;

/// The app's recognizer, with the same options, noting the confidences.
struct Parakeet {
    model: PathBuf,
    runs: Runs,
    /// Dropped with the model.
    freed: Mutex<Option<Sender<()>>>,
}

struct Listener {
    session: transcribe_cpp::Session,
    runs: Runs,
    _freed: Option<Sender<()>>,
}

impl Engine for Parakeet {
    fn check(&self) -> Result<(), Error> {
        Ok(())
    }

    fn load(&self) -> Result<Box<dyn Recognizer>, Error> {
        transcribe_cpp::disable_logging();
        let invalid = |e: transcribe_cpp::Error| Error::ModelInvalid(e.to_string());
        let model = Model::load(&self.model).map_err(invalid)?;
        let options = SessionOptions {
            n_threads: 1,
            ..SessionOptions::default()
        };
        Ok(Box::new(Listener {
            session: model.session_with(&options).map_err(invalid)?,
            runs: self.runs.clone(),
            _freed: self.freed.lock().unwrap().take(),
        }))
    }
}

impl Recognizer for Listener {
    fn transcribe(&mut self, pcm: &[f32]) -> Result<String, Error> {
        let options = RunOptions {
            timestamps: TimestampKind::Token,
            ..RunOptions::default()
        };
        // What a run that went wrong got to say counts too, as in the app.
        let heard = match self.session.run(pcm, &options) {
            Ok(heard) => heard,
            Err(e) => match e.partial() {
                Some(heard) => heard.clone(),
                None => return Err(Error::Recognition(e.to_string())),
            },
        };
        let text = heard.text.trim().to_string();
        let sure = heard.tokens.iter().map(|t| t.p).collect();
        self.runs.lock().unwrap().push((text.clone(), sure));
        Ok(text)
    }
}

struct Bench {
    voice: VoiceInput,
    sinks: Receiver<Sink>,
    runs: Runs,
}

struct Clip<'a> {
    group: &'a str,
    name: String,
    level: f32,
    audio: Vec<f32>,
    playback: bool,
}

impl Bench {
    /// Runs `clip` as a conversation of its own and prints what came of it.
    fn hear(&self, clip: &Clip, least_level: f32) {
        let options = Options {
            least_level,
            end_silence: END_SILENCE,
            ..Options::conversation()
        };
        self.runs.lock().unwrap().clear();
        let (session, mut events) = self.voice.start("bench", options).expect("start");
        let sink = self.sinks.recv().expect("the microphone opens");
        session.over_playback(clip.playback);
        let mut audio = clip.audio.clone();
        audio.resize(audio.len() + 2 * RATE, 0.0);
        let mut noise = Noise(99);
        let room = decibels_to_gain(ROOM);
        audio
            .iter_mut()
            .for_each(|s| *s = (*s + noise.next() * room * 1.7).clamp(-1.0, 1.0));
        let start = std::time::Instant::now();
        for (i, chunk) in audio.chunks(320).enumerate() {
            if clip.group == "pauses" {
                let at = Duration::from_millis(i as u64 * 20);
                std::thread::sleep(at.saturating_sub(start.elapsed()));
            }
            sink.push(chunk.to_vec(), SAMPLE_RATE);
        }
        session.finish();
        let (starts, messages) = block_on(async {
            let (mut starts, mut messages) = (0, Vec::new());
            while let Some(event) = events.next().await {
                match event {
                    Event::SpeechStarted => starts += 1,
                    Event::Final { text, .. } if !interjection(&text) => messages.push(text),
                    Event::Failed(e) => panic!("{}: {e}", clip.name),
                    _ => {}
                }
            }
            (starts, messages)
        });
        let runs = self.runs.lock().unwrap();
        // Each message's own run; long ones made of parts have none.
        let sure: Vec<f32> = messages
            .iter()
            .filter_map(|m| runs.iter().rev().find(|(text, _)| text == m))
            .flat_map(|(_, sure)| sure.iter().copied())
            .collect();
        let least = sure.iter().copied().fold(f32::NAN, f32::min);
        let mean = sure.iter().sum::<f32>() / sure.len() as f32;
        println!(
            "{}\t{}\t{:.0}\t{least_level:.0}\t{starts}\t{}\t{least:.2}\t{mean:.2}\t{}",
            clip.group,
            clip.name,
            clip.level,
            messages.len(),
            messages.join(" | ")
        );
    }
}

/// The same numbers every time, evenly spread over [-1, 1].
struct Noise(u64);

impl Noise {
    fn next(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 40) as f32 / (1u64 << 23) as f32 - 1.0
    }
}

fn decibels_to_gain(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

fn decibels(samples: &[f32]) -> f32 {
    let power = samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32;
    10.0 * power.max(1e-10).log10()
}

/// The level of `audio`: the median of its frames that sound like a voice, as
/// in the README, or of its loudest tenth of frames when none does.
fn level(audio: &[f32]) -> f32 {
    let mut detector = earshot::Detector::default_boxed();
    let (mut voiced, mut all) = (Vec::new(), Vec::new());
    for frame in audio.as_chunks::<256>().0 {
        let loud = decibels(frame);
        all.push(loud);
        if detector.predict(&frame[..]).as_f32() >= 0.5 {
            voiced.push(loud);
        }
    }
    voiced.sort_by(f32::total_cmp);
    all.sort_by(f32::total_cmp);
    if voiced.len() >= 5 {
        voiced[voiced.len() / 2]
    } else {
        all[all.len() * 19 / 20]
    }
}

fn at_level(audio: &[f32], to: f32) -> Vec<f32> {
    let gain = decibels_to_gain(to - level(audio));
    audio.iter().map(|s| s * gain).collect()
}

/// A voice from across a room: dull, and with its reflections.
fn across_the_room(audio: &[f32]) -> Vec<f32> {
    let mut out = vec![0.0; audio.len() + RATE / 2];
    let mut noise = Noise(5);
    let echoes: Vec<(usize, f32)> = (0..60)
        .map(|i| {
            let at = i as f32 / 60.0;
            let samples = (at * 0.4 * RATE as f32) as usize;
            (samples, noise.next() * 0.5 * (-5.0 * at).exp())
        })
        .chain([(0, 1.0)])
        .collect();
    let mut low = 0.0;
    for (i, s) in audio.iter().enumerate() {
        low += 0.5 * (s - low);
        for (after, gain) in &echoes {
            out[i + after] += low * gain;
        }
    }
    out
}

/// Four seconds of each noise.
fn noises(seed: u64) -> Vec<(&'static str, Vec<f32>)> {
    let mut noise = Noise(seed * 7919 + 1);
    let time = |i: usize| i as f32 / RATE as f32;
    let length = 4 * RATE;
    // Bursts at uneven times: how often, how long, and what each is made of.
    let mut bursts = |every: f32, decay: f32, tone: f32, rough: f32| {
        let mut out = vec![0.0; length];
        let mut at = 0.2;
        while at < 3.6 {
            let from = (at * RATE as f32) as usize;
            let pitch = tone * (1.0 + 0.2 * noise.next());
            let hard = 0.7 + 0.3 * noise.next();
            let mut low = 0.0;
            for i in 0..((decay * 6.0 * RATE as f32) as usize).min(length - from) {
                low += 0.6 * (noise.next() - low);
                let body = (TAU * pitch * time(i)).sin() * (1.0 - rough) + low * rough;
                let attack = (time(i) / (decay * 0.2)).min(1.0);
                out[from + i] += hard * attack * body * (-time(i) / decay).exp();
            }
            at += every * (1.0 + 0.6 * noise.next());
        }
        out
    };
    let keys = bursts(0.14, 0.006, 2500.0, 0.8);
    let knocks = bursts(0.5, 0.05, 140.0, 0.3);
    let coughs = bursts(1.2, 0.12, 320.0, 0.7);
    let dishes = bursts(0.6, 0.15, 1800.0, 0.1);
    let white: Vec<f32> = (0..length).map(|_| noise.next()).collect();
    let mut low = 0.0;
    let fan = white
        .iter()
        .map(|s| {
            low += 0.05 * (s - low);
            low
        })
        .collect();
    let hum = (0..length)
        .map(|i| {
            (1..6)
                .map(|h| (TAU * 50.0 * h as f32 * time(i)).sin() / h as f32)
                .sum()
        })
        .collect();
    let mut phase = 0.0;
    let mut pitch = 220.0;
    let melody = (0..length)
        .map(|i| {
            if i % (RATE * 3 / 10) == 0 {
                pitch = 220.0 * 2f32.powf((noise.next() * 7.0).round() / 12.0);
            }
            phase += TAU * pitch / RATE as f32;
            let fade = 1.0 - (i % (RATE * 3 / 10)) as f32 / (RATE as f32 * 0.4);
            fade * (1..5)
                .map(|h| (phase * h as f32).sin() / h as f32)
                .sum::<f32>()
        })
        .collect();
    vec![
        ("white noise", white),
        ("fan", fan),
        ("mains hum", hum),
        ("keyboard", keys),
        ("knocks", knocks),
        ("cough-like bursts", coughs),
        ("dishes", dishes),
        ("melody", melody),
    ]
}

/// `text` read by a macOS voice into `dir`, without playing it.
fn say(dir: &Path, voice: &str, text: &str) -> Vec<f32> {
    let file = dir.join("say.wav");
    let said = std::process::Command::new("/usr/bin/say")
        .args(["-v", voice, "--data-format=LEI16@16000", "-o"])
        .arg(&file)
        .arg(text)
        .status()
        .expect("run say");
    assert!(said.success(), "say -v {voice:?}");
    let mut wav = hound::WavReader::open(&file).expect("open what say wrote");
    wav.samples::<i16>()
        .map(|s| f32::from(s.unwrap()) / 32_768.0)
        .collect()
}

const SPANISH: [&str; 2] = ["Mónica", "Paulina"];
const ENGLISH: [&str; 2] = ["Samantha", "Reed (English (US))"];

fn voices(dir: &Path, spanish: &[&str], english: &[&str]) -> Vec<(String, Vec<f32>)> {
    let mut out = Vec::new();
    for (voices, texts) in [(SPANISH, spanish), (ENGLISH, english)] {
        for voice in voices {
            for text in texts {
                let name = voice.split(' ').next().unwrap();
                out.push((format!("{name}: {text}"), say(dir, voice, text)));
            }
        }
    }
    out
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [folder, groups @ ..] = &args[..] else {
        eprintln!("usage: false_turns <folder> [group…]");
        std::process::exit(2);
    };
    let wanted = |group: &str| groups.is_empty() || groups.iter().any(|g| g == group);
    let dir = std::env::temp_dir().join(format!("false-turns-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temporary folder");
    let (opened, sinks) = channel();
    let (freeing, freed) = channel();
    let runs = Runs::default();
    let engine = Parakeet {
        model: ModelStore::new(folder).path().to_path_buf(),
        runs: runs.clone(),
        freed: Mutex::new(Some(freeing)),
    };
    let voice = VoiceInput::with_parts(Arc::new(Line(Mutex::new(opened))), Arc::new(engine));
    let bench = Bench { voice, sinks, runs };
    let product = Options::conversation().least_level;
    let clip = |group, name: &str, level, audio, playback| Clip {
        group,
        name: name.to_string(),
        level,
        audio,
        playback,
    };

    if groups.iter().any(|g| g == "pauses") {
        for (voice, first, rest) in [
            ("Mónica", "Quiero que, eh", "revises este cambio."),
            ("Samantha", "Could you, um", "review this change?"),
            ("Paulina", "Quiero que", "revises este cambio."),
            ("Samantha", "Could you", "review this change?"),
        ] {
            // Exclude the padding say adds so the gap is measured between words.
            let spoken = |text| {
                let audio = at_level(&say(&dir, voice, text), -24.0);
                let start = audio.iter().position(|s| s.abs() > 0.01).unwrap();
                let end = audio.iter().rposition(|s| s.abs() > 0.01).unwrap();
                audio[start..=end].to_vec()
            };
            let head = spoken(first);
            let tail = spoken(rest);
            for ms in [1500, 4900, 5200] {
                let mut audio = head.clone();
                audio.resize(audio.len() + ms * RATE / 1000, 0.);
                audio.extend_from_slice(&tail);
                let name = format!("{voice} {first} {ms}ms");
                bench.hear(&clip("pauses", &name, -24., audio, false), product);
            }
        }
    }

    if wanted("noise") {
        bench.hear(
            &clip("noise", "quiet room", ROOM, vec![0.0; 60 * RATE], false),
            product,
        );
        for seed in 1..=5 {
            for (name, audio) in noises(seed) {
                for to in [-50.0, -40.0, -30.0, -20.0] {
                    let audio = at_level(&audio, to);
                    // With the app quiet, and while it reads a reply.
                    bench.hear(&clip("noise", name, to, audio.clone(), false), product);
                    bench.hear(&clip("noise over a reply", name, to, audio, true), product);
                }
            }
        }
    }
    let far = voices(
        &dir,
        &[
            "Mañana por la tarde vamos a comprar el pan y luego cenamos en casa.",
            "Borra los archivos que ya no se usan.",
        ],
        &[
            "The weather tomorrow will be mostly sunny with a light wind.",
            "Go ahead and delete the old files.",
        ],
    );
    if wanted("far") {
        for (name, audio) in &far {
            let audio = across_the_room(audio);
            for to in [-65.0, -60.0, -55.0, -50.0, -45.0, -40.0, -35.0] {
                let clip = clip("far", name, to, at_level(&audio, to), false);
                for least in [product, -40.0, -35.0] {
                    bench.hear(&clip, least);
                }
            }
        }
    }
    if wanted("playback") {
        for (name, audio) in &far {
            for to in [-55.0, -50.0, -45.0, -40.0, -35.0] {
                bench.hear(
                    &clip("playback", name, to, at_level(audio, to), true),
                    product,
                );
            }
        }
    }
    if wanted("tail") {
        // The user says one word, and someone else goes on in the background.
        let word = at_level(&say(&dir, "Mónica", "Vale."), -28.0);
        for (name, audio) in &far {
            for to in [-65.0, -60.0, -55.0, -50.0] {
                let mut both = word.clone();
                both.extend(at_level(&across_the_room(audio), to));
                bench.hear(
                    &clip("tail", &format!("Vale + {name}"), to, both, false),
                    product,
                );
            }
        }
    }
    if wanted("short") {
        let words = voices(&dir, &["Sí.", "No.", "Vale."], &["Yes.", "No.", "Okay."]);
        for (name, audio) in &words {
            for to in [-50.0, -45.0, -40.0, -35.0, -30.0, -25.0] {
                let clip = clip("short", name, to, at_level(audio, to), false);
                for least in [product, -40.0, -35.0] {
                    bench.hear(&clip, least);
                }
            }
        }
    }
    if wanted("speech") {
        let texts = voices(
            &dir,
            &[
                "Corre los tests y dime si falla alguno.",
                "Abre el archivo de configuración, [[slnc 600]] y cambia el puerto.",
            ],
            &[
                "Run the tests and tell me if any of them fails.",
                "Open the settings file, [[slnc 600]] and change the port.",
            ],
        );
        for (name, audio) in &texts {
            // As said, and with an ending that fades by 12 dB.
            let mut soft = audio.clone();
            let from = audio.len() * 6 / 10;
            for (i, s) in soft[from..].iter_mut().enumerate() {
                *s *= decibels_to_gain(-12.0 * i as f32 / (audio.len() - from) as f32);
            }
            for (how, audio) in [("", audio), (" (soft ending)", &soft)] {
                for to in [-45.0, -40.0, -35.0, -30.0, -25.0] {
                    let name = format!("{name}{how}");
                    let clip = clip("speech", &name, to, at_level(audio, to), false);
                    for least in [product, -40.0, -35.0] {
                        bench.hear(&clip, least);
                    }
                }
            }
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
    // ggml aborts a process that exits with a model loaded.
    drop(bench);
    let _ = freed.recv();
}
