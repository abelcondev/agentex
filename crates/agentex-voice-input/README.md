# agentex-voice-input

Local speech recognition for the desktop app: the microphone, where speech
starts and ends, and live text from Parakeet TDT 0.6B v3 through
[transcribe.cpp](https://github.com/handy-computer/transcribe.cpp). Built for
Apple Silicon. It does not depend on the other agentex crates or on GPUI, and
nothing in the app uses it yet: that is #515.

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
| `finish()` | released | the last `Final`, then `Finished` |
| `cancel()`, or dropping the `Session` | released | nothing more, not even events already queued |
| `voice.start(…)` again, for any chat | moves to the new session | the previous session is cancelled |

Keep the `Session` until `Finished` arrives after `finish()`: dropping it
earlier discards the last text. Release happens on the session's thread, a few
milliseconds after the call.

**Modes.** `Options::dictation()` makes one turn of everything until `finish()`,
pauses included. `Options::conversation()` ends a turn after 0.8 s of silence
and keeps listening. `end_silence` can be changed in both.

**Events**, in order:

- `State(Listening | Paused | Finishing)`. Before the first `Listening`, macOS
  may be asking for the microphone.
- `SpeechStarted`, `SpeechEnded`: a voice is heard, and it went quiet.
  `SpeechStarted` takes about 0.1 s and is the cue to interrupt playback.
- `Partial { turn, text }`: the whole turn so far. It replaces the previous one,
  words already shown included.
- `Final { turn, text }`: the definitive text, never empty. Only this is meant
  to be sent.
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
of time and `voice.unload()` frees it. Show `store.spec().credit` next to it: the
model is CC BY 4.0. It is 740 MB, at a pinned revision with a checked SHA-256.

### For the integration

- There is **no echo cancellation**: through speakers, the microphone hears the
  app's own voice. Pause while speaking, or implement `Microphone` over Apple's
  voice processing and pass it to `VoiceInput::with_parts`.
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
