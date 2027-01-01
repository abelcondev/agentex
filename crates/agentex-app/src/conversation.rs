//! Per-conversation state, shared by the active chat and parked background chats.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use agentex_core::{
    ProviderConfig, SessionHandle, breakdown::Breakdown, mcp::Mcp, message::Usage, tools::Todo,
};
use gpui_kit::{Task, component::input::InputContent};

use crate::activity::Activity;
use crate::cards::{PendingPermission, PendingQuestions};
use crate::composer::Attached;
use crate::transcript::{Item, TranscriptCache};

/// Maximum number of idle, safely persisted background conversations kept warm
/// in memory. Older idle background conversations beyond this bound are evicted
/// (after preserving their drafts/attachments) and reloaded from disk on reopen.
pub(crate) const MAX_IDLE_BACKGROUND: usize = 2;

/// One conversation's state. Every live conversation (active or background)
/// lives in `AgentexApp::conversations` keyed by its stable runtime `token`;
/// window-owned UI state lives separately on `AgentexApp`.
pub(crate) struct Conversation {
    /// Tells this conversation's events from others'.
    pub(crate) token: u64,
    pub(crate) session: SessionHandle,
    /// Keeps the background event-dispatch task alive while the conversation exists.
    _events: Task<()>,
    pub(crate) session_id: String,
    pub(crate) provider: ProviderConfig,
    pub(crate) cwd: PathBuf,
    /// MCP servers, running in `cwd`; shared across conversations in the same folder.
    pub(crate) mcp: Option<Arc<Mcp>>,
    pub(crate) items: Vec<Item>,
    pub(crate) transcript: TranscriptCache,
    pub(crate) todos: Vec<Todo>,
    pub(crate) usage: Usage,
    /// When the running turn started, for "Worked for …".
    pub(crate) turn_started: Option<Instant>,
    /// Tool groups opened by a click, by their first item.
    pub(crate) expanded_groups: HashSet<usize>,
    /// Tokens the conversation takes in the context window now.
    pub(crate) context_tokens: u64,
    /// The context window the engine reported; `None` takes the provider's.
    pub(crate) context_window: Option<u64>,
    /// What the context holds, by source (none from the Claude Code engine).
    pub(crate) context_breakdown: Breakdown,
    pub(crate) running: bool,
    /// When the user wrote the message the agent is on, in this run of the
    /// app: what tells a repeated follow_up_worktree call from a new request.
    pub(crate) asked: Option<Instant>,
    /// Whether the agent answered anything since it took the last message
    /// of the queue.
    pub(crate) answering: bool,
    /// Whether it called a tool since, which a retry doesn't undo.
    pub(crate) acted: bool,
    /// When they wrote each of those its agent hasn't got yet, by its id in
    /// the queue.
    pub(crate) asked_queued: HashMap<u64, Instant>,
    /// Permission requests in arrival order; the first is shown. Background
    /// agents can ask while the main turn does, or after it ended.
    pub(crate) pending: VecDeque<PendingPermission>,
    /// The checkpoint whose rewind choices are showing.
    pub(crate) rewind_menu: Option<u32>,
    /// What to put in the composer at the next render: a rewound prompt, or
    /// the draft of the chat just opened. A parked chat keeps its draft here.
    pub(crate) restore_input: Option<InputContent>,
    /// Images pasted or dropped into the composer.
    pub(crate) attachments: Vec<Attached>,
    pub(crate) stopping: bool,
    pub(crate) editing: Option<(
        u64,
        gpui_kit::Entity<gpui_kit::component::input::TextareaState>,
    )>,
    /// Unsent messages kept separate from the active draft after a stop or failure.
    pub(crate) recovered: Vec<crate::draft::Draft>,
    /// Keep an entry even for text alone until
    /// `FollowupSent`, `FollowupRemoved` or `FollowupsDropped` arrives.
    pub(crate) pending_attachments: Vec<(u64, crate::draft::Draft)>,
    pub(crate) questions: Option<PendingQuestions>,
    /// The highlighted option of the card on top.
    pub(crate) card_row: usize,
    /// Set when a permission card arrives; render moves focus to it.
    pub(crate) focus_permission: bool,
    /// Whether the running turn hit an error, for its notice.
    pub(crate) turn_failed: bool,
    /// Monotonic sequence assigned when a background conversation becomes idle
    /// and safely evictable, for LRU eviction beyond [`MAX_IDLE_BACKGROUND`].
    pub(crate) idle_seq: Option<u64>,
    /// Whether an error arrived while this conversation was in the background
    /// (not yet seen by the user). Protects unsaved UI error notices from eviction.
    pub(crate) unseen_error: bool,
    /// Wakes reclamation when a background conversation's tokio-side blocker
    /// (turn teardown, provider save, or background tasks) clears.
    pub(crate) reclaim_watch: Option<Task<()>>,
    /// Whether its turn ended and the session hasn't said yet that none follows
    /// ([`agentex_core::AgentEvent::Settled`]).
    pub(crate) settling: bool,
    /// Waits for its background work to end: the sound of its notice and a
    /// continuation (see [`crate::continuation`]) wait for that.
    pub(crate) background_watch: Option<Task<()>>,
    /// What the Background tasks card knew of this chat when it was left; the
    /// open chat's is `AgentexApp::activity`.
    pub(crate) activity: Activity,
}

impl Conversation {
    /// Stands in while no project is open: nothing is sent to it.
    pub(crate) fn is_placeholder(&self) -> bool {
        self.cwd == crate::launch::no_project_dir()
    }

    /// Its agent goes unheard: a test plays its part.
    #[cfg(test)]
    pub(crate) fn unplug(&mut self) {
        self._events = Task::ready(());
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        token: u64,
        session: SessionHandle,
        events: Task<()>,
        session_id: String,
        provider: ProviderConfig,
        cwd: PathBuf,
        mcp: Option<Arc<Mcp>>,
        items: Vec<Item>,
    ) -> Self {
        Self {
            token,
            session,
            _events: events,
            session_id,
            provider,
            cwd,
            mcp,
            items,
            transcript: TranscriptCache::default(),
            todos: Vec::new(),
            usage: Usage::default(),
            turn_started: None,
            expanded_groups: HashSet::new(),
            context_tokens: 0,
            context_window: None,
            context_breakdown: Breakdown::default(),
            running: false,
            asked: None,
            answering: false,
            acted: false,
            asked_queued: HashMap::new(),
            pending: VecDeque::new(),
            rewind_menu: None,
            restore_input: None,
            attachments: Vec::new(),
            pending_attachments: Vec::new(),
            stopping: false,
            editing: None,
            recovered: Vec::new(),
            questions: None,
            card_row: 0,
            focus_permission: false,
            turn_failed: false,
            idle_seq: None,
            unseen_error: false,
            reclaim_watch: None,
            settling: false,
            background_watch: None,
            activity: Activity::default(),
        }
    }

    pub(crate) fn take_pending(&mut self, id: u64) -> Option<crate::draft::Draft> {
        self.asked_queued.remove(&id);
        if self.editing.as_ref().is_some_and(|(key, _)| *key == id) {
            self.editing = None;
        }
        let at = self
            .pending_attachments
            .iter()
            .position(|(key, _)| *key == id)?;
        Some(self.pending_attachments.remove(at).1)
    }

    pub(crate) fn turn_active(&self) -> bool {
        self.running || !self.pending_attachments.is_empty()
    }

    /// Whether a permission or question card is waiting for the user.
    pub(crate) fn has_card(&self) -> bool {
        !self.pending.is_empty() || self.questions.is_some()
    }

    /// Whether leaving it would cut work short or leave a card unanswered.
    pub(crate) fn busy(&self) -> bool {
        self.running
            || self.stopping
            || self.has_card()
            || !self.pending_attachments.is_empty()
            || self.session.background_busy()
    }

    /// Drops the cards nobody waits for any more: the session stopped waiting.
    /// Returns whether any card was dropped.
    pub(crate) fn drop_answered_cards(&mut self) -> bool {
        let before = self.pending.len();
        self.pending.retain(|p| !p.reply.is_closed());
        let question = self.questions.take_if(|q| q.reply.is_closed());
        if self.pending.len() != before || question.is_some() {
            self.card_row = 0;
            self.focus_permission = self.has_card();
            true
        } else {
            false
        }
    }
}
