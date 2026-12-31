//! Talking to a chat: click to dictate into the composer, or a hands-free
//! conversation where what is said is sent and the replies are read aloud.
//!
//! Both belong to one chat from the start. A conversation goes with its
//! session id: opening another chat takes the microphone away from it at once,
//! and what was being said is dropped, never delivered elsewhere. A dictation
//! goes with its draft. [`AgentexApp::sync_voice`] is where all of that is
//! decided, from the app's state as it is; everything that changes that state
//! ends up calling it.
//!
//! A conversation goes on while another app is in front, or the window is
//! hidden: the user works elsewhere and keeps talking. A dictation doesn't,
//! since it writes in a composer they left. Locking the Mac pauses the
//! conversation until the user resumes it: nobody else should talk to the agent.
//!
//! Through speakers, the microphone hears the replies too. Apple's echo canceller
//! takes them out, but only after hearing them for a few seconds each time the
//! microphone opens ([`LEARNING`]); until then the app doesn't listen while
//! the voice speaks.

mod awake;
mod language;
mod lock;
use agentex_core::{
    agent::ReplyLanguage as Language,
    config::{VoiceLanguage as Mode, VoiceName},
};
mod meter;
use awake::Awake;
use meter::Meter;
mod models;
mod orb;
mod prose;
#[cfg(test)]
mod tests;
mod view;

use std::ops::Range;
use std::time::{Duration, Instant};

use agentex_voice_input::{
    EchoCancellingMicrophone, Event as Heard, Options, Session as Listening, State as MicState,
    VoiceInput,
};
use agentex_voice_output::{Event as Said, Speaker, State as SpeakerState, Turn};
use futures::StreamExt as _;

use super::*;
use draft::DraftKey;
pub(crate) use models::{Models, State as ModelState, Which};
use orb::{Look as OrbLook, Orb};
use prose::Prose;

/// How long the echo canceller has to hear the voice, each time the microphone
/// opens, before what it lets through can be trusted.
const LEARNING: Duration = Duration::from_secs(3);
/// The voice is still in the room, and in the sound output's buffer, for this
/// long after the last of it.
const TAIL: Duration = Duration::from_millis(300);
/// A voice without words after this long is a noise: the reply goes on.
const WORDLESS: Duration = Duration::from_millis(1200);
/// How often what the voice and the microphone are doing is looked at.
const BEAT: Duration = Duration::from_millis(50);
/// Without use for this long, the recognizer's memory is freed.
const REST: Duration = Duration::from_secs(120);

/// The spoken notices, in Spanish.
const NEEDS_PERMISSION: &str = "\nNecesito tu permiso para seguir. Está en pantalla.\n";
const HAS_QUESTION: &str = "\nTengo una pregunta. Está en pantalla.\n";
const HAD_ERROR: &str = "\nHubo un error. Está en pantalla.\n";

/// Where the microphone, the recognizer and the voice come from: the real
/// ones, or a test's.
struct Parts {
    ready: Ready,
    input: Box<dyn Fn(&Models) -> VoiceInput>,
    speaker: OpenSpeaker,
}

type Ready = Box<dyn Fn(&Models, Which, VoiceName) -> bool>;
type OpenSpeaker =
    Box<dyn Fn(&Models, Language, VoiceName) -> (Speaker, agentex_voice_output::Events)>;

impl Default for Parts {
    fn default() -> Self {
        Self {
            ready: Box::new(|models, which, voice| models.ready(which, voice)),
            input: Box::new(|models| {
                VoiceInput::with_parts(
                    Arc::new(EchoCancellingMicrophone),
                    Arc::new(models.hearing.clone()),
                )
            }),
            speaker: Box::new(|models, language, voice| {
                let which = match language {
                    Language::English => Which::English,
                    Language::Spanish => Which::Speech,
                };
                Speaker::new(models.reader(which, voice).expect("a model that reads"))
            }),
        }
    }
}

pub(crate) struct Voice {
    pub(crate) models: Entity<Models>,
    parts: Parts,
    window: AnyWindowHandle,
    /// Only a dictation depends on it.
    pub(crate) window_active: bool,
    input: Option<VoiceInput>,
    talk: Option<Talk>,
    dictation: Option<Dictation>,
    /// Something to tell over the composer, and in which chat.
    note: Option<(String, SharedString)>,
    /// Tells the events of one use of the microphone from another's.
    run: u64,
    /// Frees the recognizer after a while.
    rest: Option<Task<()>>,
    /// Pauses the conversation when the Mac is locked.
    _lock: Option<Task<()>>,
}

/// A hands-free conversation with one chat.
struct Talk {
    meter: Entity<Meter>,
    /// The language of the reply being played.
    language: Language,
    /// Who reads it. Another chosen in Settings waits for the next reply, and
    /// for its files: meanwhile this one goes on.
    voice: VoiceName,
    /// An ambiguous utterance follows the most recent input, even if queued.
    last_input: Language,
    /// The session id of the chat it belongs to.
    chat: String,
    /// None while another chat is open.
    mic: Option<Mic>,
    /// None when replies aren't read aloud.
    loud: Option<Loud>,
    paused: bool,
    minimized: bool,
    tight: bool,
    error: Option<SharedString>,
    /// What the user is saying.
    words: SharedString,
    /// The user's voice is being heard, since when and over what.
    hearing: Option<Hearing>,
    reply: Reply,
    orb: Entity<Orb>,
    /// What was last shown.
    look: OrbLook,
    _beat: Task<()>,
}

/// One use of the microphone.
struct Mic {
    run: u64,
    session: Listening,
    listening: bool,
    muted: bool,
    /// Whether it was told that the voice can be heard.
    over_voice: bool,
    /// How much of the voice it has heard since it was last turned on.
    learned: Duration,
    /// The beat stays on time while the window is hidden.
    _awake: Awake,
    _events: Task<()>,
}

struct Loud {
    speaker: Speaker,
    /// What it was last told.
    paused: bool,
    ducked: bool,
    /// When the voice was last heard.
    heard: Option<Instant>,
    _events: Task<()>,
}

struct Hearing {
    since: Instant,
    /// The voice was speaking at some point of it.
    over: bool,
    /// It was, when this began: it goes on in a low voice, instead of waiting.
    ducks: bool,
}

/// The agent's reply, on its way to be said.
#[derive(Default)]
struct Reply {
    prose: Prose,
    turn: Option<Turn>,
    /// All that was given to be said of it.
    text: String,
    silence: Option<Silence>,
}

/// Why the rest of a reply isn't said.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Silence {
    /// The conversation began in the middle of it: from its next step on.
    Joined,
    /// The user spoke over it: from the reply to that on.
    Interrupted,
}

/// A click starts dictation, or the keyboard shortcut can be held.
struct Dictation {
    run: u64,
    /// The draft it writes in.
    key: DraftKey,
    original: gpui_kit::component::input::InputContent,
    selection: Range<usize>,
    attachments: Vec<Attached>,
    meter: Entity<Meter>,
    held: bool,
    /// None for the moment it takes to start.
    session: Option<Listening>,
    /// What it put in the composer, and where.
    span: Range<usize>,
    text: String,
    /// Composer after the last partial, to distinguish edits from repeated words.
    previous: String,
    /// The user changed those words: what is left is theirs.
    edited: bool,
    /// Capture stopped and the last words are on their way.
    finishing: bool,
    /// Enter was pressed meanwhile: it is sent once they are here.
    submit: bool,
    _events: Option<Task<()>>,
}

impl Voice {
    pub(crate) fn new(
        rt: tokio::runtime::Handle,
        window: &Window,
        cx: &mut Context<AgentexApp>,
    ) -> Self {
        Self {
            models: cx.new(|_| Models::new(rt, &session::data_dir())),
            parts: Parts::default(),
            window: window.window_handle(),
            window_active: window.is_window_active(),
            input: None,
            talk: None,
            dictation: None,
            note: None,
            run: 0,
            rest: None,
            // A test isn't paused by the Mac it runs on.
            _lock: (!cfg!(test)).then(|| {
                let (watch, mut left) = lock::watch();
                cx.spawn(async move |this, cx| {
                    let _watch = watch;
                    while left.next().await.is_some() {
                        if this.update(cx, |this, cx| this.lock_voice(cx)).is_err() {
                            break;
                        }
                    }
                })
            }),
        }
    }

    fn input(&mut self, cx: &App) -> &VoiceInput {
        self.rest = None;
        self.input
            .get_or_insert_with(|| (self.parts.input)(self.models.read(cx)))
    }

    /// Nothing listens now: frees the recognizer unless it is used again soon.
    fn rest(&mut self, cx: &mut Context<AgentexApp>) {
        if self.input.is_none() {
            return;
        }
        self.rest = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REST).await;
            let _ = this.update(cx, |this, _| this.voice.input = None);
        }));
    }
}

impl Talk {
    fn select_language(&mut self, language: Language) {
        if self.language != language {
            self.hush(Silence::Interrupted);
            self.loud = None;
            self.language = language;
        }
    }

    /// Nothing more of this reply is said.
    fn hush(&mut self, why: Silence) {
        self.reply.turn = None;
        self.reply.prose = Prose::default();
        self.reply.silence = Some(why);
        if let Some(loud) = &self.loud {
            loud.speaker.stop();
        }
    }

    /// Gives `text` to be said, opening the reply's turn if it had none.
    fn say(&mut self, text: &str) {
        let Some(loud) = &self.loud else { return };
        if self.reply.turn.is_none() {
            if text.trim().is_empty() {
                return;
            }
            self.reply.turn = Some(loud.speaker.begin(self.chat.as_str()));
        }
        self.reply.text.push_str(text);
        if let Some(turn) = &self.reply.turn {
            turn.push(text);
        }
    }

    /// A new reply begins.
    fn next_reply(&mut self) {
        // Dropping the turn before lets it end what it was saying.
        self.reply = Reply::default();
    }

    /// The voice is making sound, or is about to.
    fn speaking(&self) -> bool {
        self.loud
            .as_ref()
            .is_some_and(|l| l.speaker.state() == SpeakerState::Speaking)
    }

    /// Whether the voice can still be heard.
    fn audible(&self, now: Instant) -> bool {
        self.speaking()
            || self
                .loud
                .as_ref()
                .and_then(|l| l.heard)
                .is_some_and(|at| now.duration_since(at) < TAIL)
    }

    /// Tells the speaker and the microphone what follows from everything
    /// else, if it changed.
    fn settle(&mut self, live: bool, now: Instant) {
        let audible = self.audible(now);
        let waiting = self
            .hearing
            .as_ref()
            .filter(|h| now.duration_since(h.since) < WORDLESS);
        let listening = self.mic.as_ref().is_some_and(|m| m.listening);
        if let Some(loud) = &mut self.loud {
            let paused = !live || !listening || waiting.is_some_and(|h| !h.ducks);
            if std::mem::replace(&mut loud.paused, paused) != paused {
                if paused {
                    loud.speaker.pause();
                } else {
                    loud.speaker.resume();
                }
            }
            let ducked = waiting.is_some_and(|h| h.ducks);
            if std::mem::replace(&mut loud.ducked, ducked) != ducked {
                loud.speaker.duck(ducked);
            }
        }
        if let Some(mic) = &mut self.mic {
            let muted = audible && mic.learned < LEARNING;
            if std::mem::replace(&mut mic.muted, muted) != muted {
                mic.session.mute(muted);
            }
            if std::mem::replace(&mut mic.over_voice, audible) != audible {
                mic.session.over_playback(audible);
            }
        }
    }
}

impl AgentexApp {
    /// How loud the orb looks, from 0 to 1.
    pub(crate) fn voice_level(&self) -> f32 {
        let Some(talk) = &self.voice.talk else {
            return 0.;
        };
        if talk.speaking() {
            // Speech is mostly between 0.02 and 0.2.
            let level = talk.loud.as_ref().map_or(0., |l| l.speaker.level());
            return (level * 5.).min(1.);
        }
        talk.mic
            .as_ref()
            .filter(|m| m.listening && !m.muted)
            .map_or(0., |m| m.session.level())
    }

    /// Whether the open chat is the one the conversation is with.
    fn talking_here(&self) -> bool {
        self.voice
            .talk
            .as_ref()
            .is_some_and(|t| t.chat == self.conv().session_id)
    }

    /// Why a conversation can't be had in the open chat.
    fn no_talk_here(&self) -> Option<&'static str> {
        if self.worktree_draft().is_some() {
            return Some(
                "Send the task first: a voice conversation starts once it has a worktree.",
            );
        }
        self.read_only()
            .then_some("This chat is only read: restore it to talk to it.")
    }

    /// Starts a conversation with the open chat, or ends it.
    pub(crate) fn toggle_talk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_some() {
            return;
        }
        self.voice.note = None;
        if self.talking_here() {
            self.end_talk(cx);
            return;
        }
        if let Some(why) = self.no_talk_here() {
            self.voice_note(why, cx);
            return;
        }
        let (speak, voice) = (self.config.voice.speak, self.config.voice.name);
        if !self.voice_ready(speak, window, cx) {
            return;
        }
        self.cancel_dictation(cx);
        let app = cx.entity().downgrade();
        let conv = self.conv();
        let reply = Reply {
            silence: conv.running.then_some(Silence::Joined),
            ..Reply::default()
        };
        self.voice.talk = Some(Talk {
            meter: cx.new(|_| Meter::new(app.clone(), false)),
            language: language::resolve(self.config.voice.language, "", Language::Spanish),
            voice,
            last_input: language::resolve(self.config.voice.language, "", Language::Spanish),
            chat: conv.session_id.clone(),
            mic: None,
            loud: None,
            paused: false,
            minimized: false,
            tight: false,
            error: None,
            words: SharedString::default(),
            hearing: None,
            reply,
            orb: cx.new(|cx| Orb::new(app, cx)),
            look: OrbLook::Starting,
            _beat: cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(BEAT).await;
                    if this.update(cx, |this, cx| this.voice_beat(cx)).is_err() {
                        break;
                    }
                }
            }),
        });
        self.sync_voice(cx);
        cx.notify();
    }

    /// Whether what a conversation needs is here, to be read by `voice` if it
    /// is to `speak`.
    fn models_ready(&self, speak: bool, voice: VoiceName, cx: &Context<Self>) -> bool {
        let models = self.voice.models.read(cx);
        let installed = |which| (self.voice.parts.ready)(models, which, voice);
        installed(Which::Hearing)
            && (!speak
                || match self.config.voice.language {
                    Mode::Auto => installed(Which::Speech) && installed(Which::English),
                    Mode::Spanish => installed(Which::Speech),
                    Mode::English => installed(Which::English),
                })
    }

    /// Whether the models are here; opens Settings › Voice when they aren't.
    fn voice_ready(&mut self, speak: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let ready = self.models_ready(speak, self.config.voice.name, cx);
        if !ready {
            self.toggle_settings(window, cx);
            if let Some(view) = &self.settings {
                view.update(cx, |view, cx| view.show(settings::Section::Voice, cx));
            }
        }
        ready
    }

    pub(crate) fn end_talk(&mut self, cx: &mut Context<Self>) {
        if self.voice.talk.take().is_some() {
            self.voice.rest(cx);
            cx.notify();
        }
    }

    /// Pauses the conversation, or goes on with it: also what tries again
    /// after it failed.
    fn toggle_talk_pause(&mut self, cx: &mut Context<Self>) {
        if let Some(talk) = &mut self.voice.talk {
            if talk.error.take().is_none() {
                talk.paused = !talk.paused;
            }
            self.sync_voice(cx);
            cx.notify();
        }
    }

    /// The user left the Mac: what is said near it isn't theirs. Only they
    /// resume the conversation, also if another chat is open now.
    fn lock_voice(&mut self, cx: &mut Context<Self>) {
        self.finish_dictation(cx);
        if let Some(talk) = &mut self.voice.talk {
            // An error already keeps it stopped until they try again.
            talk.paused |= talk.error.is_none();
            self.sync_voice(cx);
            cx.notify();
        }
    }

    /// A question can take the orb's space temporarily.
    pub(crate) fn fit_voice(&mut self, tight: bool, cx: &mut Context<Self>) {
        if let Some(talk) = &mut self.voice.talk
            && talk.tight != tight
        {
            talk.tight = tight;
            self.settle_voice(cx);
        }
    }

    pub(crate) fn compact_voice(&self) -> bool {
        self.talking_here()
            && self
                .voice
                .talk
                .as_ref()
                .is_some_and(|t| t.minimized || t.tight)
    }

    fn minimize_talk(&mut self, minimized: bool, cx: &mut Context<Self>) {
        if let Some(talk) = &mut self.voice.talk {
            talk.minimized = minimized;
            self.sync_voice(cx);
            cx.notify();
        }
    }

    /// A click on the orb: quiets the voice, or ends a pause.
    fn orb_clicked(&mut self, cx: &mut Context<Self>) {
        let Some(talk) = &mut self.voice.talk else {
            return;
        };
        if talk.paused || talk.error.is_some() {
            self.toggle_talk_pause(cx);
        } else if talk.speaking() {
            talk.hush(Silence::Interrupted);
            self.sync_voice(cx);
        }
    }

    /// Nothing more of the open chat's reply is said: the user stopped it.
    pub(crate) fn hush_voice(&mut self) {
        if self.talking_here()
            && let Some(talk) = &mut self.voice.talk
        {
            talk.hush(Silence::Interrupted);
        }
    }

    /// Settings › Voice changed.
    pub(crate) fn set_voice(&mut self, voice: agentex_core::config::Voice, cx: &mut Context<Self>) {
        self.config.voice = voice;
        let (speak, chosen) = (self.config.voice.speak, self.config.voice.name);
        // A new voice waits for the next reply, unless the one in use can't
        // read with these settings.
        if let Some(voice) = self.voice.talk.as_ref().map(|t| t.voice)
            && !self.models_ready(speak, voice, cx)
            && self.models_ready(speak, chosen, cx)
            && let Some(talk) = &mut self.voice.talk
        {
            if talk.loud.is_some() {
                talk.hush(Silence::Interrupted);
                talk.loud = None;
            }
            talk.voice = chosen;
        }
        if let Some(voice) = self.voice.talk.as_ref().map(|t| t.voice)
            && !self.models_ready(speak, voice, cx)
        {
            self.end_talk(cx);
            self.voice_note("Conversation ended. Download the selected voices in Settings › Voice to start again.",cx);
            return;
        }
        if let Some(talk) = &mut self.voice.talk {
            talk.last_input = language::resolve(self.config.voice.language, "", talk.last_input);
            talk.select_language(talk.last_input);
            // The next one opens with the new silence.
            talk.mic = None;
            talk.hearing = None;
            talk.words = SharedString::default();
        }
        self.sync_voice(cx);
    }

    /// A model was deleted: nothing keeps it loaded.
    pub(crate) fn forget_voice_models(&mut self, cx: &mut Context<Self>) {
        self.end_talk(cx);
        self.cancel_dictation(cx);
        self.voice.input = None;
    }

    fn voice_note(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.voice.note = Some((self.conv().session_id.clone(), text.into()));
        cx.notify();
    }

    /// Makes the microphone and the speaker match the app: they are on only
    /// for the chat they belong to, while it is the open one and Settings
    /// isn't. Cheap, and safe to call at any time.
    pub(crate) fn sync_voice(&mut self, cx: &mut Context<Self>) {
        self.sync_dictation(cx);
        let Some(chat) = self.voice.talk.as_ref().map(|t| t.chat.clone()) else {
            return;
        };
        if self.conversation(&chat).is_none() && !self.is_saved(&chat) {
            // A new task left without a word, or a deleted chat.
            self.end_talk(cx);
            return;
        }
        let here = self.talking_here() && self.no_talk_here().is_none();
        let live = self.voice_live();
        let speak = self.config.voice.speak;
        if here && speak && self.voice.talk.as_ref().is_some_and(|t| t.loud.is_none()) {
            self.open_speaker(cx);
        }
        let Some(talk) = &mut self.voice.talk else {
            return;
        };
        if !speak && talk.loud.take().is_some() {
            talk.reply.turn = None;
        }
        if !live {
            // Dropped, not paused: from here on nothing of what was being
            // said, or is still being recognized, can arrive.
            if talk.mic.take().is_some() {
                talk.hearing = None;
                talk.words = SharedString::default();
                self.voice.rest(cx);
            }
        } else if talk.mic.is_none() {
            self.open_microphone(chat, cx);
        }
        self.settle_voice(cx);
    }

    /// Whether the conversation should be listening and talking now. Not a
    /// matter of the window being active: the user may be in another app.
    fn voice_live(&self) -> bool {
        self.talking_here()
            && self.settings.is_none()
            && self.no_talk_here().is_none()
            && self
                .voice
                .talk
                .as_ref()
                .is_some_and(|t| !t.paused && t.error.is_none())
    }

    fn settle_voice(&mut self, cx: &mut Context<Self>) {
        let live = self.voice_live();
        let here = self.talking_here();
        // Behind other windows, minimized or hidden, there is nothing to draw.
        let seen = here && self.clock.visible;
        let working = here && self.conv().turn_active() && !self.conv().has_card();
        let Some(talk) = &mut self.voice.talk else {
            return;
        };
        talk.settle(live, Instant::now());
        let look = if talk.error.is_some() {
            OrbLook::Failed
        } else if !live {
            OrbLook::Paused
        } else if !talk.mic.as_ref().is_some_and(|m| m.listening) {
            OrbLook::Starting
        } else if talk.hearing.is_some() && !talk.words.is_empty() {
            OrbLook::Listening
        } else if talk.speaking() {
            OrbLook::Speaking
        } else if working {
            OrbLook::Working
        } else {
            OrbLook::Listening
        };
        talk.meter.update(cx, |meter, cx| {
            meter.show(look, seen && (talk.minimized || talk.tight), cx)
        });
        let visible = seen && !talk.minimized && !talk.tight;
        talk.orb.update(cx, |orb, cx| orb.show(look, visible, cx));
        if std::mem::replace(&mut talk.look, look) != look {
            cx.notify();
        }
    }

    /// What has to be followed as it happens: how long the canceller has been
    /// learning, and voices that turned out to be noise.
    fn voice_beat(&mut self, cx: &mut Context<Self>) {
        self.voice_passes(BEAT, cx);
    }

    fn voice_passes(&mut self, time: Duration, cx: &mut Context<Self>) {
        let Some(talk) = &mut self.voice.talk else {
            return;
        };
        if talk.speaking() {
            if let Some(loud) = &mut talk.loud {
                loud.heard = Some(Instant::now());
            }
            if let Some(mic) = talk.mic.as_mut().filter(|m| m.listening) {
                mic.learned += time;
            }
            if let Some(hearing) = &mut talk.hearing {
                hearing.over = true;
            }
        }
        self.settle_voice(cx);
    }

    /// Between replies, the voice chosen in Settings takes over from the one in
    /// use, once its files are here.
    fn change_voice(&mut self, cx: &mut Context<Self>) {
        let chosen = self.config.voice.name;
        let Some(talk) = &self.voice.talk else { return };
        if talk.voice == chosen || !self.models_ready(true, chosen, cx) {
            return;
        }
        let Some(talk) = &mut self.voice.talk else {
            return;
        };
        talk.voice = chosen;
        if talk.loud.take().is_some() {
            self.open_speaker(cx);
        }
    }

    fn open_speaker(&mut self, cx: &mut Context<Self>) {
        let Some(talk) = &self.voice.talk else { return };
        let (speaker, mut events) =
            (self.voice.parts.speaker)(self.voice.models.read(cx), talk.language, talk.voice);
        speaker.prepare();
        let task = cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                let alive = this.update(cx, |this, cx| {
                    if let Said::Failed { error, .. } = event {
                        // It can still be read, and the user still heard.
                        this.voice_note(format!("Replies can't be read aloud: {error}"), cx);
                    }
                    this.settle_voice(cx);
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        if let Some(talk) = &mut self.voice.talk {
            talk.loud = Some(Loud {
                speaker,
                paused: false,
                ducked: false,
                heard: None,
                _events: task,
            });
        }
    }

    fn open_microphone(&mut self, chat: String, cx: &mut Context<Self>) {
        let options = Options {
            end_silence: self.config.voice.end_silence(),
            least_level: self.config.voice.least_level() as f32,
            ..Options::conversation()
        };
        let started = self.listen(chat, options, Self::on_talk, cx);
        let Some(talk) = &mut self.voice.talk else {
            return;
        };
        match started {
            Ok((run, session, events)) => {
                talk.mic = Some(Mic {
                    run,
                    session,
                    listening: false,
                    muted: false,
                    over_voice: false,
                    learned: Duration::ZERO,
                    _awake: Awake::new(),
                    _events: events,
                })
            }
            Err(e) => talk.error = Some(sentence(&e.to_string())),
        }
    }

    /// Opens the microphone for `chat` and hands what is heard to `on`, with
    /// the number of this use of it.
    #[allow(clippy::type_complexity)]
    fn listen(
        &mut self,
        chat: String,
        options: Options,
        on: fn(&mut Self, u64, Heard, &mut Window, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> Result<(u64, Listening, Task<()>), agentex_voice_input::Error> {
        let (session, mut events) = self.voice.input(cx).start(chat, options)?;
        self.voice.run += 1;
        let (run, window) = (self.voice.run, self.voice.window);
        let task = cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                let alive = window.update(cx, |_, window, cx| {
                    this.update(cx, |this, cx| on(this, run, event, window, cx))
                });
                if !matches!(alive, Ok(Ok(()))) {
                    break;
                }
            }
        });
        Ok((run, session, task))
    }

    /// What is heard in a conversation.
    fn on_talk(&mut self, run: u64, event: Heard, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        let here = self.talking_here() && self.no_talk_here().is_none();
        let Some(talk) = self.voice.talk.as_mut().filter(|t| {
            // Checked again where it counts: only the open chat, and only
            // from the microphone that is open for it.
            here && t.mic.as_ref().is_some_and(|m| m.run == run)
        }) else {
            return;
        };
        match event {
            Heard::State(state) => {
                if let Some(mic) = &mut talk.mic {
                    mic.listening = state == MicState::Listening;
                }
            }
            Heard::SpeechStarted => {
                let over = talk.audible(now);
                talk.hearing = Some(Hearing {
                    since: now,
                    over,
                    ducks: talk.speaking(),
                });
            }
            Heard::SpeechEnded => {}
            Heard::Partial { text, .. } => {
                let echo = talk.is_echo(&text);
                if !text.is_empty() && !echo && !agentex_voice_input::interjection(&text) {
                    talk.hush(Silence::Interrupted);
                }
                talk.words = if echo { "".into() } else { text.into() };
                cx.notify();
            }
            Heard::NothingSaid { .. } => {
                talk.hearing = None;
                talk.words = SharedString::default();
                cx.notify();
            }
            Heard::Final { text, .. } => {
                let echo = talk.is_echo(&text);
                talk.hearing = None;
                talk.words = SharedString::default();
                if !echo && agentex_voice_input::interjection(&text) {
                    self.append_spoken(&text, window, cx);
                } else if !echo {
                    talk.hush(Silence::Interrupted);
                    self.send_spoken(text, window, cx);
                }
                cx.notify();
            }
            Heard::Finished => talk.mic = None,
            Heard::Failed(e) => {
                talk.mic = None;
                talk.hearing = None;
                talk.words = SharedString::default();
                talk.error = Some(sentence(&e.to_string()));
                cx.notify();
            }
        }
        self.settle_voice(cx);
    }

    fn append_spoken(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let end = self.input.read(cx).value().len();
        self.input
            .update(cx, |s, cx| s.set_selected_range(end..end, cx));
        self.write_words(end..end, text, window, cx);
    }

    /// Sends what was said to the open chat as a prompt of its own: what is
    /// being written in the composer stays there. If it can't be sent now, it
    /// joins the draft.
    fn send_spoken(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let blocked = if self.conv().stopping {
            Some("The agent is still stopping: what you said is in the composer.")
        } else if self.submit_blocked_by_main().is_some() {
            Some("Main is being merged into this branch: what you said is in the composer.")
        } else {
            None
        };
        if let Some(why) = blocked {
            self.append_spoken(&text, window, cx);
            self.voice_note(why, cx);
            return;
        }
        let Some(talk) = &mut self.voice.talk else {
            return;
        };
        let language = language::resolve(self.config.voice.language, &text, talk.last_input);
        talk.last_input = language;
        talk.select_language(language);
        self.sync_voice(cx);
        if self.conv().turn_active() {
            self.send_guide(text.clone(), text.into(), Vec::new(), Some(language), cx);
        } else {
            self.send_prompt(text, Vec::new(), Some(language), cx);
        }
    }

    /// What the agent of `token` does, for the voice: only the chat it talks
    /// to is read aloud.
    pub(crate) fn voice_event(&mut self, token: u64, ev: &AgentEvent, cx: &mut Context<Self>) {
        let Some(conv) = self.conversations.get(&token) else {
            return;
        };
        if self
            .voice
            .talk
            .as_ref()
            .is_none_or(|t| t.chat != conv.session_id)
        {
            return;
        }
        let Some(talk) = &self.voice.talk else { return };
        let between = match ev {
            // The reply before may still be playing: it is heard to its end,
            // or until this one has something to say.
            AgentEvent::TurnStarted | AgentEvent::FollowupSent { .. } => talk
                .loud
                .as_ref()
                .is_none_or(|l| l.speaker.state() == SpeakerState::Idle),
            AgentEvent::TextDelta(_)
            | AgentEvent::PermissionRequest { .. }
            | AgentEvent::HookReview { .. }
            | AgentEvent::Question { .. }
            | AgentEvent::Error(_) => talk.reply.turn.is_none() && talk.reply.text.is_empty(),
            _ => false,
        };
        if between {
            self.change_voice(cx);
        }
        let Some(talk) = &mut self.voice.talk else {
            return;
        };
        if let AgentEvent::FollowupSent {
            reply_language: Some(language),
            ..
        } = ev
        {
            let selected = language::resolve(self.config.voice.language, "", *language);
            talk.select_language(selected);
            talk.next_reply();
            if self.config.voice.speak && talk.loud.is_none() {
                self.open_speaker(cx);
            }
            self.settle_voice(cx);
            return;
        }
        let english = talk.language == Language::English;
        talk.reply.prose.english = english;
        match ev {
            AgentEvent::TurnStarted | AgentEvent::FollowupSent { .. } => talk.next_reply(),
            AgentEvent::TextDelta(text) if talk.reply.silence.is_none() => {
                let said = talk.reply.prose.push(text);
                talk.say(&said);
            }
            AgentEvent::ToolCall { .. } => {
                if talk.reply.silence == Some(Silence::Joined) {
                    talk.reply.silence = None;
                }
                if talk.reply.silence.is_none() {
                    // What it said before acting is a sentence, whatever its
                    // punctuation.
                    let said = talk.reply.prose.finish();
                    talk.say(&said);
                }
            }
            // The request starts over: what it streamed is dropped.
            AgentEvent::Retrying { .. } if talk.reply.silence.is_none() => {
                talk.reply.turn = None;
                talk.reply.prose = Prose::default();
                if let Some(loud) = &talk.loud {
                    loud.speaker.stop();
                }
            }
            AgentEvent::PermissionRequest { .. } | AgentEvent::HookReview { .. } => {
                talk.say(if english {
                    "\nI need your permission to continue. Check the screen.\n"
                } else {
                    NEEDS_PERMISSION
                })
            }
            AgentEvent::Question { .. } => talk.say(if english {
                "\nI have a question. Check the screen.\n"
            } else {
                HAS_QUESTION
            }),
            AgentEvent::Error(_) => talk.say(if english {
                "\nSomething went wrong. Check the screen.\n"
            } else {
                HAD_ERROR
            }),
            AgentEvent::TurnEnded => {
                if talk.reply.silence.is_none() {
                    let said = talk.reply.prose.finish();
                    talk.say(&said);
                }
                // No more text: it ends once it is all said.
                talk.reply.turn = None;
            }
            AgentEvent::Rewound { .. } => talk.hush(Silence::Interrupted),
            // The chat becomes another one, and the voice stays behind.
            AgentEvent::Forked { .. } => self.end_talk(cx),
            _ => return,
        }
        self.settle_voice(cx);
    }

    // Dictation.

    pub(crate) fn start_dictation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.voice.dictation.is_some() || self.settings.is_some() || self.read_only() {
            return;
        }
        self.voice.note = None;
        if self.talking_here() {
            self.voice_note("You are already talking: what you say is sent.", cx);
            return;
        }
        if !self.voice_ready(false, window, cx) {
            return;
        }
        let chat = self.conv().session_id.clone();
        let (run, session, events) =
            match self.listen(chat, Options::dictation(), Self::on_dictation, cx) {
                Ok(started) => started,
                Err(e) => return self.voice_note(sentence(&e.to_string()), cx),
            };
        let app = cx.entity().downgrade();
        let meter = cx.new(|cx| {
            let mut meter = Meter::new(app, true);
            meter.show(OrbLook::Starting, true, cx);
            meter
        });
        self.voice.dictation = Some(Dictation {
            run,
            key: self.draft_key(),
            original: self.composer_content(cx),
            selection: self.input.read(cx).selected_range(),
            attachments: self.conv().attachments.clone(),
            held: false,
            meter,
            session: Some(session),
            span: 0..0,
            previous: String::new(),
            text: String::new(),
            edited: false,
            finishing: false,
            submit: false,
            _events: Some(events),
        });
        self.input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// Stop capture and wait for the recognizer to finish.
    pub(crate) fn finish_dictation(&mut self, cx: &mut Context<Self>) {
        let Some(d) = self.voice.dictation.as_mut().filter(|d| !d.finishing) else {
            return;
        };
        d.finishing = true;
        d.meter
            .update(cx, |m, cx| m.show(OrbLook::Paused, false, cx));
        if let Some(session) = &d.session {
            session.finish();
        }
        cx.notify();
    }

    /// Only the explicit X rolls back the draft.
    fn discard_dictation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.voice.dictation.take() else {
            return;
        };
        self.voice.rest(cx);
        if d.key == self.draft_key() {
            self.conv_mut().attachments = d.attachments;
            self.set_composer(d.original, window, cx);
            self.input.update(cx, |s, cx| {
                s.set_selected_range(d.selection, cx);
                s.focus(window, cx);
            });
        }
        cx.notify();
    }

    pub(crate) fn cancel_dictation(&mut self, cx: &mut Context<Self>) {
        if self.voice.dictation.take().is_some() {
            self.voice.rest(cx);
            cx.notify();
        }
    }

    /// A dictation ends with its draft: in another chat, or another draft of
    /// this one, nothing more is written.
    fn sync_dictation(&mut self, cx: &mut Context<Self>) {
        let Some(d) = &self.voice.dictation else {
            return;
        };
        if d.key != self.draft_key() || self.settings.is_some() || self.read_only() {
            self.cancel_dictation(cx);
        } else if !self.voice.window_active {
            // Finish locally when leaving the app, including a held shortcut.
            self.finish_dictation(cx);
        }
    }

    /// Enter while the last words are on their way: it is sent with them.
    /// Returns whether it waits.
    pub(crate) fn submit_after_dictation(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(d) = &mut self.voice.dictation else {
            return false;
        };
        d.submit = true;
        self.finish_dictation(cx);
        true
    }

    fn on_dictation(
        &mut self,
        run: u64,
        event: Heard,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = self.draft_key();
        let Some(d) = self
            .voice
            .dictation
            .as_mut()
            .filter(|d| d.run == run && d.key == key)
        else {
            return;
        };
        match event {
            Heard::Partial { text, .. } | Heard::Final { text, .. } => {
                self.place_dictation(&text, window, cx)
            }
            Heard::NothingSaid { .. } => self.place_dictation("", window, cx),
            Heard::Finished => {
                let submit = d.submit;
                self.cancel_dictation(cx);
                if submit {
                    self.submit(window, cx);
                }
            }
            Heard::Failed(e) => {
                self.cancel_dictation(cx);
                self.voice_note(sentence(&e.to_string()), cx);
            }
            Heard::State(MicState::Listening) if !d.finishing => d
                .meter
                .update(cx, |m, cx| m.show(OrbLook::Listening, true, cx)),
            Heard::State(_) | Heard::SpeechStarted | Heard::SpeechEnded => {}
        }
    }

    /// Writes the dictation as it is now over what it had written before.
    fn place_dictation(&mut self, words: &str, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.input.read(cx);
        if input.is_composing() {
            // An accent or a character half typed: the next words will do.
            return;
        }
        let (value, cursor) = (input.value(), input.selected_range());
        let Some(d) = self.voice.dictation.as_mut().filter(|d| !d.edited) else {
            return;
        };
        let span = if d.text.is_empty() {
            if words.is_empty() {
                return;
            }
            // A retracted partial must never delete a selection.
            cursor.end..cursor.end
        } else if value.as_str() == d.previous {
            d.span.clone()
        } else if d.previous.matches(&d.text).count() == 1
            && value.matches(&d.text).count() == 1
            && value.ends_with(&d.previous[d.span.start..])
        {
            // Only the prefix changed. Anchor to the unchanged suffix.
            let at = value.len() - (d.previous.len() - d.span.start);
            at..at + d.text.len()
        } else if value.starts_with(&d.previous[..d.span.end])
            && d.previous.matches(&d.text).count() == 1
            && value.matches(&d.text).count() == 1
        {
            d.span.clone()
        } else {
            d.edited = true;
            return;
        };
        let (span, text) = self.write_words(span, words, window, cx);
        if let Some(d) = &mut self.voice.dictation {
            (d.span, d.text) = (span, text);
            d.previous = self.input.read(cx).value().to_string();
        }
    }

    /// Puts `words` in the composer in place of `span`, apart from what is
    /// around them. The cursor stays where it was, or after them if it was
    /// there. Returns what was written, and where.
    fn write_words(
        &mut self,
        span: Range<usize>,
        words: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Range<usize>, String) {
        self.input.update(cx, |s, cx| {
            let value = s.value();
            let glued = |c: Option<char>| c.is_some_and(|c| !c.is_whitespace());
            let mut text = String::new();
            if !words.is_empty() {
                if glued(value[..span.start].chars().next_back()) {
                    text.push(' ');
                }
                text.push_str(words);
                if glued(value[span.end..].chars().next()) {
                    text.push(' ');
                }
            }
            let cursor = s.selected_range();
            s.set_selected_range(span.clone(), cx);
            s.replace(text.clone(), window, cx);
            let written = span.start..span.start + text.len();
            let cursor = if cursor.start > span.end {
                let moved = |at: usize| at - span.end + written.end;
                moved(cursor.start)..moved(cursor.end)
            } else if cursor.end < span.start {
                cursor
            } else {
                written.end..written.end
            };
            s.set_selected_range(cursor, cx);
            (written, text)
        })
    }

    // Keys: ⌃⇧D is held to dictate. Not with Cmd, whose key releases macOS
    // doesn't tell.

    pub(crate) fn voice_key_down(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if is_dictation_key(&ev.keystroke) {
            cx.stop_propagation();
            if !ev.is_held && self.voice.dictation.is_none() {
                self.start_dictation(window, cx);
                if let Some(d) = &mut self.voice.dictation {
                    d.held = true;
                }
            }
        }
    }

    pub(crate) fn voice_key_up(&mut self, ev: &KeyUpEvent, cx: &mut Context<Self>) {
        if ev.keystroke.key.eq_ignore_ascii_case("d")
            && self.voice.dictation.as_ref().is_some_and(|d| d.held)
        {
            self.finish_dictation(cx);
        }
    }
}

fn is_dictation_key(key: &Keystroke) -> bool {
    let m = &key.modifiers;
    key.key.eq_ignore_ascii_case("d") && m.control && m.shift && !m.platform && !m.alt
}

impl Talk {
    /// Whether `text`, heard while the voice spoke, is what it was saying: the
    /// canceller let some of it through. A last resort, so only for several
    /// words in a row: the user may well repeat one of its.
    fn is_echo(&self, text: &str) -> bool {
        self.hearing.as_ref().is_some_and(|h| h.over) && repeats(text, &self.reply.text)
    }
}

/// Whether nearly all of `heard` is in `said`, in order and close together.
fn repeats(heard: &str, said: &str) -> bool {
    let words = |text: &str| -> Vec<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(|w| {
                w.to_lowercase()
                    .replace('á', "a")
                    .replace('é', "e")
                    .replace('í', "i")
                    .replace('ó', "o")
                    .replace(['ú', 'ü'], "u")
            })
            .collect()
    };
    let (heard, said) = (words(heard), words(said));
    if heard.len() < 4 {
        return false;
    }
    let enough = (heard.len() * 4).div_ceil(5);
    let window = heard.len() + 2;
    (0..said.len()).any(|start| {
        let near = &said[start..said.len().min(start + window)];
        common(&heard, near) >= enough
    })
}

/// The length of the longest run of words both have in the same order, with
/// others in between or not.
fn common(a: &[String], b: &[String]) -> usize {
    let mut row = vec![0; b.len() + 1];
    for x in a {
        let mut corner = 0;
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if x == y {
                corner + 1
            } else {
                above.max(row[j])
            };
            corner = above;
        }
    }
    row[b.len()]
}

/// An error's text as a sentence of its own.
fn sentence(text: &str) -> SharedString {
    let mut chars = text.chars();
    let first = chars.next().map(|c| c.to_uppercase().to_string());
    let mut out = first.unwrap_or_default() + chars.as_str();
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out.into()
}
