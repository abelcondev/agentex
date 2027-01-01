# agentex-voice-input

Local speech recognition for the desktop app: the microphone, where speech
starts and ends, and live text from Parakeet TDT 0.6B v3 through
[transcribe.cpp](https://github.com/handy-computer/transcribe.cpp). Built for
Apple Silicon. It does not depend on the other agentex crates or on GPUI. The
app uses it for dictation and conversations: `crates/agentex-app/src/voice.rs`.

Audio stays in memory and is dropped once it is transcribed. The network is
used only by `ModelStore::download`.

## Using it

One `VoiceInput` for the app, one `Session` per use of the microphone:

```rust
let store = ModelStore::new(agentex_core::session::data_dir().join("models"));
let voice = VoiceInput::new(store.clone()); // loads nothing; clone it freely

let (session, mut events) = voice.start(chat_id, Options::conversation())?;
cx.spawn(async move |this, cx| {
    while let Some(event) = events.next().await {
        // Update the entity right here, without awaiting in between.
    }
})
.detach();
```

`Events` is a `futures::Stream` for any executor. No call blocks: each session
has a thread for its audio, and one more thread runs the model.

| Call | Microphone | Text |
|---|---|---|
| `pause()` / `resume()` | released / taken again | the open turn is kept and goes on |
| `mute(true)` / `mute(false)` | stays open | nothing is heard meanwhile, and the open turn is dropped |
| `finish()` | released | the last `Final`, then `Finished` |
| `cancel()`, or dropping the `Session` | released | nothing more, not even events already queued |
| `voice.start(…)` again, for any chat | moves to the new session | the previous session is cancelled |

Keep the `Session` until `Finished` arrives after `finish()`: dropping it
earlier discards the last text. Release happens on the session's thread, a few
milliseconds after the call.

**Modes.** `Options::dictation()` makes one turn of everything until `finish()`,
pauses included. `Options::conversation()` transcribes after 0.8 s of silence
(Talk configures 1.5 s by default). Complete requests go out immediately at
that point. Local Spanish and English cues such as “eh”, “mmm”, “este”,
“quiero que”, “um” or “could you” keep the transcript open for up to **5 s
of total silence**, including the configured wait. Speech that starts within
the window can finish qualifying in the detector's eight-frame onset window.
It continues the same message. Recognition time never restarts the clock.
The cues are heuristic and depend on what Parakeet transcribes.

Run `cargo run -p agentex-voice-input --example false_turns -- <models> pauses`
on macOS with a local model to replay speech at real time. Expect one message
at 1500 and 4900 ms and two at 5200 ms for each pair.

`end_silence` can be changed in both, and `least_level`:
the quietest voice, in dBFS, that starts a turn. Dictation takes any; a
conversation defaults to -45 in the library and -40 in Talk.
In conversation mode the upper median of voiced
frames must also meet the limit, including the playback adjustment on each
frame. Soft endings still count. After a strong answer and a pause, faint
audio is replaced by silence until a clearer voice resumes or the turn ends.

Settings › Voice offers a manual limit and an explicit Test mic action.
The test uses the echo-cancelled microphone for up to 20 seconds without a
recognizer. It skips startup, checks 2.4 seconds for steady room noise, and
offers a limit 12 dB above the upper decile (at least -45 dBFS). Only choosing
a limit saves it. Speech, silence, loud or unstable samples give no suggestion.
Keep other audio paused during the test. A steady external sound can resemble
room noise. No volume setting identifies who is speaking.

**Events**, in order:

- `State(Listening | Paused | Finishing)`. Before the first `Listening`, macOS
  may be asking for the microphone.
- `SpeechStarted`, `SpeechEnded`: a voice is heard, and it went quiet.
  `SpeechStarted` takes about 0.1 s and is the cue to interrupt playback.
- `Partial { turn, text }`: the whole turn so far. It replaces the previous one,
  words already shown included.
- `Final { turn, text }`: the definitive text, never empty. The app leaves isolated
  interjections in the draft and checks for echoes before sending.
- `NothingSaid { turn }`: it was a noise. Remove the turn's partials.
- `Finished`, `Failed(Error)`: the last event. A cancelled session just ends.

`session.level()` is the loudness from 0 to 1, to read on each frame of an
animation. `session.chat()` is the chat the text belongs to.

**Errors.** `start` returns `ModelMissing` at once; the rest arrive as `Failed`.
`PermissionDenied` can only be changed in System Settings › Privacy & Security ›
Microphone. After `ModelInvalid`, call `store.remove()` and download again (it
fails while a download is under way). After
`Microphone` (none, or unplugged), a new session can be started; if it went away
in the middle of a turn, that turn's `Final` comes first, after
`State(Finishing)`.

**Model.** `store.status()` is cheap. `store.download()` is a stream of
`Progress`, `Verifying`, and `Ready` or `Failed`; dropping it stops the
download, and the next one resumes. `voice.preload()` loads the model ahead
of time and `voice.unload()` frees it. Show `store.spec().credit` in
Settings › About › Acknowledgments with the source and CC BY 4.0 license. It is 740 MB, at a pinned revision with a checked SHA-256.

### For the integration

- **Through speakers**, the default microphone hears the app's own voice. Pass
  `EchoCancellingMicrophone` to `VoiceInput::with_parts` to use Apple's voice
  processing, which takes out whatever the Mac plays. It needs to hear about 3 s
  of it each time the microphone opens: `mute` the session meanwhile.
- **What is left of the echo still sounds like a voice**, only fainter, and the
  recognizer turns it into words such as "Yeah". `least_level` keeps it out, and
  `over_playback(true)` asks for 8 dB more while the app speaks. See
  [the measurements](#through-speakers).
- After `resume()`, silence ends a turn that was open before the pause, and its
  `Final` arrives. Cancel instead of pausing if it should not be sent.
- macOS shows the permission question only for an app whose `Info.plist` has
  `NSMicrophoneUsageDescription`, and kills one that asks without it.
  `scripts/bundle-macos.sh` adds it. An unbundled build counts as the terminal
  it was started from.
- ggml aborts a process that exits with a model loaded. This crate frees it in an
  exit handler, so quitting needs nothing special.
- `with_parts` also takes a fake microphone and recognizer, for tests.

## Building

transcribe.cpp is compiled from source: it needs CMake (`brew install cmake`)
and Xcode's command line tools.

```sh
cargo test -p agentex-voice-input
cargo run --release -p agentex-voice-input --example voice -- ~/voice-models download
cargo run --release -p agentex-voice-input --example voice -- ~/voice-models mic
```

Run `mic` from Terminal.app, which may ask for the microphone. `wav a.wav …`
plays recordings in real time instead, and prints when each text arrives.

`--example false_turns` measures what a conversation would send without the user
speaking: see [the report](../../docs/voice-false-turns.md).

## Through speakers

A Mac mini's own speakers and a microphone in the same room, with
`EchoCancellingMicrophone`, after the 3 s it takes to learn. Levels are of the
frames that sound like a voice:

| | Median | Loudest tenth |
|---|---|---|
| What is left of the app's voice, nobody talking | -50 to -65 dBFS | -41 to -60 |
| A macOS voice from the same speakers, at several volumes | -35 to -47 | -28 to -40 |

| Replies of the app with nobody talking | Turns that were sent |
|---|---|
| No least level | 4 of 6 replies |
| -45 dBFS | 4 in 10 |
| -45 dBFS, and -37 while the app speaks | none in 15 |

The price is that a quiet voice doesn't interrupt: speak up, or stop it by hand.
Talking over the app, a sentence comes through whole; one or two words often come
out wrong.

## What to expect

Measured on a Mac with an M4 and 16 GB, release build, 8-bit model:

| | |
|---|---|
| Final text, after the turn is considered over | 116–196 ms (5 recordings in real time), up to 342 ms with a build running |
| Same, counted from the last word | add the 0.8 s of silence that ends a turn |
| First live words | 0.9–2.5 s into those recordings |
| One run over 8 s of speech | 110–170 ms |
| The same with every core busy | 172 ms median (916 ms with ggml's default threads) |
| Loading the model, once | about 0.6 s, while already recording |
| Word error rate, Spanish, conversation mode | 3.0 % (40 FLEURS es_419 recordings, 996 words, numbers written as digits counted as errors) |

- **Spanish with English coding terms** works for the common ones: *commit*,
  *pull request*, *endpoint*, *login*, *token*, *sidebar*, *hook*, *push*,
  *deploy*, *workflow*, *backend*, *Redis*. In 16 phrases read by the macOS
  voices, *clippy*, *warnings*, *async await* and Rust's *struct Session* and
  *trait Send* came out wrong. No person has been recorded for this yet.
- **The language is detected, not chosen**: the model takes no hint. A word on its
  own can come out in another language (*dale* as «Далее», *sí* as "See"), and so
  can the first live words of a turn, until there is more to go by.
- **Live text is the turn transcribed again** two or three times a second, because
  this model does not stream. Turns are closed in parts of at most 20 s to bound
  it; a cut without a pause may leave a stray full stop. A run that has started
  cannot be stopped, so a cancelled one can delay the next by up to 0.3 s. Its
  text is discarded.
- **Memory**: the model takes about 0.7 GB while loaded.
- Only the M4 was measured. Slower chips refresh the live text less often. Intel
  Macs are not supported.
