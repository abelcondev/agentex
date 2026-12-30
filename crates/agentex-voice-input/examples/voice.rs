//! Tries voice input from a terminal, with the microphone or with recordings.
//!
//!   cargo run --release -p agentex-voice-input --example voice -- <folder> download
//!   cargo run --release -p agentex-voice-input --example voice -- <folder> mic [dictation]
//!   cargo run --release -p agentex-voice-input --example voice -- <folder> wav a.wav b.wav…
//!
//! `<folder>` is where the model is kept. `wav` plays each recording (16-bit or
//! float WAV) in real time as if it were the microphone, one turn per file,
//! and prints when each text arrived.

use agentex_voice_input::*;
use futures::StreamExt;
use futures::executor::block_on;
use std::any::Any;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [dir, command, rest @ ..] = &args[..] else {
        eprintln!("usage: voice <folder> download | mic [dictation] | wav <file>…");
        std::process::exit(2);
    };
    let store = ModelStore::new(dir);
    match command.as_str() {
        "download" => block_on(download(store)),
        "mic" => block_on(listen(VoiceInput::new(store), rest)),
        "wav" => rest.iter().for_each(|file| block_on(play(&store, file))),
        other => eprintln!("unknown command: {other}"),
    }
}

async fn download(store: ModelStore) {
    let mut download = store.download();
    while let Some(event) = download.next().await {
        match event {
            DownloadEvent::Progress { done, total } => {
                print!("\r{} of {} MB", done / 1_000_000, total / 1_000_000);
                let _ = std::io::stdout().flush();
            }
            other => println!("\n{other:?}"),
        }
    }
}

/// Prints everything until Ctrl-C.
async fn listen(voice: VoiceInput, rest: &[String]) {
    let options = match rest.first().map(String::as_str) {
        Some("dictation") => Options::dictation(),
        _ => Options::conversation(),
    };
    let (session, mut events) = voice.start("example", options).expect("start");
    while let Some(event) = events.next().await {
        println!("{:4.0}% {event:?}", session.level() * 100.0);
    }
}

/// Plays a recording followed by silence.
struct Recording {
    samples: Vec<f32>,
    rate: u32,
}

struct Playing(Arc<AtomicBool>);

impl Drop for Playing {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Microphone for Recording {
    fn authorize(&self, reply: Box<dyn FnOnce(Result<(), Error>) + Send>) {
        reply(Ok(()));
    }

    fn open(&self, sink: Sink) -> Result<Box<dyn Any + Send>, Error> {
        let stopped = Arc::new(AtomicBool::new(false));
        let (samples, rate, stop) = (self.samples.clone(), self.rate, stopped.clone());
        std::thread::spawn(move || {
            let chunk = rate as usize / 50;
            let started = Instant::now();
            let mut at = 0;
            while !stop.load(Ordering::SeqCst) {
                let end = (at + chunk).min(samples.len());
                let mut audio = samples.get(at..end).unwrap_or_default().to_vec();
                audio.resize(chunk, 0.0);
                sink.push(audio, rate);
                at += chunk;
                let next = Duration::from_secs_f64(at as f64 / f64::from(rate));
                std::thread::sleep(next.saturating_sub(started.elapsed()));
            }
        });
        Ok(Box::new(Playing(stopped)))
    }
}

async fn play(store: &ModelStore, file: &str) {
    let mut wav = hound::WavReader::open(file).expect("open the recording");
    let spec = wav.spec();
    assert_eq!(spec.channels, 1, "mono recordings only");
    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => wav.samples::<f32>().map(Result::unwrap).collect(),
        hound::SampleFormat::Int => wav
            .samples::<i16>()
            .map(|s| f32::from(s.unwrap()) / 32_768.0)
            .collect(),
    };
    let rate = spec.sample_rate;
    let length = Duration::from_secs_f64(samples.len() as f64 / f64::from(rate));
    let recording = Recording { samples, rate };
    let voice = VoiceInput::with_parts(Arc::new(recording), Arc::new(store.clone()));
    let started = Instant::now();
    let (session, mut events) = match voice.start(file, Options::conversation()) {
        Ok(started) => started,
        Err(e) => return println!("{file}: {e}"),
    };
    // Long enough after the end for the last turn to end by itself.
    let session = std::thread::spawn(move || {
        std::thread::sleep(length + Duration::from_millis(1_500));
        session.finish();
        session
    });
    let mut ended = Instant::now();
    let mut partials = 0;
    println!("== {file}");
    while let Some(event) = events.next().await {
        let at = started.elapsed().as_secs_f32();
        match event {
            Event::SpeechEnded => ended = Instant::now(),
            Event::Partial { text, .. } => {
                partials += 1;
                if partials == 1 {
                    println!("{at:6.2}s first words: {text}");
                }
            }
            Event::Final { text, .. } => println!(
                "{at:6.2}s final, {} ms after the turn ended ({partials} partials): {text}",
                ended.elapsed().as_millis()
            ),
            Event::Failed(e) => println!("{at:6.2}s failed: {e}"),
            _ => {}
        }
    }
    drop(session.join());
}
