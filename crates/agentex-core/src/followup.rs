//! Messages the user sends while a turn runs, like ZCode: each is either
//! queued (it starts the next turn) or guides the running turn (it is sent
//! to the model at its next step, with the tool results). A guide the turn ends without
//! taking falls back to the queue.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::agent::Prompt;
use crate::message::{Block, Message, Role};

/// How a message sent during a turn is delivered (`followup` in the config).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Followup {
    /// Starts a new turn once the running one ends.
    #[default]
    Queue,
    /// Joins the running turn at its next step.
    Guide,
}

impl Followup {
    pub fn label(self) -> &'static str {
        match self {
            Followup::Queue => "queue",
            Followup::Guide => "guide",
        }
    }

    pub fn toggle(self) -> Followup {
        match self {
            Followup::Queue => Followup::Guide,
            Followup::Guide => Followup::Queue,
        }
    }
}

/// A message waiting to be sent.
#[derive(Clone, Debug)]
pub struct Pending {
    pub id: u64,
    pub prompt: Prompt,
    /// As admitted: a slash command is queued, never a guide.
    pub mode: Followup,
}

/// The [`Pending::id`] of agentex's own reminders ([`Pending::reminder`]);
/// the user's messages count from 1.
pub(crate) const REMINDER_ID: u64 = 0;

impl Pending {
    /// A reminder of agentex's for an engine's running turn: it joins it as
    /// a guide does, but never waits in the [`Inbox`], and the UIs don't
    /// show it.
    pub(crate) fn reminder(text: String) -> Pending {
        Pending {
            id: REMINDER_ID,
            prompt: text.into(),
            mode: Followup::Guide,
        }
    }

    pub(crate) fn is_reminder(&self) -> bool {
        self.id == REMINDER_ID
    }
}

/// The messages waiting for the session, shared by its
/// [`crate::SessionHandle`] and the agent's loop. A message stays here until
/// the model takes it: an engine that was given one ([`Inbox::lend`]) says
/// later whether it took it ([`Inbox::taken`]) or not ([`Inbox::given_back`]),
/// so the user can edit it or take it back meanwhile.
#[derive(Clone, Default)]
pub struct Inbox(Arc<Mutex<State>>, Arc<tokio::sync::Notify>);

#[derive(Default)]
struct State {
    next_id: u64,
    items: Vec<Item>,
}

struct Item {
    pending: Pending,
    /// The mode asked for; see [`Pending::mode`] for the one it has.
    wanted: Followup,
    /// The user is editing it: it isn't sent until they are done.
    held: bool,
    /// The engine has it, and hasn't taken it up yet.
    lent: bool,
    /// The engine must give it back: it was edited or removed since.
    stale: bool,
    /// The engine was asked to give it back.
    recalled: bool,
    /// The user removed it, and the engine has yet to give it back.
    removed: bool,
}

impl Item {
    /// Whether it can be sent now.
    fn ready(&self) -> bool {
        !self.held && !self.lent
    }

    fn ready_guide(&self) -> bool {
        self.ready() && self.pending.mode == Followup::Guide
    }
}

impl State {
    fn get(&mut self, id: u64) -> Option<&mut Item> {
        self.items
            .iter_mut()
            .find(|i| i.pending.id == id && !i.removed)
    }

    /// Moves the items `take` picks out, oldest first.
    fn extract(&mut self, take: impl Fn(&Item) -> bool) -> Vec<Pending> {
        let (taken, rest) = std::mem::take(&mut self.items).into_iter().partition(take);
        self.items = rest;
        taken.into_iter().map(|i: Item| i.pending).collect()
    }
}

impl Inbox {
    /// Adds a message and returns its id. Slash commands can't join a
    /// running turn, so those are queued whatever `mode` says.
    pub fn push(&self, prompt: Prompt, mode: Followup) -> Pending {
        self.add(prompt, mode, false)
    }

    /// Queues a message that isn't sent until [`Self::release`].
    pub(crate) fn push_held(&self, prompt: Prompt) -> Pending {
        self.add(prompt, Followup::Queue, true)
    }

    fn add(&self, prompt: Prompt, mode: Followup, held: bool) -> Pending {
        let mut s = self.0.lock().unwrap();
        s.next_id += 1;
        let pending = Pending {
            id: s.next_id,
            mode: admitted(&prompt, mode),
            prompt,
        };
        s.items.push(Item {
            pending: pending.clone(),
            wanted: mode,
            held,
            lent: false,
            stale: false,
            recalled: false,
            removed: false,
        });
        drop(s);
        if pending.mode == Followup::Guide {
            self.1.notify_one();
        }
        pending
    }

    /// Waits until there may be something for the running turn (a guide to
    /// send, or one to recall): it can wake for nothing, never misses a
    /// change made after it was last woken.
    pub(crate) async fn guided(&self) {
        self.1.notified().await
    }

    /// Keeps a message from being sent while the user edits it, until
    /// [`Self::edit`] or [`Self::release`]. False if it is no longer waiting.
    pub(crate) fn hold(&self, id: u64) -> bool {
        self.change(id, |i| {
            i.held = true;
            i.stale = i.lent;
        })
    }

    /// Ends a [`Self::hold`] without changes.
    pub(crate) fn release(&self, id: u64) -> bool {
        self.change(id, |i| i.held = false)
    }

    /// Edits a waiting message in place, atomically with respect to pop and
    /// remove, and ends its [`Self::hold`]. One the engine has already is
    /// sent again once given back; if it was taken first, it went as it was.
    pub(crate) fn edit(&self, id: u64, text: String) -> bool {
        self.change(id, |i| {
            i.pending.prompt.text = text;
            i.pending.mode = admitted(&i.pending.prompt, i.wanted);
            i.held = false;
            i.stale = i.lent;
        })
    }

    fn change(&self, id: u64, f: impl FnOnce(&mut Item)) -> bool {
        let mut s = self.0.lock().unwrap();
        let Some(item) = s.get(id) else {
            return false;
        };
        f(item);
        drop(s);
        self.1.notify_one();
        true
    }

    /// Takes a message back before it is sent. `None` if it was sent, or if
    /// the engine has it: then it is asked to give it back, and
    /// [`Self::given_back`] tells when it did.
    pub fn remove(&self, id: u64) -> Option<Pending> {
        let mut s = self.0.lock().unwrap();
        let at = s.items.iter().position(|i| i.pending.id == id)?;
        let item = &mut s.items[at];
        if !item.lent {
            return Some(s.items.remove(at).pending);
        }
        item.removed = true;
        item.stale = true;
        drop(s);
        self.1.notify_one();
        None
    }

    /// Whether the user removed a message the engine has yet to give back.
    pub(crate) fn removing(&self, id: u64) -> bool {
        let s = self.0.lock().unwrap();
        s.items.iter().any(|i| i.pending.id == id && i.removed)
    }

    /// Puts message `id` first, so it is sent before the other waiting
    /// messages. False if it is no longer waiting.
    pub(crate) fn promote(&self, id: u64) -> bool {
        let mut s = self.0.lock().unwrap();
        let Some(at) = s
            .items
            .iter()
            .position(|i| i.pending.id == id && !i.removed)
        else {
            return false;
        };
        let item = s.items.remove(at);
        s.items.insert(0, item);
        true
    }

    /// The messages waiting, oldest first.
    pub fn list(&self) -> Vec<Pending> {
        let s = self.0.lock().unwrap();
        s.items.iter().map(|i| i.pending.clone()).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.0.lock().unwrap().items.is_empty()
    }

    /// Takes the guides for good, oldest first; queued messages stay, and so
    /// do the guides with images unless `images`.
    pub(crate) fn take_guides(&self, images: bool) -> Vec<Pending> {
        let mut s = self.0.lock().unwrap();
        s.extract(|i| i.ready_guide() && (images || i.pending.prompt.images.is_empty()))
    }

    /// The guides to give the engine, oldest first. They stay here until it
    /// takes them up. One that goes before others the engine has (it was
    /// being edited) waits until those are given back, to keep the order.
    pub(crate) fn lend(&self) -> Vec<Pending> {
        let mut s = self.0.lock().unwrap();
        let Some(first) = s.items.iter().position(Item::ready_guide) else {
            return Vec::new();
        };
        let mut behind = false;
        for i in s.items[first..].iter_mut().filter(|i| i.lent) {
            i.stale = true;
            behind = true;
        }
        if behind {
            return Vec::new();
        }
        s.items
            .iter_mut()
            .filter(|i| i.ready_guide())
            .map(|i| {
                i.lent = true;
                i.pending.clone()
            })
            .collect()
    }

    /// The messages the engine must be asked to give back, once each.
    pub(crate) fn recalls(&self) -> Vec<u64> {
        let mut s = self.0.lock().unwrap();
        s.items
            .iter_mut()
            .filter(|i| i.lent && i.stale && !i.recalled)
            .map(|i| {
                i.recalled = true;
                i.pending.id
            })
            .collect()
    }

    /// The engine took up a message it was lent.
    pub(crate) fn taken(&self, id: u64) {
        let mut s = self.0.lock().unwrap();
        s.items.retain(|i| i.pending.id != id);
    }

    /// The engine gave back a message it was lent: it waits again. True if
    /// the user had removed it, so it is gone.
    pub(crate) fn given_back(&self, id: u64) -> bool {
        let mut s = self.0.lock().unwrap();
        let Some(at) = s.items.iter().position(|i| i.pending.id == id) else {
            return false;
        };
        let item = &mut s.items[at];
        if item.removed {
            s.items.remove(at);
            return true;
        }
        item.lent = false;
        item.stale = false;
        item.recalled = false;
        drop(s);
        self.1.notify_one();
        false
    }

    /// [`Self::given_back`] for every message lent, when a turn is over; the
    /// ids of those the user had removed.
    pub(crate) fn reclaim(&self) -> Vec<u64> {
        let lent: Vec<u64> = {
            let s = self.0.lock().unwrap();
            let lent = s.items.iter().filter(|i| i.lent);
            lent.map(|i| i.pending.id).collect()
        };
        lent.into_iter().filter(|id| self.given_back(*id)).collect()
    }

    /// Takes the oldest message, guide or not: a guide left when its turn
    /// ended is sent as a prompt of its own. One being edited stays.
    pub(crate) fn pop(&self) -> Option<Pending> {
        let mut s = self.0.lock().unwrap();
        let at = s.items.iter().position(Item::ready)?;
        Some(s.items.remove(at).pending)
    }

    pub(crate) fn take_all(&self) -> Vec<Pending> {
        self.0.lock().unwrap().extract(|_| true)
    }
}

/// How a message sent as `mode` is delivered: slash commands can't join a
/// running turn.
fn admitted(prompt: &Prompt, mode: Followup) -> Followup {
    match prompt.text.trim_start().starts_with('/') {
        true => Followup::Queue,
        false => mode,
    }
}

const GUIDE_PREFIX: &str = "The user sent a new message while you were working: ";
const GUIDE_SUFFIX: &str = "\n\nThis is how agentex surfaces messages the user sends mid-turn — within the running turn, alongside the next tool result, rather than as a separate conversation turn. Address the message above as you continue this turn.";

/// A guide as the model sees it (ZCode's wording).
pub fn wrap_guide(text: &str) -> String {
    format!("{GUIDE_PREFIX}{text}{GUIDE_SUFFIX}")
}

/// A guide as content for the model: its text, then its images.
pub(crate) fn guide_blocks(prompt: &Prompt) -> Vec<Block> {
    let images = prompt.images.iter().cloned();
    std::iter::once(Block::Text {
        text: wrap_guide(&prompt.text),
    })
    .chain(images.map(|source| Block::Image { source }))
    .chain(prompt.reply_language.map(|lang| Block::Text {
        text: lang.reminder(),
    }))
    .collect()
}

/// Adds a guide an engine took up to the conversation, as part of the tool
/// results it came with, if any. A reminder keeps its own words.
pub(crate) fn record_guide(history: &mut Vec<Message>, guide: &Pending) {
    let content = match guide.is_reminder() {
        true => vec![Block::Text {
            text: guide.prompt.text.clone(),
        }],
        false => guide_blocks(&guide.prompt),
    };
    match history.last_mut() {
        Some(m)
            if m.role == Role::User
                && m.content
                    .iter()
                    .any(|b| matches!(b, Block::ToolResult { .. })) =>
        {
            m.content.extend(content)
        }
        _ => history.push(Message {
            role: Role::User,
            content,
        }),
    }
}

/// The user's words in a guide's text; `None` for other text.
pub fn unwrap_guide(text: &str) -> Option<&str> {
    text.strip_prefix(GUIDE_PREFIX)?.strip_suffix(GUIDE_SUFFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_spoken_guide_carries_its_language_separately_from_the_transcript() {
        let mut prompt = Prompt::from("Please wait.");
        prompt.reply_language = Some(crate::agent::ReplyLanguage::Spanish);
        let blocks = guide_blocks(&prompt);
        let [Block::Text { text: guide }, Block::Text { text: hint }] = blocks.as_slice() else {
            panic!()
        };
        assert_eq!(unwrap_guide(guide), Some("Please wait."));
        assert!(hint.contains("respond in Spanish"));
        assert!(prompt.guide_text().ends_with(hint));
    }

    #[test]
    fn guides_wrap_and_unwrap() {
        let w = wrap_guide("use tabs");
        assert!(w.contains("use tabs"));
        assert_eq!(unwrap_guide(&w), Some("use tabs"));
        assert_eq!(unwrap_guide("use tabs"), None);
    }

    #[test]
    fn inbox_keeps_order_and_splits_guides() {
        let inbox = Inbox::default();
        let a = inbox.push("first".into(), Followup::Queue);
        let b = inbox.push("steer".into(), Followup::Guide);
        let c = inbox.push("/compact".into(), Followup::Guide);
        assert_eq!(c.mode, Followup::Queue, "slash commands are queued");
        let guides = inbox.take_guides(true);
        assert_eq!(guides.iter().map(|p| p.id).collect::<Vec<_>>(), [b.id]);
        assert_eq!(inbox.pop().map(|p| p.id), Some(a.id));
        assert!(inbox.remove(c.id).is_some());
        assert!(inbox.is_empty());
        assert!(inbox.pop().is_none());
    }

    #[test]
    fn promote_moves_a_message_to_the_front() {
        let inbox = Inbox::default();
        let a = inbox.push("first".into(), Followup::Queue);
        let b = inbox.push("later".into(), Followup::Guide);
        let c = inbox.push("now".into(), Followup::Queue);
        assert!(inbox.promote(c.id));
        assert_eq!(
            inbox.list().iter().map(|p| p.id).collect::<Vec<_>>(),
            [c.id, a.id, b.id]
        );
        assert!(!inbox.promote(99), "not waiting anymore");
        // Promoting what is already first changes nothing.
        assert!(inbox.promote(c.id));
        assert_eq!(inbox.pop().map(|p| p.id), Some(c.id));
    }

    #[tokio::test]
    async fn a_guide_wakes_who_waits_even_if_it_came_first() {
        let inbox = Inbox::default();
        inbox.push("queued".into(), Followup::Queue);
        inbox.push("steer".into(), Followup::Guide);
        tokio::time::timeout(std::time::Duration::from_secs(1), inbox.guided())
            .await
            .expect("woken");
    }

    fn with_image(text: &str) -> Prompt {
        Prompt {
            reply_language: None,
            text: text.into(),
            images: vec![crate::image::ImageSource::Base64 {
                media_type: "image/png".into(),
                data: String::new(),
            }],
        }
    }

    #[test]
    fn images_join_the_turn_only_if_the_model_takes_them() {
        let inbox = Inbox::default();
        let p = inbox.push(with_image("look"), Followup::Guide);
        assert_eq!(p.mode, Followup::Guide);
        assert!(inbox.take_guides(false).is_empty());
        assert_eq!(inbox.take_guides(true).len(), 1);
    }

    #[test]
    fn a_message_being_edited_is_not_sent() {
        let inbox = Inbox::default();
        let a = inbox.push("a".into(), Followup::Guide);
        let b = inbox.push("b".into(), Followup::Guide);
        assert!(inbox.hold(a.id));
        assert_eq!(inbox.pop().unwrap().id, b.id);
        assert!(inbox.pop().is_none() && inbox.take_guides(true).is_empty());
        assert!(inbox.edit(a.id, "a2".into()));
        assert_eq!(inbox.take_guides(true)[0].prompt.text, "a2");
        assert!(!inbox.edit(a.id, "late".into()) && !inbox.hold(a.id));
    }

    #[test]
    fn a_message_pushed_held_waits_for_its_release() {
        let inbox = Inbox::default();
        let a = inbox.push_held("a".into());
        assert_eq!(a.mode, Followup::Queue);
        assert!(inbox.pop().is_none() && !inbox.is_empty());
        assert!(inbox.release(a.id));
        assert_eq!(inbox.pop().unwrap().id, a.id);
    }

    #[test]
    fn an_edit_into_a_slash_command_and_back_changes_the_mode() {
        let inbox = Inbox::default();
        let a = inbox.push("a".into(), Followup::Guide);
        inbox.edit(a.id, "/compact".into());
        assert_eq!(inbox.list()[0].mode, Followup::Queue);
        inbox.edit(a.id, "b".into());
        assert_eq!(inbox.list()[0].mode, Followup::Guide);
    }

    #[test]
    fn a_lent_message_is_recalled_once_and_keeps_its_place() {
        let inbox = Inbox::default();
        let ids = |v: Vec<Pending>| v.iter().map(|p| p.id).collect::<Vec<_>>();
        let a = inbox.push("a".into(), Followup::Guide).id;
        let b = inbox.push("b".into(), Followup::Guide).id;
        assert_eq!(ids(inbox.lend()), [a, b]);
        assert!(inbox.lend().is_empty() && inbox.recalls().is_empty());
        assert!(inbox.pop().is_none(), "the engine has them");
        assert!(inbox.edit(a, "a2".into()));
        assert_eq!(inbox.recalls(), [a]);
        assert!(inbox.recalls().is_empty(), "asked once");
        assert!(!inbox.given_back(a));
        // "b" went after "a": it comes back before "a" is sent again.
        assert!(inbox.lend().is_empty());
        assert_eq!(inbox.recalls(), [b]);
        inbox.given_back(b);
        let again = inbox.lend();
        assert_eq!(again[0].prompt.text, "a2");
        assert_eq!(ids(again), [a, b]);
        inbox.taken(a);
        assert!(!inbox.edit(a, "late".into()));
    }

    #[test]
    fn a_removed_message_is_gone_only_once_the_engine_gives_it_back() {
        let inbox = Inbox::default();
        let a = inbox.push("a".into(), Followup::Guide).id;
        let b = inbox.push("b".into(), Followup::Guide).id;
        inbox.lend();
        assert!(inbox.remove(a).is_none() && inbox.removing(a));
        assert_eq!(inbox.list().len(), 2);
        assert!(!inbox.edit(a, "late".into()));
        // The turn ended without taking either.
        assert_eq!(inbox.reclaim(), [a]);
        assert_eq!(inbox.pop().unwrap().id, b);
        assert!(inbox.is_empty());
    }
}
