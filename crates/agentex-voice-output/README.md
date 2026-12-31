# agentex-voice-output

Local speech for the desktop app, in Spanish and English. By default Lola reads Spanish and Alba reads English; George can read both. Everything runs in this process on the CPU. There is no Python and no speech service, and the network is only used to download the model once.

It knows nothing about GPUI, chats or the microphone. The app reads replies aloud with it in a voice conversation: `crates/agentex-app/src/voice.rs`.

## Using it

```rust
use agentex_voice_output::{Event, Model, Speaker};

let model = Model::new(agentex_core::session::data_dir().join("voice/pocket-tts-es"));
let (speaker, mut events) = Speaker::new(model.clone());

let turn = speaker.begin(session_id);   // interrupts whatever was being said
turn.push("He terminado el cam");       // pieces of any size
turn.push("bio. Ahora paso los tests.");
turn.finish();                          // or just drop it
```

Create one `Speaker` for the app and keep it while voice mode is on. It costs a thread; the model is loaded by `prepare()` or by the first turn, and freed when the `Speaker` is dropped.

No method of `Speaker` or `Turn` blocks, so call them from the UI thread. Read `events`, a `futures` stream, in a `cx.spawn` task.

| Call | What it does |
|---|---|
| `Model::with_voice(voice)` | The same model read by another `VoiceName`: `Native` (Lola or Alba, the default) or `George`. The folder, weights and tokenizer are shared, and each voice is a file of about 6 MB that stays beside the others. |
| `Model::is_installed()` | Whether the files are here, by size, for the model's voice. Cheap enough for `render`. |
| `Model::bytes()` / `missing_bytes()` | What they take, about 225 MB, and what is left to download: only the voice if the rest is here. |
| `Model::install(progress).await` | Downloads what is missing or damaged, checking each file's SHA-256. `progress` gets the bytes downloaded so far and how many there are to download. Dropping the future cancels it. Needs tokio. |
| `Speaker::prepare()` | Loads the model ahead of time. Answers `Ready` or `Failed`. |
| `Speaker::begin(session)` | Opens a turn and returns it. There is only one at a time: the one before is interrupted. |
| `Turn::push(text)` | Adds text. False if the turn is over, and then nothing is said. |
| `Turn::finish()`, or dropping it | No more text: says what is left and ends. |
| `Turn::stop()` / `Speaker::stop()` | Interrupts this turn / whichever is open. |
| `Speaker::pause()` / `resume()` | Holds playback and goes on from the same sample. A pause also holds turns begun during it, until `resume()`. |
| `Speaker::duck(bool)` | Goes on in a low voice, or back to normal: for when someone may have started to talk. |
| `Speaker::state()` | `Idle`, `Waiting` (a turn is open with nothing to play yet), `Speaking` or `Paused`. |
| `Speaker::level()` | RMS of what is playing right now, 0 in silence and mostly 0.02 to 0.2 in speech. An atomic read: call it on every frame of the orb. |
| `Speaker::current()` | The `TurnId` being said. |

### Events

`Started(turn)`, then one of `Finished(turn)`, `Stopped(turn)` or `Failed { turn, error }`. A turn can end without having started. After its last event nothing more is heard or reported of it. `TurnId` carries the session and a number that grows with every turn.

`Error::ModelMissing` is the one to act on: offer the download. A failure ends the turn, not the `Speaker`: after installing the model, the next `begin` works.

### What it guarantees

- **Order**: sentences are said in the order they were written.
- **Interruption**: `stop`, `begin` and dropping the `Speaker` take effect in the next buffer the output asks for, with a 5 ms fade. What was queued is thrown away.
- **No stale speech**: audio and text of an interrupted turn are refused, even if the model was in the middle of a frame or the `Turn` is still around. A chat that is no longer active can't speak over another.

### Left to the integration

- **Code blocks, diffs and logs**: `push` says everything it is given, so leave them out. Inline Markdown (`**`, backticks, links, headings) is fine.
- **Chat changes**: call `pause()` or `stop()` when the chat changes. Losing focus needs neither: playback goes on behind other apps.
- **Self-triggering**: `Finished` means that the output took the last sample. The device still has its own buffer to play, tens of milliseconds, or a few hundred over Bluetooth. Echo cancellation is not done here: `agentex-voice-input` has it.
- **Credit**: show `ATTRIBUTION`, `EN_ATTRIBUTION` and `GEORGE_ATTRIBUTION` with the sources and licenses in Settings › About › Acknowledgments.

## What it says

A sentence is said when it is complete, or at the end of its line: half a sentence comes out with the wrong intonation. So the first audio waits for the first sentence, and an assistant that opens with a short one is heard sooner.

References to issues and pull requests are read digit by digit in both languages (`src/reference.rs`), and a long sentence is never cut inside one. The same digit three or more times running gets pauses in between, except zeros: without them the voices lose count.

The English model says amounts and percentages well as they are written, so `src/english.rs` only writes out what it skips or garbles:

| Written | Said |
|---|---|
| PR #514 with 3 commits | PR number five one four with 3 commits |
| v0.9.0 | version zero point nine point zero |
| 9:05, 12:00 | nine oh five, twelve o'clock |

The Spanish model reads Spanish prose. Digits, acronyms, paths and identifiers come out as noise if they reach it raw, so `src/spoken.rs` writes them the way they are read aloud:

| Written | Said |
|---|---|
| la PR #514 con 3 commits | la pe erre número cinco uno cuatro con tres commits |
| 33 ms, un 45% menos | treinta y tres milisegundos, un cuarenta y cinco por ciento menos |
| `src/speaker.rs:42` | speaker punto erre ese, línea cuarenta y dos |
| `get_user_name()` | get iúser néim |
| JSON por HTTPS | yeison por hache te te pe ese |
| Node >= 20 | nóud mayor o igual que veinte |

English coding terms the voice gets wrong are respelled in `src/spoken/lexicon.rs`. To add one, compare both spellings with the `wav` command below.

## Measured

On an M4 with 16 GB, in release, while other builds were running:

| | |
|---|---|
| Text to first block of audio, model warm | 15–54 ms; medians of 18 to 33 ms, by length of the sentence |
| Text to the first sound that isn't silence | 22–90 ms; medians of 31 to 59 ms |
| Synthesis | 8 to 10 times faster than real time |
| Loading the model | under 0.5 s |
| Memory with the model loaded | about 470 MB (peak footprint) |
| Opening the sound output | about 50 ms, only after 3 s of silence |

The Python package (4.0.1) took 33–49 ms to the first warm block on an M4, so the Rust version is at least as fast. Its first block is silence, some 300 ms of it before each sentence. Here that lead is cut to 40 ms, which is why the second row is the one that is heard.

The speech threads run at user-interactive priority, because agents build while the voice talks. With a load average of 90 that kept synthesis at 1.8 to 3.3 times real time and the first sound at 60 to 170 ms (medians). Without it, synthesis fell to 0.5 to 1.0 times, which stutters.

Quality was checked by transcribing the audio back with Whisper (small). Spanish prose came back right, including sentences of up to 50 tokens and paragraphs of 25 s, and there was no clipping. Known limits:

- Some English terms keep a strong Spanish accent. Each was said 15 times in sentences and transcribed back with Parakeet:

  | Term | As written | Respelled |
  |---|---|---|
  | merge | 15 | not needed |
  | squash | 13 | 13 at best, so it is left as written |
  | build | 10 | 15 as "bild" |
  | issue | 0 | 9 as "íschuu", and several of the misses were heard as "ischu" |

  Respelling only changes what is said, never the text on screen.

  That table is Lola's. George was compared with her on every term of the lexicon, four times each in two sentences, and is understood as well or better, so he uses the same spellings.
- "C++" and "C#" in Spanish are transcribed as "C" and "César" with either voice.
- Sentences of one or two words are a little less steady. They are said together with the next one when it has already arrived.
- There is one speed. Kyutai also has a 24-layer Spanish model, of higher quality by their account and three times bigger; it is not supported.
- Three or more equal digits, as in #888, now and then come out with one too many.
- Numbers guess the gender of what they count from its ending.

### Hardware

Built for Apple Silicon. Synthesis uses four threads, only while there is something to say, and keeps at most 10 s of audio ready. An Intel Mac should work, but was not tested. Elsewhere everything but playback builds, for CI; a turn fails with `Error::Output`.

## Terms

- **Model**: [Pocket TTS](https://huggingface.co/kyutai/pocket-tts-without-voice-cloning) by Kyutai, CC BY 4.0: commercial use and redistribution are allowed, with credit. It is the public variant without the voice cloning encoder, so it needs no account. agentex doesn't redistribute it: each user downloads it from Kyutai's repository, at a pinned revision. The model card forbids impersonation, deception and other harmful uses.
- **English voice** is [Alba](https://huggingface.co/kyutai/tts-voices/tree/main/alba-mackenna), bundled by Kyutai with the English model. Use `Model::english(dir)` with a separate folder or pass `--english` before the folder in the example below.
- **Spanish voice**: Lola is one of the voices Kyutai publishes with the model, under the same license. It was made from a Mozilla Common Voice recording (`common_voice_es_19762977`); Common Voice is CC0. Kyutai's page of voice licenses doesn't list Lola, so this comes from the name of the source file.
- **George**, in both languages, is speaker p315 of the [CSTR VCTK Corpus](https://datashare.ed.ac.uk/handle/10283/3443) (University of Edinburgh), CC BY 4.0, from [a recording enhanced by Kyutai](https://huggingface.co/kyutai/tts-voices/blob/main/vctk/p315_023_enhanced.wav). Use `Model::with_voice(VoiceName::George)` or pass `--george` before the folder in the example below.
- **Runtime**: [`ptts`](https://crates.io/crates/ptts) (MIT or Apache 2.0), which Kyutai's own standalone binary is built on. `src/pocket.rs` follows that binary's source, which is MIT.

## Trying it

```sh
run() { cargo run --release -p agentex-voice-output --example speak -- "$@"; }
run /tmp/lola install
run /tmp/lola say "Hola, soy Lola. He abierto la PR #514."
run /tmp/lola wav /tmp/out "Una frase." "Otra frase."   # /tmp/out-0.wav, /tmp/out-1.wav
run /tmp/lola bench
run --george /tmp/lola install                          # only his voice, in the same folder
run --george /tmp/lola wav /tmp/george "Una frase."

# With the real model and sound output, too quiet to hear:
AGENTEX_VOICE_MODEL=/tmp/lola cargo test -p agentex-voice-output -- --include-ignored
```
