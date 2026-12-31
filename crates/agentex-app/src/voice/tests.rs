//! The voice in the real window, with a microphone that hears what the test
//! says it hears and a voice that only takes note.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use agentex_voice_input::{Engine, Error, Microphone, Recognizer, Sink};
use agentex_voice_output::parts::{Output, Sound, Voice as Synth};
use gpui_kit::{AppContext as _, Modifiers, TestAppContext, VisualTestContext, point, px, size};
use tokio::sync::oneshot;

use super::{Heard, LEARNING, OrbLook, Parts, Silence, Talk, repeats};
use crate::draft::tests::Fixture;
use crate::{AgentEvent, AgentexApp, Decision, Item};

/// How many microphones are open.
#[derive(Clone, Default)]
struct Mic(Arc<AtomicUsize>);
type Arc<T> = std::sync::Arc<T>;

struct Open(Arc<AtomicUsize>);
impl Drop for Open {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
impl Microphone for Mic {
    fn authorize(&self, reply: Box<dyn FnOnce(Result<(), Error>) + Send>) {
        reply(Ok(()));
    }
    fn open(&self, sink: Sink) -> Result<Box<dyn std::any::Any + Send>, Error> {
        sink.push(vec![0.; 1280], agentex_voice_input::SAMPLE_RATE);
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Open(self.0.clone())))
    }
}

struct Deaf;
impl Recognizer for Deaf {
    fn transcribe(&mut self, _: &[f32]) -> Result<String, Error> {
        Ok(String::new())
    }
}
impl Engine for Deaf {
    fn check(&self) -> Result<(), Error> {
        Ok(())
    }
    fn load(&self) -> Result<Box<dyn Recognizer>, Error> {
        Ok(Box::new(Deaf))
    }
}

/// Notes what it is given to say, and makes a second of sound of it that
/// nobody plays: it speaks until it is stopped.
#[derive(Clone, Default)]
struct Reader(Arc<Mutex<Vec<String>>>);
impl Synth for Reader {
    fn speak(
        &mut self,
        text: &str,
        play: &mut dyn FnMut(&[f32]) -> bool,
    ) -> agentex_voice_output::Result<()> {
        self.0.lock().unwrap().push(text.into());
        play(&[0.1; 24_000]);
        Ok(())
    }
}
struct Nowhere;
impl Output for Nowhere {
    fn start(&mut self) -> agentex_voice_output::Result<()> {
        Ok(())
    }
    fn stop(&mut self) {}
}

struct Rig {
    t: Fixture,
    mic: Mic,
    reader: Reader,
    /// The language and voice of each speaker opened.
    opened: Opened,
}
type Opened = Arc<Mutex<Vec<(super::Language, super::VoiceName)>>>;

impl Rig {
    fn open(cx: &mut TestAppContext) -> (Self, &mut VisualTestContext) {
        let (t, cx) = Fixture::open(cx);
        let (mic, reader) = (Mic::default(), Reader::default());
        let (hears, says) = (mic.clone(), reader.clone());
        let opened = Opened::default();
        let opens = opened.clone();
        t.app.update(cx, |app, _| {
            app.voice.window_active = true;
            app.voice.parts = Parts {
                ready: Box::new(|_, _, _| true),
                input: Box::new(move |_| {
                    super::VoiceInput::with_parts(Arc::new(hears.clone()), Arc::new(Deaf))
                }),
                speaker: Box::new(move |_, language, voice| {
                    opens.lock().unwrap().push((language, voice));
                    let says = says.clone();
                    super::Speaker::with_parts(
                        language == super::Language::English,
                        move || Ok(Box::new(says.clone()) as Box<dyn Synth>),
                        |_: Arc<Sound>| Box::new(Nowhere),
                    )
                }),
            };
        });
        (
            Self {
                t,
                mic,
                reader,
                opened,
            },
            cx,
        )
    }

    /// Lets the voice threads catch up, until `done`.
    fn until(&self, what: &str, cx: &mut VisualTestContext, done: impl Fn(&AgentexApp) -> bool) {
        for _ in 0..400 {
            cx.run_until_parked();
            if self.t.app.read_with(cx, |app, _| done(app)) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("never happened: {what}");
    }

    /// Use a session on a runtime that never runs. Even a stray prompt
    /// cannot reach a provider.
    fn talk(&self, chat: &str, cx: &mut VisualTestContext) {
        self.t.go(chat, cx);
        self.t.app.update(cx, |app, _| {
            let conv = app.conv_mut();
            conv.unplug();
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let agent = agentex_core::Agent::new(conv.provider.clone(), conv.cwd.clone());
            conv.session = agentex_core::SessionHandle::spawn(rt.handle(), agent).0;
        });
        self.t
            .app
            .update_in(cx, |app, window, cx| app.toggle_talk(window, cx));
        self.until("listening", cx, listening);
    }

    fn run(&self, cx: &mut VisualTestContext) -> u64 {
        self.t
            .app
            .read_with(cx, |app, _| talk(app).mic.as_ref().unwrap().run)
    }

    fn hear_from(&self, run: u64, event: Heard, cx: &mut VisualTestContext) {
        self.t
            .app
            .update_in(cx, |app, window, cx| app.on_talk(run, event, window, cx));
    }

    fn hear(&self, event: Heard, cx: &mut VisualTestContext) {
        let run = self.run(cx);
        self.hear_from(run, event, cx);
    }

    fn agent(&self, ev: AgentEvent, cx: &mut VisualTestContext) {
        self.t.app.update(cx, |app, cx| {
            let token = app.conv().token;
            app.dispatch(token, ev, cx)
        });
    }

    fn dictated(&self, event: Heard, cx: &mut VisualTestContext) {
        self.t.app.update_in(cx, |app, window, cx| {
            let run = app.voice.dictation.as_ref().unwrap().run;
            app.on_dictation(run, event, window, cx)
        });
    }

    fn said(&self) -> String {
        self.reader.0.lock().unwrap().join(" ")
    }

    fn composer(&self, cx: &mut VisualTestContext) -> String {
        self.t.draw(cx);
        self.t.composer(cx).0
    }

    /// The voice in the middle of a reply that goes on.
    fn speaking(&self, cx: &mut VisualTestContext) {
        self.agent(AgentEvent::TurnStarted, cx);
        self.agent(delta("Estoy revisando todo el código. "), cx);
        self.until("speaking", cx, |app| talk(app).speaking());
    }
}

fn talk(app: &AgentexApp) -> &Talk {
    app.voice.talk.as_ref().expect("a conversation")
}

fn listening(app: &AgentexApp) -> bool {
    let mic = app.voice.talk.as_ref().and_then(|t| t.mic.as_ref());
    mic.is_some_and(|m| m.listening)
}

fn delta(text: &str) -> AgentEvent {
    AgentEvent::TextDelta(text.into())
}

fn partial(text: &str) -> Heard {
    Heard::Partial {
        turn: 1,
        text: text.into(),
    }
}

fn finally(text: &str) -> Heard {
    Heard::Final {
        turn: 1,
        text: text.into(),
    }
}

/// What the user said in a chat, if it is open or still in memory.
fn prompts(app: &AgentexApp, chat: &str) -> Vec<String> {
    let Some(conv) = app.conversation(chat) else {
        return Vec::new();
    };
    let sent = conv.items.iter().filter_map(|i| match i {
        Item::User { text, .. } => Some(text.to_string()),
        _ => None,
    });
    let queued = conv.pending_attachments.iter().filter_map(|(_, d)| {
        let content = d.content.as_ref()?;
        Some(content.text().to_string())
    });
    sent.chain(queued).collect()
}

#[gpui_kit::test]
fn what_is_said_is_sent_and_the_draft_stays(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    r.t.write("a medio escribir", cx);
    r.hear(Heard::SpeechStarted, cx);
    r.hear(partial("corre los"), cx);
    r.hear(finally("Corre los tests."), cx);
    r.t.app.read_with(cx, |app, _| {
        assert_eq!(prompts(app, &a), ["hello", "Corre los tests."]);
        assert!(app.conv().turn_active());
    });
    // While it works, it waits its turn like a typed message.
    r.hear(finally("Y el linter."), cx);
    r.t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().pending_attachments.len(), 1);
        assert_eq!(prompts(app, &a).last().unwrap(), "Y el linter.");
    });
    assert_eq!(r.composer(cx), "a medio escribir");
}

#[gpui_kit::test]
fn changing_to_a_worktree_discards_pending_speech(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    let run = r.run(cx);
    r.hear(partial("borra"), cx);
    r.t.app.update(cx, |app, cx| {
        app.set_worktree_mode(true, cx);
        app.sync_voice(cx);
        assert!(talk(app).mic.is_none());
        app.set_worktree_mode(false, cx);
        app.sync_voice(cx);
    });
    r.hear_from(run, finally("Borra la rama."), cx);
    r.t.app
        .read_with(cx, |app, _| assert_eq!(prompts(app, &a), ["hello"]));
}

#[gpui_kit::test]
fn words_never_reach_another_chat(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let (a, b) = (r.t.saved_chat(cx), r.t.saved_chat(cx));
    r.talk(&a, cx);
    assert_eq!(r.mic.0.load(Ordering::SeqCst), 1);
    let before = r.run(cx);
    r.hear(Heard::SpeechStarted, cx);
    r.hear(partial("borra la"), cx);

    // Opened from the list, with a turn still being recognized.
    r.t.go(&b, cx);
    r.t.app.read_with(cx, |app, _| {
        assert!(talk(app).mic.is_none() && talk(app).words.is_empty());
    });
    r.hear_from(before, finally("Borra la rama."), cx);
    r.until("the microphone is released", cx, |_| {
        r.mic.0.load(Ordering::SeqCst) == 0
    });
    r.t.app.read_with(cx, |app, _| {
        assert_eq!(prompts(app, &b), ["hello"]);
        assert!(!prompts(app, &a).iter().any(|p| p.contains("Borra")));
    });
    assert_eq!(r.composer(cx), "");

    // Back in its chat it listens again, but not to what was left behind.
    r.t.go(&a, cx);
    r.until("listening again", cx, listening);
    r.hear_from(before, finally("Borra la rama."), cx);
    r.t.app
        .read_with(cx, |app, _| assert_eq!(prompts(app, &a), ["hello"]));
    r.hear(finally("Hola otra vez."), cx);
    r.t.app.read_with(cx, |app, _| {
        assert_eq!(prompts(app, &a).last().unwrap(), "Hola otra vez.");
        assert_eq!(prompts(app, &b), Vec::<String>::new());
    });
}

#[gpui_kit::test]
fn a_reply_is_heard_only_from_its_chat(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let (a, b) = (r.t.saved_chat(cx), r.t.saved_chat(cx));
    r.talk(&a, cx);
    r.speaking(cx);
    r.t.go(&b, cx);
    // Held where it was, and the open chat's own reply isn't read.
    r.t.app.read_with(cx, |app, _| {
        assert!(!talk(app).speaking() && talk(app).loud.as_ref().unwrap().paused)
    });
    r.agent(AgentEvent::TurnStarted, cx);
    r.agent(delta("Esto es de otro chat. "), cx);
    r.agent(AgentEvent::TurnEnded, cx);
    r.t.go(&a, cx);
    r.until("the reply goes on", cx, |app| talk(app).speaking());
    assert_eq!(r.said(), "Estoy revisando todo el código.");
}

#[gpui_kit::test]
fn talking_over_a_reply_quiets_it_until_the_next_reply(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    r.speaking(cx);

    // A voice lowers hers; a noise gives it back.
    r.hear(Heard::SpeechStarted, cx);
    r.t.app.read_with(cx, |app, _| {
        assert!(talk(app).speaking() && talk(app).loud.as_ref().unwrap().ducked)
    });
    r.hear(Heard::NothingSaid { turn: 1 }, cx);
    r.t.app.read_with(cx, |app, _| {
        assert!(talk(app).speaking() && !talk(app).loud.as_ref().unwrap().ducked)
    });

    // Words stop it, and the agent goes on.
    r.hear(Heard::SpeechStarted, cx);
    r.hear(partial("espera"), cx);
    r.t.app.read_with(cx, |app, _| {
        assert!(!talk(app).speaking());
        assert!(app.conv().running && !app.conv().stopping);
    });
    r.agent(delta("Y ahora sigo con otra cosa. "), cx);
    r.hear(finally("Espera, primero el README."), cx);
    r.agent(
        AgentEvent::FollowupSent {
            reply_language: None,
            id: 0,
            text: "Espera, primero el README.".into(),
            guided: true,
        },
        cx,
    );
    r.agent(delta("Claro, empiezo por ahí. "), cx);
    r.until("the next reply", cx, |app| talk(app).speaking());
    assert_eq!(
        r.said(),
        "Estoy revisando todo el código. Claro, empiezo por ahí."
    );
}

#[gpui_kit::test]
fn the_voice_waits_for_the_user_to_finish(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    r.agent(AgentEvent::TurnStarted, cx);
    r.hear(Heard::SpeechStarted, cx);
    r.agent(delta("Ya casi termino con esto. "), cx);
    let held = |app: &AgentexApp| talk(app).loud.as_ref().unwrap().paused;
    r.t.app.read_with(cx, |app, _| assert!(held(app)));
    r.hear(Heard::NothingSaid { turn: 1 }, cx);
    r.t.app.read_with(cx, |app, _| assert!(!held(app)));
    r.until("the voice speaks", cx, |app| talk(app).speaking());
}

#[gpui_kit::test]
fn it_does_not_listen_while_the_canceller_learns(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    let muted = |app: &AgentexApp| talk(app).mic.as_ref().unwrap().muted;
    r.t.app.read_with(cx, |app, _| assert!(!muted(app)));
    r.speaking(cx);
    r.t.app.update(cx, |app, cx| {
        app.voice_passes(LEARNING / 2, cx);
        assert!(muted(app));
        app.voice_passes(LEARNING / 2, cx);
        assert!(!muted(app));
        // From then on, only a clear voice interrupts it.
        assert!(talk(app).mic.as_ref().unwrap().over_voice);
        // Leaving the window doesn't make it learn again.
        app.voice.window_active = false;
        app.sync_voice(cx);
        app.voice.window_active = true;
        app.sync_voice(cx);
        assert!(listening(app) && !muted(app));
        assert_eq!(talk(app).mic.as_ref().unwrap().learned, LEARNING);
        // Opening the microphone again does.
        app.toggle_talk_pause(cx);
        app.toggle_talk_pause(cx);
    });
    r.until("listening again", cx, |app| {
        listening(app) && talk(app).speaking() && muted(app)
    });
}

#[gpui_kit::test]
fn it_goes_on_behind_another_app(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    let run = r.run(cx);
    r.speaking(cx);
    r.hear(Heard::SpeechStarted, cx);
    r.t.app.update(cx, |app, cx| {
        app.voice.window_active = false;
        app.clock.visible = false;
        app.sync_voice(cx);
        // The same microphone, the reply, and what was being said.
        assert!(listening(app) && talk(app).hearing.is_some());
        assert!(talk(app).speaking() && !talk(app).loud.as_ref().unwrap().paused);
        assert_eq!(talk(app).look, OrbLook::Speaking);
    });
    r.hear(partial("corre los"), cx);
    r.t.app
        .read_with(cx, |app, _| assert!(!talk(app).speaking()));
    r.agent(AgentEvent::TurnEnded, cx);
    r.hear(finally("Corre los tests."), cx);
    r.t.app.read_with(cx, |app, _| {
        assert_eq!(prompts(app, &a), ["hello", "Corre los tests."])
    });
    r.agent(AgentEvent::TurnStarted, cx);
    r.agent(delta("Los tests pasan. "), cx);
    r.until("the reply is read", cx, |app| talk(app).speaking());
    assert!(r.said().ends_with("Los tests pasan."), "{}", r.said());
    assert_eq!(r.run(cx), run);
    assert_eq!(r.mic.0.load(Ordering::SeqCst), 1);
}

#[gpui_kit::test]
fn nothing_is_drawn_while_the_window_is_hidden(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    r.t.app.update(cx, |app, cx| {
        app.minimize_talk(true, cx);
        for visible in [false, true] {
            app.clock.visible = visible;
            app.sync_voice(cx);
            assert_eq!(talk(app).meter.read(cx).moving(), visible);
        }
    });
}

#[gpui_kit::test]
fn pausing_and_settings_retire_the_microphone(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    r.t.write("draft", cx);
    let settings = |cx: &mut VisualTestContext| {
        r.t.app.update_in(cx, |app, window, cx| {
            app.toggle_settings(window, cx);
            app.sync_voice(cx);
        })
    };
    let pause =
        |cx: &mut VisualTestContext| r.t.app.update(cx, |app, cx| app.toggle_talk_pause(cx));
    let released = |cx: &mut VisualTestContext| {
        r.until("the microphone is released", cx, |app| {
            talk(app).look == OrbLook::Paused && r.mic.0.load(Ordering::SeqCst) == 0
        })
    };
    let ways: [&dyn Fn(&mut VisualTestContext); 2] = [&pause, &settings];
    for leave_or_return in ways {
        let old = r.run(cx);
        r.hear(Heard::SpeechStarted, cx);
        r.hear(partial("stale"), cx);
        leave_or_return(cx);
        released(cx);
        r.hear_from(old, finally("stale"), cx);
        leave_or_return(cx);
        r.until("listening again", cx, listening);
        r.hear_from(old, finally("stale"), cx);
        assert_eq!(r.composer(cx), "draft");
        r.t.app.read_with(cx, |app, _| {
            assert!(talk(app).words.is_empty());
            assert_eq!(prompts(app, &a), ["hello"]);
        });
    }

    // The user's own pause outlasts Settings and the window.
    settings(cx);
    pause(cx);
    settings(cx);
    r.t.app.update(cx, |app, cx| {
        for active in [false, true] {
            app.voice.window_active = active;
            app.sync_voice(cx);
        }
    });
    released(cx);
    pause(cx);
    r.until("listening", cx, listening);
}

#[gpui_kit::test]
fn locking_the_mac_pauses_until_the_user_resumes(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let (a, b) = (r.t.saved_chat(cx), r.t.saved_chat(cx));
    r.talk(&a, cx);
    r.t.write("draft", cx);
    r.speaking(cx);
    let old = r.run(cx);
    r.hear(Heard::SpeechStarted, cx);
    let front = |on: bool, cx: &mut VisualTestContext| {
        r.t.app.update(cx, |app, cx| {
            app.voice.window_active = on;
            app.sync_voice(cx);
        })
    };
    let stays_paused = |cx: &mut VisualTestContext| {
        r.until("the microphone is released", cx, |app| {
            talk(app).look == OrbLook::Paused && r.mic.0.load(Ordering::SeqCst) == 0
        });
        r.t.app.read_with(cx, |app, _| {
            assert!(talk(app).mic.is_none() && talk(app).words.is_empty());
            assert!(!talk(app).speaking());
        });
    };
    front(false, cx);
    r.t.app.update(cx, |app, cx| app.lock_voice(cx));
    stays_paused(cx);
    r.hear_from(old, partial("stale"), cx);
    r.hear_from(old, finally("Mm-hmm."), cx);
    r.hear_from(old, finally("Borra la rama."), cx);

    // Unlocked, the window is in front again. A second lock isn't a toggle.
    front(true, cx);
    stays_paused(cx);
    r.t.app.update(cx, |app, cx| app.lock_voice(cx));
    stays_paused(cx);

    r.t.app.update(cx, |app, cx| app.toggle_talk_pause(cx));
    r.until("resumed by the user", cx, listening);
    r.hear_from(old, finally("Borra la rama."), cx);
    assert_eq!(r.composer(cx), "draft");
    r.t.app
        .read_with(cx, |app, _| assert_eq!(prompts(app, &a), ["hello"]));

    // Locked with another chat open, going back doesn't resume it either.
    r.t.go(&b, cx);
    r.t.app.update(cx, |app, cx| app.lock_voice(cx));
    r.t.go(&a, cx);
    stays_paused(cx);
}

#[gpui_kit::test]
fn locking_the_mac_finishes_a_dictation_without_sending(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.t.go(&a, cx);
    click(&r, "dictate", cx);
    r.dictated(partial("Keep this text"), cx);
    r.t.app.update(cx, |app, cx| app.lock_voice(cx));
    r.until("capture released", cx, |app| {
        app.voice.dictation.is_none() && r.mic.0.load(Ordering::SeqCst) == 0
    });
    assert_eq!(r.composer(cx), "Keep this text");
    r.t.app
        .read_with(cx, |app, _| assert_eq!(prompts(app, &a), ["hello"]));
}

#[gpui_kit::test]
fn a_permission_is_never_answered_by_voice(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    r.agent(AgentEvent::TurnStarted, cx);
    let (reply, mut answer) = oneshot::channel::<Decision>();
    r.agent(
        AgentEvent::PermissionRequest {
            tool: "bash".into(),
            summary: "rm -rf build".into(),
            diff: None,
            allow_always: false,
            project_rules: vec![],
            reply,
        },
        cx,
    );
    r.until("the voice says so", cx, |app| talk(app).speaking());
    assert!(r.said().contains("permiso"), "{}", r.said());
    // The permission card temporarily occupies the orb's space.
    cx.simulate_resize(size(px(720.), px(480.)));
    r.t.draw(cx);
    click(&r, "voice-capsule", cx);
    assert!(cx.debug_bounds("voice-capsule").is_some());
    cx.simulate_resize(size(px(900.), px(740.)));
    r.t.draw(cx);
    assert!(cx.debug_bounds("voice-orb").is_some());
    r.hear(finally("Sí, permitir."), cx);
    r.t.app.read_with(cx, |app, _| {
        assert_eq!(app.conv().pending.len(), 1);
        assert_eq!(prompts(app, &a).last().unwrap(), "Sí, permitir.");
    });
    assert!(answer.try_recv().is_err());
}

#[gpui_kit::test]
fn what_cannot_be_sent_joins_the_draft(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    r.t.write("Antes:", cx);
    r.t.app.update(cx, |app, _| app.conv_mut().stopping = true);
    r.hear(finally("revisa esto."), cx);
    assert_eq!(r.composer(cx), "Antes: revisa esto.");
    r.t.app.read_with(cx, |app, _| {
        assert_eq!(prompts(app, &a), ["hello"]);
        assert!(app.voice.note.is_some());
    });
}

#[gpui_kit::test]
fn code_stays_on_screen_and_a_tool_ends_a_sentence(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    r.agent(AgentEvent::TurnStarted, cx);
    r.agent(delta("Cambio esto:\n```rust\nlet secreto"), cx);
    r.agent(delta(" = 1;\n```\nY corro los tests"), cx);
    r.agent(
        AgentEvent::ToolCall {
            id: "1".into(),
            name: "bash".into(),
            summary: String::new(),
            input: Default::default(),
            diff: None,
        },
        cx,
    );
    r.until("all said", cx, |_| r.said().contains("corro"));
    assert!(!r.said().contains("secreto"), "{}", r.said());
}

#[gpui_kit::test]
fn a_fork_leaves_the_voice_behind(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    r.t.app.update(cx, |app, cx| {
        // The id changes under the same conversation.
        app.conv_mut().session_id = "otro".into();
        app.sync_voice(cx);
        assert!(talk(app).mic.is_none());
    });
}

#[gpui_kit::test]
fn dictation_writes_at_the_cursor_and_stays_editable(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let (a, b) = (r.t.saved_chat(cx), r.t.saved_chat(cx));
    r.t.go(&a, cx);
    r.t.write("Primero y al final esto", cx);
    r.t.app.update_in(cx, |app, window, cx| {
        app.input.update(cx, |s, cx| s.set_selected_range(7..7, cx));
        app.start_dictation(window, cx);
    });
    r.dictated(partial("corre"), cx);
    assert_eq!(r.composer(cx), "Primero corre y al final esto");
    r.dictated(partial("corré los tests"), cx);
    assert_eq!(r.composer(cx), "Primero corré los tests y al final esto");

    // Typing before the words moves them; typing in them makes them the
    // user's.
    let edit = |at: std::ops::Range<usize>, text: &'static str, cx: &mut VisualTestContext| {
        r.t.app.update_in(cx, |app, window, cx| {
            app.input.update(cx, |s, cx| {
                s.set_selected_range(at, cx);
                s.replace(text, window, cx);
            })
        })
    };
    edit(0..0, "1. ", cx);
    r.dictated(partial("corré los tests ya"), cx);
    assert_eq!(
        r.composer(cx),
        "1. Primero corré los tests ya y al final esto"
    );
    edit(11..17, "pasá", cx);
    r.dictated(finally("Corré los tests ya."), cx);
    let mine = "1. Primero pasá los tests ya y al final esto";
    assert_eq!(r.composer(cx), mine);

    // Another chat ends it. What was written stays where it was written.
    r.t.go(&b, cx);
    r.t.app
        .read_with(cx, |app, _| assert!(app.voice.dictation.is_none()));
    assert_eq!(r.composer(cx), "");
    r.t.go(&a, cx);
    assert_eq!(r.composer(cx), mine);
}

#[gpui_kit::test]
fn retracting_or_deleting_a_partial_keeps_the_draft(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.t.go(&a, cx);
    r.t.write("hola ", cx);
    r.t.app.update_in(cx, |app, window, cx| {
        app.input.update(cx, |s, cx| s.set_selected_range(0..5, cx));
        app.start_dictation(window, cx);
    });
    r.dictated(partial("hola"), cx);
    assert_eq!(r.composer(cx), "hola hola");
    r.dictated(Heard::NothingSaid { turn: 1 }, cx);
    assert_eq!(r.composer(cx), "hola ");
    r.dictated(partial("hola"), cx);
    r.t.write("hola ", cx);
    r.dictated(finally("Hola mundo."), cx);
    assert_eq!(r.composer(cx), "hola ");
}

#[gpui_kit::test]
fn enter_waits_for_the_last_words(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.t.go(&a, cx);
    r.t.app.update_in(cx, |app, window, cx| {
        app.start_dictation(window, cx);
        let run = app.voice.dictation.as_ref().unwrap().run;
        app.on_dictation(run, partial("corre los"), window, cx);
        app.submit(window, cx);
        assert_eq!(prompts(app, &a), ["hello"]);
        app.on_dictation(run, finally("Corre los tests."), window, cx);
        app.on_dictation(run, Heard::Finished, window, cx);
        assert_eq!(prompts(app, &a), ["hello", "Corre los tests."]);
    });
    assert_eq!(r.composer(cx), "");
}

#[gpui_kit::test]
fn a_conversation_joined_midway_waits_for_the_next_step(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.t.go(&a, cx);
    r.agent(AgentEvent::TurnStarted, cx);
    r.agent(delta("```\nesto es código"), cx);
    r.talk(&a, cx);
    r.t.app.read_with(cx, |app, _| {
        assert!(talk(app).reply.silence == Some(Silence::Joined))
    });
    r.agent(delta(" que ya venía y no se debe decir. "), cx);
    r.agent(
        AgentEvent::ToolCall {
            id: "1".into(),
            name: "read".into(),
            summary: String::new(),
            input: Default::default(),
            diff: None,
        },
        cx,
    );
    r.agent(delta("Encontré el error que buscaba. "), cx);
    r.until("the voice speaks", cx, |app| talk(app).speaking());
    assert_eq!(r.said(), "Encontré el error que buscaba.");
}

#[gpui_kit::test]
fn the_orb_keeps_its_place_at_any_width(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    for (width, height) in [(720., 480.), (900., 700.), (1400., 900.)] {
        cx.simulate_resize(size(px(width), px(height)));
        r.t.draw(cx);
        let orb = cx.debug_bounds("voice-orb").expect("the orb");
        let base = cx.debug_bounds("composer-base").expect("the composer");
        assert_eq!(orb.size.height, px(94.), "{width}");
        assert!(orb.bottom() <= base.top(), "{width}");
        assert!((orb.center().x - base.center().x).abs() < px(1.), "{width}");
        // Its controls show only with the mouse over it.
        cx.simulate_mouse_move(point(px(1.), px(1.)), None, Modifiers::default());
        r.t.draw(cx);
        assert!(cx.debug_bounds("voice-close").is_none(), "{width}");
        cx.simulate_mouse_move(orb.center(), None, Modifiers::default());
        r.t.draw(cx);
        let close = cx.debug_bounds("voice-close").expect("its controls");
        assert!(close.right() <= base.right(), "{width}");
        // Words don't move it.
        r.hear(partial(&"palabra ".repeat(60)), cx);
        r.t.draw(cx);
        assert_eq!(cx.debug_bounds("voice-orb"), Some(orb), "{width}");
        r.hear(Heard::NothingSaid { turn: 1 }, cx);
    }
    r.t.app.update(cx, |app, cx| app.minimize_talk(true, cx));
    r.t.draw(cx);
    assert!(cx.debug_bounds("voice-orb").is_none());
    r.t.app.read_with(cx, |app, _| assert!(listening(app)));
}

#[test]
fn only_long_repetitions_count_as_echo() {
    let said = "Terminé de revisar el módulo de autenticación y encontré dos errores.";
    assert!(repeats("revisar el modulo de autenticación", said));
    assert!(repeats(
        "Terminé de revisar un módulo de autenticación.",
        said
    ));
    assert!(!repeats("dos errores", said));
    assert!(!repeats("revisa el otro módulo y corre los tests", said));
    assert!(!repeats(
        "no toques autenticación, encontré otra cosa",
        said
    ));
}

#[gpui_kit::test]
fn spoken_turns_switch_voices_and_notices_in_the_same_chat(cx: &mut TestAppContext) {
    use super::{
        Language::{English, Spanish},
        Mode,
    };
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    let run = r.run(cx);
    r.hear(finally("Revisa el build de hoy."), cx);
    r.speaking(cx);
    r.hear(Heard::SpeechStarted, cx);
    r.hear(finally("Wait, please show me the code first."), cx);
    r.t.app.read_with(cx, |app, _| {
        assert_eq!(talk(app).language, English);
        assert!(!talk(app).speaking());
    });
    r.agent(
        AgentEvent::FollowupSent {
            reply_language: None,
            id: 0,
            text: "Wait, please show me the code first.".into(),
            guided: true,
        },
        cx,
    );
    r.agent(delta("```rust\nfn main() {}\n```\n"), cx);
    r.agent(AgentEvent::Error("failure".into()), cx);
    r.until("English notices", cx, |app| {
        talk(app).reply.text.contains("Something went wrong")
    });
    r.t.app.read_with(cx, |app, _| {
        assert!(talk(app).reply.text.contains("on screen"))
    });
    r.hear(finally("Ahora dime por qué falla el login."), cx);
    assert_eq!(r.run(cx), run);
    r.t.app
        .read_with(cx, |app, _| assert_eq!(talk(app).language, Spanish));
    for (mode, text, expected) in [
        (Mode::English, "Revisa el código.", English),
        (Mode::Spanish, "Please check the code.", Spanish),
    ] {
        r.t.app.update(cx, |app, cx| {
            app.set_voice(
                agentex_core::config::Voice {
                    language: mode,
                    ..Default::default()
                },
                cx,
            )
        });
        r.until("listening", cx, listening);
        r.hear(finally(text), cx);
        r.t.app.read_with(cx, |app, _| {
            assert_eq!(talk(app).language, expected);
            assert_eq!(prompts(app, &a).last().unwrap(), text);
        });
    }
}

#[gpui_kit::test]
fn english_notices_and_original_spanish_dictation(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.t.app.update(cx, |app, _| {
        app.config.voice.language = super::Mode::English
    });
    r.talk(&a, cx);
    r.t.app.update_in(cx, |app, window, cx| {
        let token = app.conv().token;
        app.voice_event(
            token,
            &AgentEvent::Question {
                id: "test".into(),
                questions: vec![],
                reply: oneshot::channel().0,
            },
            cx,
        );
        app.voice_event(
            token,
            &AgentEvent::PermissionRequest {
                tool: "bash".into(),
                summary: "test".into(),
                diff: None,
                allow_always: false,
                project_rules: vec![],
                reply: oneshot::channel().0,
            },
            cx,
        );
        let spoken = &talk(app).reply.text;
        assert!(spoken.contains("question") && spoken.contains("permission"));
        app.end_talk(cx);
        app.start_dictation(window, cx);
    });
    r.dictated(finally("Revisa el código."), cx);
    assert_eq!(r.composer(cx), "Revisa el código.");
}

#[gpui_kit::test]
fn references_are_heard_digit_by_digit_and_shown_as_written(cx: &mut TestAppContext) {
    let written = "[PR #525](https://github.com/o/r/pull/525) v0.9.0\n\n\
        #536, #537, #538\n\n```\n#999 0x00\n```\n\n**#531**";
    for (mode, heard) in [
        (
            super::Mode::English,
            "PR number five two five version zero point nine point zero. \
             Number five three six, number five three seven, number five three eight. \
             You can see it on screen. Number five three one.",
        ),
        (
            super::Mode::Spanish,
            "Pe erre número cinco dos cinco uve cero punto nueve punto cero. \
             Número cinco tres seis, número cinco tres siete, número cinco tres ocho. \
             Te lo dejo en pantalla. Número cinco tres uno.",
        ),
    ] {
        let (r, cx) = Rig::open(cx);
        let a = r.t.saved_chat(cx);
        r.t.app
            .update(cx, |app, _| app.config.voice.language = mode);
        r.talk(&a, cx);
        r.agent(AgentEvent::TurnStarted, cx);
        for piece in written.as_bytes().chunks(3) {
            r.agent(delta(std::str::from_utf8(piece).unwrap()), cx);
        }
        r.agent(AgentEvent::TurnEnded, cx);
        r.until("said", cx, |_| r.said().len() >= heard.len());
        assert_eq!(r.said(), heard);
        r.t.app.read_with(cx, |app, _| {
            let shown = app.conv().items.iter().rev().find_map(|i| match i {
                Item::Assistant { text, .. } => Some(text.as_str()),
                _ => None,
            });
            assert_eq!(shown, Some(written));
        });
    }
}

#[gpui_kit::test]
fn queued_replies_keep_their_language_and_a_missing_voice_stops_capture(cx: &mut TestAppContext) {
    use super::{
        Language::{English, Spanish},
        Mode, Which,
    };
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    r.speaking(cx);
    r.hear(finally("Please check the server."), cx);
    r.hear(finally("Ahora revisa los permisos."), cx);
    for (id, language) in [(1, English), (2, Spanish)] {
        r.agent(
            AgentEvent::FollowupSent {
                id,
                text: "queued".into(),
                guided: false,
                reply_language: Some(language),
            },
            cx,
        );
        r.t.app.read_with(cx, |app, _| {
            assert_eq!(talk(app).language, language);
            assert_eq!(talk(app).last_input, Spanish);
            assert!(talk(app).loud.is_some());
        });
    }
    r.t.app.update(cx, |app, cx| {
        app.voice.parts.ready = Box::new(|_, which, _| which != Which::English);
        app.set_voice(
            agentex_core::config::Voice {
                language: Mode::Spanish,
                ..Default::default()
            },
            cx,
        );
        assert!(app.voice.talk.is_some());
        app.set_voice(Default::default(), cx);
        assert!(app.voice.talk.is_none());
        assert!(app.models_ready(false, Default::default(), cx));
    });
}

fn click(r: &Rig, selector: &'static str, cx: &mut VisualTestContext) {
    r.t.draw(cx);
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(bounds.center(), Modifiers::none());
    r.t.draw(cx);
}

#[gpui_kit::test]
fn mouse_dictation_stops_without_sending_and_cancel_restores_the_draft(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.t.go(&a, cx);
    r.t.app.update(cx, |app, _| {
        app.sidebar_width = px(crate::style::SIDEBAR_MAX)
    });
    cx.simulate_resize(size(px(720.), px(480.)));
    r.t.write("Mi borrador", cx);
    r.t.app.update(cx, |app, cx| {
        app.input.update(cx, |s, cx| s.set_selected_range(0..2, cx))
    });
    click(&r, "dictate", cx);
    r.dictated(partial("nuevo"), cx);
    assert_eq!(r.composer(cx), "Mi nuevo borrador");
    let base = cx.debug_bounds("composer-base").unwrap();
    let stop = cx.debug_bounds("dictation-stop").unwrap();
    let cancel = cx.debug_bounds("dictation-cancel").unwrap();
    assert!(
        stop.left() >= base.left()
            && stop.right() <= cancel.left()
            && cancel.right() <= base.right()
    );
    click(&r, "dictation-cancel", cx);
    assert_eq!(r.composer(cx), "Mi borrador");
    r.t.app.read_with(cx, |app, cx| {
        assert_eq!(app.input.read(cx).selected_range(), 0..2)
    });
    click(&r, "dictate", cx);
    r.dictated(partial("primer"), cx);
    r.dictated(Heard::SpeechEnded, cx);
    r.dictated(partial("primer y segundo"), cx);
    click(&r, "dictation-stop", cx);
    r.until("dictation finished", cx, |app| {
        app.voice.dictation.is_none()
    });
    assert_eq!(r.composer(cx), "Mi primer y segundo borrador");
    r.t.app
        .read_with(cx, |app, _| assert_eq!(prompts(app, &a), ["hello"]));
}

#[gpui_kit::test]
fn leaving_the_window_finishes_mouse_dictation_without_sending(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.t.go(&a, cx);
    click(&r, "dictate", cx);
    r.dictated(partial("Keep this text"), cx);
    r.t.app.update(cx, |app, cx| {
        app.voice.window_active = false;
        app.sync_voice(cx)
    });
    r.until("capture released", cx, |app| {
        app.voice.dictation.is_none() && r.mic.0.load(Ordering::SeqCst) == 0
    });
    assert_eq!(r.composer(cx), "Keep this text");
    r.t.app
        .read_with(cx, |app, _| assert_eq!(prompts(app, &a), ["hello"]));
}

#[gpui_kit::test]
fn minimized_meter_tracks_the_conversation_and_expands_on_click(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    r.t.app.update(cx, |app, _| {
        app.sidebar_width = px(crate::style::SIDEBAR_MAX)
    });
    cx.simulate_resize(size(px(720.), px(480.)));
    r.t.app.update(cx, |app, cx| app.minimize_talk(true, cx));
    r.t.draw(cx);
    let base = cx.debug_bounds("composer-base").unwrap();
    let capsule = cx.debug_bounds("voice-capsule").unwrap();
    assert!(
        capsule.left() >= base.left()
            && capsule.right() <= base.right()
            && capsule.size.width > px(80.)
    );
    let check = |look, animated, cx: &mut VisualTestContext| {
        r.t.app.read_with(cx, |app, cx| {
            assert_eq!(talk(app).look, look);
            assert_eq!(talk(app).meter.read(cx).moving(), animated);
        });
    };
    check(OrbLook::Listening, true, cx);
    r.agent(AgentEvent::TurnStarted, cx);
    check(OrbLook::Working, true, cx);
    r.agent(delta("Estoy revisando todo el código. "), cx);
    r.until("speaking", cx, |app| talk(app).look == OrbLook::Speaking);
    check(OrbLook::Speaking, true, cx);
    r.t.app.update(cx, |app, cx| app.toggle_talk_pause(cx));
    check(OrbLook::Paused, false, cx);
    click(&r, "voice-capsule", cx);
    assert!(cx.debug_bounds("voice-orb").is_some());
    assert!(cx.debug_bounds("voice-capsule").is_none());
}

#[gpui_kit::test]
fn recovering_another_draft_detaches_the_previous_recording(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.t.go(&a, cx);
    click(&r, "dictate", cx);
    r.dictated(partial("in progress"), cx);
    r.t.app.update_in(cx, |app, window, cx| {
        let run = app.voice.dictation.as_ref().unwrap().run;
        app.conv_mut()
            .recovered
            .push(crate::draft::Draft::background(
                Some("recovered".into()),
                vec![],
            ));
        app.recover_prompt(0, cx);
        app.on_dictation(run, finally("late"), window, cx);
        app.discard_dictation(window, cx);
        assert!(app.voice.dictation.is_none());
    });
    assert_eq!(r.composer(cx), "recovered");
}

#[gpui_kit::test]
fn voice_acknowledgments_are_only_in_about(cx: &mut TestAppContext) {
    use crate::settings::Section;
    let (r, cx) = Rig::open(cx);
    r.t.app.update(cx, |app, _| {
        app.voice.parts.ready = Box::new(|_, _, _| false)
    });
    click(&r, "dictate", cx);
    let section = |cx: &mut VisualTestContext| {
        r.t.app.read_with(cx, |app, cx| {
            app.settings.as_ref().unwrap().read(cx).section
        })
    };
    assert_eq!(section(cx), Section::Voice);
    assert!(cx.debug_bounds("voice-sensitivity").is_some());
    r.t.app.update(cx, |app, cx| {
        app.settings.as_ref().unwrap().update(cx, |view, _| {
            let mic = r.mic.clone();
            view.start_meter =
                Box::new(move || agentex_voice_input::meter::Meter::start(mic.clone()));
        })
    });
    assert!(cx.debug_bounds("level-meter").is_none());
    click(&r, "test-microphone", cx);
    r.until("explicit microphone test", cx, |_| {
        r.mic.0.load(Ordering::SeqCst) == 1
    });
    for _ in 0..100 {
        r.t.draw(cx);
        if cx.debug_bounds("level-meter").is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(cx.debug_bounds("level-meter").is_some());
    assert!(cx.debug_bounds("voice-credits").is_none());
    click(&r, "settings-about", cx);
    r.until("test stops outside Voice", cx, |_| {
        r.mic.0.load(Ordering::SeqCst) == 0
    });
    assert_eq!(section(cx), Section::About);
    click(&r, "voice-credits", cx);
    assert_eq!(section(cx), Section::Acknowledgments);
}

#[gpui_kit::test]
fn fillers_preserve_playback_and_clear_answers_are_hands_free(cx: &mut TestAppContext) {
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.talk(&a, cx);
    r.t.write("draft", cx);
    r.speaking(cx);
    r.hear(Heard::SpeechStarted, cx);
    r.hear(partial("Mm-hmm"), cx);
    r.hear(finally("Mm-hmm."), cx);
    r.t.app.read_with(cx, |app, _| {
        assert!(talk(app).speaking());
        assert_eq!(prompts(app, &a), ["hello"]);
    });
    for answer in ["Yes.", "No.", "Sí.", "Vale."] {
        r.hear(finally(answer), cx);
        r.t.app.read_with(cx, |app, _| {
            assert_eq!(prompts(app, &a).last().unwrap(), answer)
        });
    }
    assert_eq!(r.composer(cx), "draft Mm-hmm.");
}

#[gpui_kit::test]
fn a_new_voice_reads_from_the_next_reply(cx: &mut TestAppContext) {
    use super::{
        Language::{English, Spanish},
        VoiceName::{Default as Native, George},
    };
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    let choose = |name, cx: &mut VisualTestContext| {
        r.t.app.update(cx, |app, cx| {
            let voice = agentex_core::config::Voice {
                name,
                ..app.config.voice.clone()
            };
            app.set_voice(voice, cx);
        });
        r.until("still listening", cx, listening);
    };
    let opened = || r.opened.lock().unwrap().clone();
    r.talk(&a, cx);
    r.speaking(cx);

    // The reply being read keeps its voice to the end.
    choose(George, cx);
    r.agent(delta("Queda una cosa. "), cx);
    r.t.app.read_with(cx, |app, _| {
        assert_eq!(talk(app).voice, Native);
        assert!(talk(app).speaking());
    });
    assert_eq!(opened(), [(Spanish, Native)]);
    r.agent(AgentEvent::TurnEnded, cx);
    // Its last words are heard until the next one has something to say.
    r.agent(AgentEvent::TurnStarted, cx);
    r.t.app
        .read_with(cx, |app, _| assert!(talk(app).speaking()));
    assert_eq!(opened(), [(Spanish, Native)]);
    r.agent(delta("Ya está todo listo. "), cx);
    r.until("the new voice speaks", cx, |app| talk(app).speaking());
    assert_eq!(opened(), [(Spanish, Native), (Spanish, George)]);

    // The other language is read by the same man.
    r.hear(finally("Please check the server."), cx);
    assert_eq!(opened().last(), Some(&(English, George)));

    // A voice that isn't here yet leaves the conversation as it is, and takes
    // over once it is downloaded.
    r.t.app.update(cx, |app, _| {
        app.voice.parts.ready = Box::new(|_, _, voice| voice == George);
    });
    choose(Native, cx);
    let before = opened().len();
    r.agent(AgentEvent::TurnStarted, cx);
    r.t.app
        .read_with(cx, |app, _| assert_eq!(talk(app).voice, George));
    assert_eq!(opened().len(), before);
    r.t.app.update(cx, |app, _| {
        app.voice.parts.ready = Box::new(|_, _, _| true);
    });
    r.agent(AgentEvent::TurnStarted, cx);
    assert_eq!(opened().last(), Some(&(English, Native)));
    r.t.app
        .read_with(cx, |app, _| assert_eq!(talk(app).voice, Native));
}

#[gpui_kit::test]
fn the_chosen_voice_takes_over_when_the_one_in_use_cannot_read(cx: &mut TestAppContext) {
    use super::VoiceName::{Default as Native, George};
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.t.app.update(cx, |app, _| {
        app.voice.parts.ready =
            Box::new(|_, which, voice| which == super::Which::Hearing || voice == Native);
        app.config.voice.name = George;
        app.config.voice.speak = false;
    });
    r.talk(&a, cx);
    r.t.app.update(cx, |app, cx| {
        assert_eq!(talk(app).voice, George);
        app.set_voice(Default::default(), cx);
        assert_eq!(talk(app).voice, Native);
        assert!(talk(app).loud.is_some());
    });
}

#[gpui_kit::test]
fn a_conversation_needs_the_chosen_voice_to_begin(cx: &mut TestAppContext) {
    use super::VoiceName::{Default as Native, George};
    let (r, cx) = Rig::open(cx);
    let a = r.t.saved_chat(cx);
    r.t.go(&a, cx);
    r.t.app.update_in(cx, |app, window, cx| {
        app.voice.parts.ready = Box::new(|_, _, voice| voice == Native);
        app.config.voice.name = George;
        app.toggle_talk(window, cx);
        assert!(app.voice.talk.is_none());
        let settings = app.settings.as_ref().expect("the download").read(cx);
        assert_eq!(settings.section, crate::settings::Section::Voice);
    });
}

#[gpui_kit::test]
fn an_installed_language_only_lacks_the_new_voice(cx: &mut TestAppContext) {
    use super::{
        ModelState, Models,
        VoiceName::{Default as Native, George},
        Which,
    };
    let data = std::env::temp_dir().join(format!("agentex-george-{}", std::process::id()));
    let put = |file: &str, size| {
        let path = data.join("voice/pocket-tts-es").join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::File::create(path).unwrap().set_len(size).unwrap();
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let models = Models::new(rt.handle().clone(), &data);
    let missing = |total| ModelState::Missing { kept: 0, total };
    let whole = models.bytes(Which::Speech, George);
    assert_eq!(models.state(Which::Speech, George), missing(whole));

    put("model.safetensors", 219_029_196);
    put("tokenizer.json", 246_610);
    put("lola.safetensors", 5_457_720);
    assert!(models.ready(Which::Speech, Native));
    assert_eq!(models.state(Which::Speech, George), missing(5_900_088));
    // Each language has its own.
    put("george.safetensors", 5_900_088);
    assert!(models.ready(Which::Speech, George) && models.ready(Which::Speech, Native));
    assert!(!models.ready(Which::English, George));

    // While a voice is downloaded, the one already here can be used.
    std::fs::remove_file(data.join("voice/pocket-tts-es/george.safetensors")).unwrap();
    let models = cx.new(|_| models);
    models.update(cx, |models, cx| {
        // The runtime never runs: nothing is fetched.
        models.download(Which::Speech, George, cx);
        assert!(matches!(
            models.state(Which::Speech, George),
            ModelState::Downloading {
                total: 5_900_088,
                ..
            }
        ));
        assert!(models.ready(Which::Speech, Native));
        assert!(!models.ready(Which::Speech, George));
        models.cancel(Which::Speech, cx);
    });
    std::fs::remove_dir_all(data).unwrap();
}
