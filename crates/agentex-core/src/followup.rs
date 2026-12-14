//! Messages the user sends while a turn runs, like ZCode: each is either
//! queued (it starts the next turn) or guides the running turn (it is sent
//! to the model with the next tool results). A guide the turn ends without
//! taking falls back to the queue.

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::agent::Prompt;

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
    /// As admitted: a guide with images or a slash command is queued.
    pub mode: Followup,
}

/// The messages waiting for the session, shared by its
/// [`crate::SessionHandle`] and the agent's loop.
#[derive(Clone, Default)]
pub struct Inbox(Arc<Mutex<State>>, Arc<tokio::sync::Notify>);

#[derive(Default)]
struct State {
    next_id: u64,
    items: Vec<Pending>,
}

impl Inbox {
    /// Adds a message and returns its id. Images and slash commands can't
    /// join a running turn, so those are queued whatever `mode` says.
    pub fn push(&self, prompt: Prompt, mode: Followup) -> Pending {
        let mode = if can_guide(&prompt) {
            mode
        } else {
            Followup::Queue
        };
        let mut s = self.0.lock().unwrap();
        s.next_id += 1;
        let pending = Pending {
            id: s.next_id,
            prompt,
            mode,
        };
        s.items.push(pending.clone());
        drop(s);
        if mode == Followup::Guide {
            self.1.notify_one();
        }
        pending
    }

    /// Puts message `id` first and makes it a guide, so it joins the
    /// running turn at its next step. False if it is no longer waiting or
    /// can't guide (images, a slash command): then nothing changes.
    pub(crate) fn guide_now(&self, id: u64) -> bool {
        let mut s = self.0.lock().unwrap();
        let Some(at) = s.items.iter().position(|p| p.id == id) else {
            return false;
        };
        if !can_guide(&s.items[at].prompt) {
            return false;
        }
        let mut pending = s.items.remove(at);
        pending.mode = Followup::Guide;
        s.items.insert(0, pending);
        drop(s);
        self.1.notify_one();
        true
    }

    /// Waits until a guide may have come (see [`Self::take_guides`]): it
    /// can wake for one taken already, never misses one pushed after it
    /// was last woken.
    pub(crate) async fn guided(&self) {
        self.1.notified().await
    }

    /// Takes a message back before it is sent.
    pub fn remove(&self, id: u64) -> Option<Pending> {
        let mut s = self.0.lock().unwrap();
        let at = s.items.iter().position(|p| p.id == id)?;
        Some(s.items.remove(at))
    }

    /// Puts message `id` first, so it is sent before the other waiting
    /// messages. False if it is no longer waiting.
    pub(crate) fn promote(&self, id: u64) -> bool {
        let mut s = self.0.lock().unwrap();
        let Some(at) = s.items.iter().position(|p| p.id == id) else {
            return false;
        };
        let pending = s.items.remove(at);
        s.items.insert(0, pending);
        true
    }

    /// The messages waiting, oldest first.
    pub fn list(&self) -> Vec<Pending> {
        self.0.lock().unwrap().items.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.0.lock().unwrap().items.is_empty()
    }

    /// Takes the guides, oldest first; queued messages stay.
    pub(crate) fn take_guides(&self) -> Vec<Pending> {
        let mut s = self.0.lock().unwrap();
        let (guides, rest) = std::mem::take(&mut s.items)
            .into_iter()
            .partition(|p| p.mode == Followup::Guide);
        s.items = rest;
        guides
    }

    /// Takes the oldest message, guide or not: a guide left when its turn
    /// ended is sent as a prompt of its own.
    pub(crate) fn pop(&self) -> Option<Pending> {
        let mut s = self.0.lock().unwrap();
        (!s.items.is_empty()).then(|| s.items.remove(0))
    }

    pub(crate) fn take_all(&self) -> Vec<Pending> {
        std::mem::take(&mut self.0.lock().unwrap().items)
    }
}

/// Whether a message can join a running turn: images and slash commands
/// can't.
fn can_guide(prompt: &Prompt) -> bool {
    prompt.images.is_empty() && !prompt.text.trim_start().starts_with('/')
}

const GUIDE_PREFIX: &str = "The user sent a new message while you were working: ";
const GUIDE_SUFFIX: &str = "\n\nThis is how agentex surfaces messages the user sends mid-turn — within the running turn, alongside the next tool result, rather than as a separate conversation turn. Address the message above as you continue this turn.";

/// A guide as the model sees it (ZCode's wording).
pub fn wrap_guide(text: &str) -> String {
    format!("{GUIDE_PREFIX}{text}{GUIDE_SUFFIX}")
}

/// The user's words in a guide's text; `None` for other text.
pub fn unwrap_guide(text: &str) -> Option<&str> {
    text.strip_prefix(GUIDE_PREFIX)?.strip_suffix(GUIDE_SUFFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let guides = inbox.take_guides();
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

    #[test]
    fn guide_now_makes_a_queued_message_the_first_guide() {
        let inbox = Inbox::default();
        let a = inbox.push("first".into(), Followup::Queue);
        let b = inbox.push("now".into(), Followup::Queue);
        let c = inbox.push("/compact".into(), Followup::Queue);
        assert!(inbox.guide_now(b.id));
        assert!(!inbox.guide_now(c.id), "slash commands can't guide");
        assert!(!inbox.guide_now(99), "not waiting anymore");
        assert_eq!(
            inbox.list().iter().map(|p| p.id).collect::<Vec<_>>(),
            [b.id, a.id, c.id]
        );
        let guides = inbox.take_guides();
        assert_eq!(guides.iter().map(|p| p.id).collect::<Vec<_>>(), [b.id]);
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

    #[test]
    fn images_are_queued() {
        let inbox = Inbox::default();
        let p = Prompt {
            text: "look".into(),
            images: vec![crate::image::ImageSource::Base64 {
                media_type: "image/png".into(),
                data: String::new(),
            }],
        };
        assert_eq!(inbox.push(p, Followup::Guide).mode, Followup::Queue);
    }
}
