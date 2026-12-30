//! Downloads the model, says something, writes it to a file or measures it.
//!
//! ```sh
//! cargo run --release -p agentex-voice-output --example speak -- MODEL_DIR install
//! cargo run --release -p agentex-voice-output --example speak -- MODEL_DIR say "Hola, soy Lola."
//! cargo run --release -p agentex-voice-output --example speak -- MODEL_DIR wav out "Hola." "Otra."
//! cargo run --release -p agentex-voice-output --example speak -- MODEL_DIR bench
//! ```

use agentex_voice_output::{ATTRIBUTION, DOWNLOAD_BYTES, Event, Model, SAMPLE_RATE, Speaker};
use anyhow::{Context, Result, bail};
use futures::StreamExt;
use std::time::Instant;

/// From a couple of words to a sentence at the model's limit.
const BENCH: [&str; 4] = [
    "Hola, soy Lola.",
    "He terminado de refactorizar el módulo de autenticación.",
    "Ahora hago un commit, abro la PR #514 en GitHub y espero al pipeline.",
    "Cambié src/main.rs para que la función get_user_name devuelva un Result, y los 42 tests pasan.",
];
const ROUNDS: usize = 5;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let english = args.first() == Some(&"--english");
    let [dir, command, rest @ ..] = &args[usize::from(english)..] else {
        bail!("usage: speak [--english] MODEL_DIR install | say TEXT… | wav PREFIX TEXT… | bench");
    };
    let (model, credit, bytes) = if english {
        (
            Model::english(dir),
            agentex_voice_output::EN_ATTRIBUTION,
            agentex_voice_output::EN_DOWNLOAD_BYTES,
        )
    } else {
        (Model::new(dir), ATTRIBUTION, DOWNLOAD_BYTES)
    };
    match *command {
        "install" => {
            println!("{credit}");
            let shown = std::cell::Cell::new(0);
            let progress = |done: u64| {
                let percent = done * 100 / bytes;
                if percent >= shown.get() + 10 {
                    shown.set(percent);
                    println!("{percent}%");
                }
            };
            model.install(progress).await?;
            println!("installed in {dir}");
        }
        "say" => say(model, rest).await?,
        "wav" => {
            let (prefix, texts) = rest.split_first().context("wav needs a prefix")?;
            let mut audio = vec![vec![]; texts.len()];
            agentex_voice_output::render(&model, texts, |i, samples| {
                audio[i].extend_from_slice(samples)
            })?;
            for (i, samples) in audio.iter().enumerate() {
                write_wav(&format!("{prefix}-{i}.wav"), samples)?;
            }
        }
        "bench" => bench(&model)?,
        other => bail!("unknown command {other}"),
    }
    Ok(())
}

async fn say(model: Model, texts: &[&str]) -> Result<()> {
    let (speaker, mut events) = Speaker::new(model);
    speaker.prepare();
    let start = Instant::now();
    while let Some(event) = events.next().await {
        println!("{:>6} ms  {event:?}", start.elapsed().as_millis());
        match event {
            Event::Ready => {
                let turn = speaker.begin("example");
                // As a chat would: a few characters at a time.
                for c in texts.join(" ").chars() {
                    turn.push(c.encode_utf8(&mut [0; 4]));
                }
            }
            Event::Started(_) => {}
            Event::Failed { error, .. } => return Err(error.into()),
            Event::Finished(_) | Event::Stopped(_) => return Ok(()),
        }
    }
    Ok(())
}

fn bench(model: &Model) -> Result<()> {
    let texts = [&["Calentando."][..], &BENCH.repeat(ROUNDS)].concat();
    let start = Instant::now();
    // For each text: seconds to its first audio, seconds in all, samples.
    let mut runs: Vec<(f64, f64, usize)> = vec![];
    agentex_voice_output::render(model, &texts, |i, samples| {
        let now = start.elapsed().as_secs_f64();
        if i == runs.len() {
            let before = runs.last().map_or(0.0, |r| r.1);
            runs.push((now - before, now, 0));
        }
        runs[i].1 = now;
        runs[i].2 += samples.len();
    })?;
    println!("loaded and spoke in {:.0} ms", runs[0].0 * 1e3);
    for (t, text) in BENCH.iter().enumerate() {
        let picked = (0..ROUNDS).map(|r| 1 + r * BENCH.len() + t);
        let mut first: Vec<f64> = picked.clone().map(|i| runs[i].0 * 1e3).collect();
        first.sort_by(f64::total_cmp);
        let audio: f64 = picked
            .clone()
            .map(|i| runs[i].2 as f64 / f64::from(SAMPLE_RATE))
            .sum();
        let took: f64 = picked.map(|i| runs[i].1 - runs[i - 1].1).sum();
        println!(
            "first audio {:.0}–{:.0} ms, median {:.0}; {:.1}x real time: {text}",
            first[0],
            first[ROUNDS - 1],
            first[ROUNDS / 2],
            audio / took,
        );
    }
    Ok(())
}

/// 16-bit mono.
fn write_wav(path: &str, samples: &[f32]) -> Result<()> {
    let bytes = samples.len() as u32 * 2;
    let mut out = vec![];
    out.extend(b"RIFF");
    out.extend((36 + bytes).to_le_bytes());
    out.extend(b"WAVEfmt ");
    out.extend(16u32.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(1u16.to_le_bytes());
    out.extend(SAMPLE_RATE.to_le_bytes());
    out.extend((SAMPLE_RATE * 2).to_le_bytes());
    out.extend(2u16.to_le_bytes());
    out.extend(16u16.to_le_bytes());
    out.extend(b"data");
    out.extend(bytes.to_le_bytes());
    out.extend(
        samples
            .iter()
            .flat_map(|s| ((s.clamp(-1.0, 1.0) * 32767.0) as i16).to_le_bytes()),
    );
    std::fs::write(path, out).with_context(|| format!("cannot write {path}"))
}
