# Voice messages nobody said (#524)

A conversation twice sent a complete message that the user had not said. This
is what the code and the measurements say about it, and what to change. No
behavior changes here. The audio of the two incidents was not kept, so their
cause is inferred, not confirmed.

## Conclusion

- **Most likely, a real voice that was not the user's**: a person, a TV or a call
  near the microphone. Nothing in the pipeline asks whose voice it is. From
  -45 dBFS up, every background sentence tried was sent, nearly word for word.
- **Unlikely, noise turned into words**: synthetic noise did send messages, but only
  interjections such as "Yeah." or "Mm-hmm.", never a sentence.
- **The model's confidence can't tell them apart.** Background sentences score as
  high as the user's, and a genuine "sí" scores lower than noise.
- **Recommended**: a minimum voice level the user can set against a live meter,
  applied to the whole turn and not only to its first 80 ms, and lone
  interjections left in the composer instead of sent.

## The path of a message

| Step | Code | What it lets through |
|---|---|---|
| Capture | `echo.rs`, `open` | Removes what this Mac plays, imperfectly. Everything else in the room stays |
| Onset | `segment.rs`, `Segmenter::frame` | 5 of 8 frames (80 ms) that score 0.5 as voice and reach -45 dBFS; -37 while the app speaks |
| Going on | same, `SOFTER` | Once started, 8 dB less is enough: anything voiced from -53 dBFS joins the turn and delays its end |
| End | same, and `turns.rs`, `close` | 1 s without voice, or what Settings › Voice says. The turn needs 190 ms of voice in total, at the lower level |
| Recognition | `recognizer.rs`, `transcribe` | Returns text only. The confidence of each token is available and dropped |
| Echo of the reply | `voice.rs`, `is_echo` | Drops 4 words or more that repeat the current reply. Shorter echoes pass, and so does the sound of other apps |
| Submission | `voice.rs`, `on_talk`, `send_spoken` | Any text that is not empty is sent, with no confirmation |

The level is checked only frame by frame. A faint voice starts a turn on its loudest
syllables, and then the lower limit keeps it going.

Settings › Voice already says that a conversation "hears everyone near the
microphone and sends what they say". The incidents fit that description.

## Measurements

`crates/agentex-voice-input/examples/false_turns.rs` runs the real detector,
turns and model over synthetic audio. It opens no microphone, plays nothing and
has no chat or agent: a "message" is the `Final` event the app would send. It uses
the app's default silence of 1 s. A second full run gave the same 1017 lines.

```sh
cargo run --release -p agentex-voice-input --example false_turns -- ~/.local/share/agentex/models
```

It takes about two minutes on an M4. Add `noise`, `far`, `playback`, `tail`, `short` or `speech`
to run only those. Levels are the median of the frames that sound like a
voice, as in the crate's README. A -65 dBFS room noise is under every clip.

### Without the user speaking

A minute of quiet room started nothing. Of the noises, 5 clips of 4 s per level:

| Noise | Sent at -50 | -40 | -30 | -20 dBFS |
|---|---|---|---|---|
| Keyboard, knocks, dishes, mains hum | 0 of 20 | 0 | 0 | 0 |
| White noise | 0 of 5 | 0 | 0 | 1 |
| Fan | 0 of 5 | 0 | 1 | 0 |
| Cough-like bursts | 0 of 5 | 0 | 0 | 2 |
| Melody | 0 of 5 | 4 | 2 | 1 |

All 11 were "Yeah.", "Mm-hmm.", "Oh.", "Oh, yeah." or "Well,".

The same clips with the limit used while the app reads a reply: at -40 dBFS and below
none starts speech, so a reply is not disturbed. At -30, 17 of 40 start it and 3 are sent; at
-20, 27 and 4. Speech that starts lowers or pauses the reply for up to 1.2 s; text ends it.

Background voices, 8 sentences by 4 voices, with the sound of a room added:

| Level of the voice | Sent, least level -45 (today) | -40 | -35 |
|---|---|---|---|
| -55 dBFS and below | 0 of 24 | 0 | 0 |
| -50 | 6 of 8 | 0 | 0 |
| -45 | 8 of 8 | 5 | 0 |
| -40 | 8 of 8 | 8 | 6 |
| -35 | 8 of 8 | 8 | 8 |

"Go ahead and delete the old files." was sent from -50 dBFS by one voice and from -45 by
both. Near the limit the text gets worse, but it is still sent: "Borra los
archivos que ya no se usan." became "Yeah, no pay with that."

With the 8 dB asked for while the app speaks, the same sentences without the room were sent 0 of 8
at -45, 5 at -40 and 8 at -35. The README's test through real speakers agrees: with only
-45, the echo of the app's voice was sent in 4 of 10 replies. **Sound from other
apps on this Mac gets only that -45**: `over_playback` follows the app's own speaker.

After a genuine "Vale." at -28 dBFS, a background sentence got into the
message in 5 of 8 clips at -50 dBFS and 2 of 8 at -55, below what could start a turn. At
-60 one "Vale." was lost.

### What a stricter level costs

| Genuine speech at | Short replies sent, least level -45 | -40 | -35 | Sentences sent, -45 | -40 | -35 |
|---|---|---|---|---|---|---|
| -45 dBFS | 10 of 12 | 1 | 0 | 16 of 16 | 8 | 0 |
| -40 | 12 of 12 | 11 | 1 | 16 of 16 | 16 | 8 |
| -35 | 12 of 12 | 12 | 11 | 16 of 16 | 16 | 16 |
| -30 and up | 24 of 24 | 24 | 24 | 32 of 32 | 32 | 32 |

Sentences include 0.6 s pauses and endings that fade by 12 dB. The level works
only if the user is louder than the background, by some 5 to 10 dB, and the
right value depends on the microphone and the distance. A new fixed number
would move the problem from one user to another.

### What confidence would do

Mean token confidence of what was sent with today's level:

| | Lowest | Median | Highest |
|---|---|---|---|
| Noise, app quiet | 0.75 | 0.86 | 0.96 |
| Short replies | 0.67 | 0.94 | 0.97 |
| Background voices at -45 and up | 0.96 | 1.00 | 1.00 |
| Sentences by the user | 0.98 | 0.99 | 1.00 |

Dropping what is under 0.85 removes 5 of the 11 noises and 13 of the 59 short
replies, most of them "sí", and none of the background voices from -45 up.

## Causes, by how likely they are

| Cause | For these incidents | Why |
|---|---|---|
| Someone else's voice, or a device's, in the room | High | The only one tried that gives complete sentences, and it always does from -45 dBFS |
| Sound from another app on this Mac | Medium | It gets the lower limit and no comparison with what is playing. Not tested with real speakers |
| Echo of the app's own reply | Low to medium | None in 15 replies in the README's test, but short or badly recognized echoes pass `is_echo`. The message would resemble the reply |
| A turn left open | Low | Leaving the window pauses and keeps the open turn; on return, silence ends it and it is sent, however long after. The words would still have been heard before. Since #536 leaving the window no longer pauses |
| Noise alone | Low | Only interjections |

## Recommended fix

In this order. The first two are one change.

1. **Minimum voice level in Settings › Voice, with a live meter.** Show the
   microphone's level with the limit marked on it, so the user can speak normally, stay quiet,
   and put the limit in between. `Options::least_level` and `Session::level` already
   exist. Keep -45 as the default: raising it for everyone loses quiet users.
2. **Apply it to the whole turn.** Before recognition, also require the median level
   of the turn's voiced frames to reach the minimum. By their levels, that would stop the
   6 sentences sent at -50 dBFS, at the cost of the one short reply sent there. It has to
   be measured once written. It doesn't remove a background voice that follows the user's:
   for that, try ending the turn when the voice falls far below its own level, and check soft
   endings.
3. **Leave lone interjections in the composer** ("Mm-hmm", "Oh", "Yeah" and the like)
   instead of sending them, as is done when the agent is stopping. A genuine
   "yeah" is then one key away and noise never reaches the agent.
4. **Drop the open turn when the window is left**, or at least when the pause was long.
   Superseded by #536: the conversation goes on, so there is no such pause.
5. **Note numbers for each voice message, on this Mac only**: length, voiced time,
   median level, confidence, and whether the app was speaking. No audio or text. Without them the next incident
   will be as hard to explain as these two.

Not recommended: a confidence threshold, for the reasons above, or confirming every
message, which ends hands-free use. Recognizing the user's voice is the only real answer
to a loud voice nearby, but it needs another model and enrollment.

Until then: pause the conversation when others talk, or choose Voice Isolation in Control Center ›
Mic Mode, as Settings suggests. Its effect was not measured here.

## Regression tests for the fix

- `segment.rs` and `turns.rs`: a turn started by a few loud frames, with the rest below the
  minimum, is `NothingSaid`; one with a soft ending keeps its last words.
- `session_tests.rs`: with a raised minimum, a voice under it gives no `SpeechStarted`
  and no `Final`; the setting and `over_playback` add up.
- `voice/tests.rs`: a lone "Mm-hmm." joins the draft and leaves the reply playing; "Sí.",
  "No." and "Vale." are sent; an open turn is not sent after leaving the window and coming back.
- `false_turns`, by hand before and after, since it needs the 740 MB model: `far` and `noise`
  should fall, `short` and `speech` should not.

## Limits of this evidence

- The voices are macOS's and the noises and the room are computed. No person, real room or
  real microphone was recorded.
- Apple's voice processing is not in the path: it may reduce steady noise, or change levels.
- `playback` imitates what is left of an echo with a quieter voice; nothing was
  played through speakers.
- How loud the user or their surroundings are at their microphone is unknown, and so is
  what the two messages said.
- The samples are small: read the tables as where things start to fail, not as rates.
