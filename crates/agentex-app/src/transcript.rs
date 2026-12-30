//! The conversation: its items and how each one renders.

use agentex_core::codex::generated;
use std::ops::Range;
use std::time::Duration;

use gpui_kit::component::{Icon, spinner::Spinner};

use super::*;
use crate::icons::Lucide;
use crate::style::{IconSize, Palette};

pub(crate) struct StatusItem {
    pub id: u64,
    pub report: agentex_core::status::StatusReport,
}

pub(crate) enum Item {
    User {
        text: SharedString,
        images: Vec<Arc<Image>>,
        /// The checkpoint this prompt started, if it can be rewound to.
        checkpoint: Option<u32>,
        /// How long the turn it started ran; `None` for one still running or
        /// loaded from a saved session.
        elapsed: Option<Duration>,
        /// Whether the turn's work shows instead of "Worked for …".
        show_work: bool,
    },
    Assistant {
        view: Entity<TextViewState>,
        /// The markdown, for Copy.
        text: String,
    },
    Thinking {
        text: String,
        expanded: bool,
    },
    Tool {
        id: String,
        name: String,
        summary: String,
        /// For write/edit: what the call changes.
        diff: Box<Option<DiffView>>,
        output: Option<(String, bool)>,
        /// Computed once when a result arrives: (folded preview, line count).
        output_view: Box<Option<(String, usize)>>,
        /// An opened row still folds long output until Show all is pressed.
        output_expanded: bool,
        full_output: Option<PathBuf>,
        output_total: Option<usize>,
        full_text: Option<String>,
        full_shown_lines: Option<usize>,
        full_load_pending: bool,
        /// Output streamed while the call runs; cleared when it ends.
        live: String,
        expanded: bool,
    },
    Error(String),
    Notice(String),
    /// Live status computed locally, never a model message or saved history.
    Status(StatusItem),
}

impl Item {
    /// A prompt as a message the user sent while a turn ran.
    pub(crate) fn user(text: String, images: Vec<Arc<Image>>) -> Self {
        Item::User {
            text: text.into(),
            images,
            checkpoint: None,
            elapsed: None,
            show_work: false,
        }
    }
}

/// What the turns of a transcript's agent are doing: set by
/// [`apply`] from its events.
#[derive(Default)]
pub(crate) struct Live {
    pub(crate) running: bool,
    /// Whether the running turn hit an error, for its notice.
    pub(crate) failed: bool,
    /// When the running turn started, for "Worked for …".
    pub(crate) started: Option<std::time::Instant>,
}

/// What `apply` changed in `items`, so `TranscriptCache` can update
/// incrementally without rebuilding completed turns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptChange {
    None,
    /// An existing item at `ix` changed in place (height may have changed,
    /// layout structure did not).
    ItemChanged(usize),
    /// A tool result arrived at `ix` (may change `tool_in_flight` or emit a worktree card).
    ToolResult(usize),
    /// Structural change in the active tail (push, pop, TurnStarted/TurnEnded).
    TailChanged,
}

/// The last message shows how long the agent worked on it, since `started`.
pub(crate) fn set_elapsed(items: &mut [Item], started: std::time::Instant) {
    if let Some(Item::User { elapsed, .. }) = items
        .iter_mut()
        .rev()
        .find(|i| matches!(i, Item::User { .. }))
        && elapsed.is_none()
    {
        *elapsed = Some(started.elapsed());
    }
}

/// Applies the events that make a transcript to its `items` and `live`
/// state. Other events (cards, usage, rewinds…) are the caller's.
pub(crate) fn apply(
    items: &mut Vec<Item>,
    live: &mut Live,
    ev: &AgentEvent,
    cx: &mut App,
) -> TranscriptChange {
    match ev {
        AgentEvent::TurnStarted => {
            live.running = true;
            live.failed = false;
            live.started.get_or_insert_with(std::time::Instant::now);
            TranscriptChange::TailChanged
        }
        AgentEvent::TurnEnded => {
            live.running = false;
            if let Some(started) = live.started.take() {
                set_elapsed(items, started);
            }
            TranscriptChange::TailChanged
        }
        AgentEvent::TextDelta(t) => match items.last_mut() {
            Some(Item::Assistant { view, text }) => {
                text.push_str(t);
                view.update(cx, |s, cx| crate::prose::append(s, text, t, cx));
                TranscriptChange::ItemChanged(items.len() - 1)
            }
            _ => {
                let view = cx.new(|cx| crate::prose::view(t, cx));
                items.push(Item::Assistant {
                    view,
                    text: t.clone(),
                });
                TranscriptChange::TailChanged
            }
        },
        AgentEvent::ThinkingDelta(t) => match items.last_mut() {
            Some(Item::Thinking { text, .. }) => {
                text.push_str(t);
                TranscriptChange::ItemChanged(items.len() - 1)
            }
            _ => {
                items.push(Item::Thinking {
                    text: t.clone(),
                    expanded: false,
                });
                TranscriptChange::TailChanged
            }
        },
        AgentEvent::ToolCall {
            id,
            name,
            summary,
            diff,
            ..
        } => {
            let diff = diff.as_deref().and_then(|d| DiffView::new(d, true, cx));
            items.push(Item::Tool {
                id: id.clone(),
                name: name.clone(),
                summary: summary.clone(),
                diff: Box::new(diff),
                output: None,
                output_view: Box::new(None),
                output_expanded: false,
                full_output: None,
                output_total: None,
                full_text: None,
                full_shown_lines: None,
                full_load_pending: false,
                live: String::new(),
                expanded: false,
            });
            TranscriptChange::TailChanged
        }
        AgentEvent::ToolOutput { id, text } => {
            for (ix, item) in items.iter_mut().enumerate().rev() {
                if let Item::Tool { id: tid, live, .. } = item
                    && tid == id
                {
                    live.push_str(text);
                    if live.len() > MAX_LIVE_BYTES {
                        let mut cut = live.len() - MAX_LIVE_BYTES;
                        while !live.is_char_boundary(cut) {
                            cut += 1;
                        }
                        live.drain(..cut);
                    }
                    return TranscriptChange::ItemChanged(ix);
                }
            }
            TranscriptChange::None
        }
        AgentEvent::ToolResult {
            id,
            content,
            is_error,
            full_output,
            total_lines,
        } => {
            for (ix, item) in items.iter_mut().enumerate().rev() {
                if let Item::Tool {
                    id: tid,
                    output,
                    output_view,
                    output_expanded,
                    full_output: saved_output,
                    output_total,
                    full_text,
                    full_shown_lines,
                    full_load_pending,
                    live,
                    expanded,
                    ..
                } = item
                    && tid == id
                {
                    let content = display_output(&agentex_core::agent::unframe_handback(content));
                    **output_view = Some((
                        output_preview_tail(&content, *total_lines),
                        content.lines().count(),
                    ));
                    *output = Some((content, *is_error));
                    *saved_output = full_output.clone();
                    *output_total = *total_lines;
                    *full_text = None;
                    *full_shown_lines = None;
                    *full_load_pending = false;
                    *live = String::new();
                    *expanded = false;
                    *output_expanded = false;
                    return TranscriptChange::ToolResult(ix);
                }
            }
            TranscriptChange::None
        }
        AgentEvent::Notice(n) => {
            items.push(Item::Notice(n.clone()));
            TranscriptChange::TailChanged
        }
        AgentEvent::Retrying {
            attempt,
            max,
            delay,
            reason,
        } => {
            // The request starts over; drop what it had streamed.
            while matches!(
                items.last(),
                Some(Item::Assistant { .. } | Item::Thinking { .. })
            ) {
                items.pop();
            }
            items.push(Item::Notice(format!(
                "Retrying ({attempt}/{max}) in {:.1}s — {}",
                delay.as_secs_f32(),
                reason
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(200)
                    .collect::<String>()
            )));
            TranscriptChange::TailChanged
        }
        AgentEvent::Error(e) => {
            live.failed |= live.running;
            items.push(Item::Error(e.clone()));
            TranscriptChange::TailChanged
        }
        AgentEvent::Compacted { summarized, kept } => {
            items.push(Item::Notice(format!(
                "Context compacted: {summarized} earlier messages summarized, {kept} kept"
            )));
            TranscriptChange::TailChanged
        }
        _ => TranscriptChange::None,
    }
}

/// How an image shows in the app.
pub(crate) fn preview(source: &ImageSource) -> Option<Arc<Image>> {
    let format = ImageFormat::from_mime_type(source.media_type())?;
    Some(Arc::new(Image::from_bytes(format, source.bytes().ok()?)))
}

/// A parsed unified diff, ready to render.
pub(crate) struct DiffView {
    pub(crate) state: Entity<DiffState>,
    /// Approximate rendered rows, to size the (self-scrolling) diff element.
    pub(crate) rows: usize,
    pub(crate) added: usize,
    pub(crate) removed: usize,
    /// Off for diffs rebuilt from saved calls, whose line numbers are relative.
    pub(crate) line_numbers: bool,
}

/// Streamed output kept per running call; only its end is shown.
pub(crate) const MAX_LIVE_BYTES: usize = 16 * 1024;
/// Lines of streamed output shown under a running call.
pub(crate) const LIVE_LINES: usize = 12;

/// Rows shown before a diff scrolls inside its own box.
pub(crate) const MAX_DIFF_ROWS: usize = 24;

impl DiffView {
    /// `None` for an empty or unparsable patch.
    pub(crate) fn new(patch: &str, line_numbers: bool, cx: &mut App) -> Option<Self> {
        let files = DiffFile::parse(patch).ok()?;
        let file = files.first()?;
        if !file.has_changes() {
            return None;
        }
        let (added, removed) = (file.additions(), file.deletions());
        // The two ---/+++ lines stand in for the file header row.
        let rows = patch.lines().count();
        let state = cx.new(|cx| DiffState::new(files, cx));
        Some(Self {
            state,
            rows,
            added,
            removed,
            line_numbers,
        })
    }

    pub(crate) fn render(&self, cx: &App) -> impl IntoElement + use<> {
        let row = cx.theme().mono_font_size * 1.6;
        div()
            .w_full()
            .h(row * self.rows.min(MAX_DIFF_ROWS) as f32 + px(12.))
            .rounded(style::RADIUS_MD)
            .overflow_hidden()
            .bg(style::palette(cx).sunken)
            .border_1()
            .border_color(cx.theme().border)
            .child(
                Diff::new(&self.state)
                    .line_number(self.line_numbers)
                    .sticky_header(false)
                    .size_full(),
            )
    }
}

/// What an item is, for laying out the transcript.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    User,
    Assistant,
    Thinking,
    Generated,
    Tool,
    Error,
    Notice,
}

impl Item {
    pub(crate) fn kind(&self) -> Kind {
        match self {
            Item::User { .. } => Kind::User,
            Item::Assistant { .. } => Kind::Assistant,
            Item::Thinking { .. } => Kind::Thinking,
            Item::Tool { name, .. } if name == generated::TOOL => Kind::Generated,
            Item::Tool { .. } => Kind::Tool,
            Item::Error(_) => Kind::Error,
            Item::Notice(_) => Kind::Notice,
            Item::Status(_) => Kind::Notice,
        }
    }
}

/// One line of the laid-out transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Row {
    Item(usize),
    /// Two or more tool calls in a row, with the thoughts between them,
    /// under one summary line ("Explored 2 items, Ran 2 commands").
    Tools(Range<usize>),
    /// What a finished turn did before its answer, behind "Worked for …".
    Work {
        user: usize,
        range: Range<usize>,
    },
}

/// One visible row in the virtualized transcript list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DisplayRow {
    Row(Row),
    /// Card of a worktree chat emitted at the end of the turn that started
    /// it or sent it a follow-up, storing the `Item::Tool` index that
    /// produced it.
    WorktreeCard(usize),
    /// The "Working…" spinner row while the turn is running with no tool in flight.
    Working,
}

/// What changed in [`TranscriptCache`] during a sync, so `ListState` can apply
/// the minimal reset, splice, or per-row remeasurement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TranscriptSync {
    /// If `Some(count)`, the whole list was rebuilt and `ListState` should reset to `count`.
    pub(crate) reset: Option<usize>,
    /// If `Some((old_range, new_count))`, splice that range in `ListState`.
    pub(crate) splice: Option<(Range<usize>, usize)>,
    /// Row indices whose rendered height may have changed.
    pub(crate) remeasure: Vec<usize>,
    /// Whether all rows need remeasurement (without changing row count).
    pub(crate) remeasure_all: bool,
}

/// Incremental transcript row cache: keeps completed turns frozen so streaming
/// deltas only touch the active tail or remeasure the single changing row.
#[derive(Default)]
pub(crate) struct TranscriptCache {
    kinds: Vec<Kind>,
    rows: Vec<DisplayRow>,
    /// Start index in `items` of the last turn (last `Kind::User`, or `0`).
    tail_item_start: usize,
    /// Start index in `rows` corresponding to `tail_item_start`.
    tail_row_start: usize,
    running: bool,
    dirty_all: bool,
    dirty_tail: bool,
    remeasure_items: Vec<usize>,
    remeasure_work_users: Vec<usize>,
    remeasure_all: bool,
}

impl TranscriptCache {
    pub(crate) fn rows(&self) -> &[DisplayRow] {
        &self.rows
    }

    pub(crate) fn kinds(&self) -> &[Kind] {
        &self.kinds
    }

    pub(crate) fn row_count(&self) -> usize {
        self.rows.len()
    }

    #[cfg(test)]
    pub(crate) fn tail_starts(&self) -> (usize, usize) {
        (self.tail_item_start, self.tail_row_start)
    }

    pub(crate) fn invalidate_all(&mut self) {
        self.dirty_all = true;
    }

    pub(crate) fn note_change(&mut self, change: TranscriptChange) {
        match change {
            TranscriptChange::None => {}
            TranscriptChange::ItemChanged(ix) => self.mark_item_changed(ix),
            TranscriptChange::ToolResult(ix) => {
                if ix < self.tail_item_start {
                    self.dirty_all = true;
                } else {
                    self.dirty_tail = true;
                    self.mark_item_changed(ix);
                }
            }
            TranscriptChange::TailChanged => self.dirty_tail = true,
        }
    }

    pub(crate) fn mark_item_changed(&mut self, ix: usize) {
        if self.remeasure_items.last() != Some(&ix) {
            self.remeasure_items.push(ix);
        }
    }

    pub(crate) fn mark_work_changed(&mut self, user_ix: usize) {
        if self.remeasure_work_users.last() != Some(&user_ix) {
            self.remeasure_work_users.push(user_ix);
        }
    }

    #[allow(dead_code)]
    pub(crate) fn mark_all_remeasure(&mut self) {
        self.remeasure_all = true;
    }

    /// Synchronizes `self` with `items` and `running`, returning the minimal
    /// delta to apply to `ListState`.
    pub(crate) fn sync(&mut self, items: &[Item], running: bool) -> TranscriptSync {
        let mut out = TranscriptSync::default();

        // Full rebuild when explicitly invalidated, or when items shrank before
        // the active tail (e.g. direct replacement in tests or rewind/fork).
        if self.dirty_all || items.len() < self.tail_item_start {
            self.kinds.clear();
            self.kinds.extend(items.iter().map(Item::kind));
            self.rows.clear();
            self.tail_item_start = 0;
            self.tail_row_start = 0;
            self.append_turns(items, 0, running);
            self.running = running;
            self.dirty_all = false;
            self.dirty_tail = false;
            self.remeasure_items.clear();
            self.remeasure_work_users.clear();
            self.remeasure_all = false;
            out.reset = Some(self.rows.len());
            return out;
        }

        // Incremental tail rebuild when items were pushed/popped in the tail,
        // `running` toggled, or a tail tool result arrived.
        let structural =
            self.dirty_tail || items.len() != self.kinds.len() || running != self.running;
        if structural {
            let old_len = self.rows.len();
            let old_tail_row_start = self.tail_row_start;

            self.kinds.truncate(self.tail_item_start);
            self.kinds
                .extend(items[self.tail_item_start..].iter().map(Item::kind));

            let mut new_tail = Vec::new();
            let (new_tail_item_start, new_tail_row_offset) = build_turns(
                &self.kinds,
                items,
                self.tail_item_start,
                running,
                &mut new_tail,
            );

            let old_tail = &self.rows[old_tail_row_start..];
            let common = old_tail
                .iter()
                .zip(&new_tail)
                .take_while(|(a, b)| a == b)
                .count();

            let splice_start = old_tail_row_start + common;
            let new_suffix_len = new_tail.len() - common;

            self.rows.truncate(old_tail_row_start);
            self.rows.extend(new_tail);
            self.tail_item_start = new_tail_item_start;
            self.tail_row_start = old_tail_row_start + new_tail_row_offset;
            self.running = running;
            self.dirty_tail = false;

            if splice_start < old_len || new_suffix_len > 0 {
                out.splice = Some((splice_start..old_len, new_suffix_len));
                // The last row carries bottom padding (`pb_6`). When rows are
                // appended or trimmed right after the previous/new last row,
                // remeasure that boundary row so its padding updates.
                if old_len > 0 && self.rows.len() > old_len && splice_start == old_len {
                    push_unique(&mut out.remeasure, old_len - 1);
                } else if !self.rows.is_empty()
                    && self.rows.len() < old_len
                    && splice_start == self.rows.len()
                {
                    push_unique(&mut out.remeasure, self.rows.len() - 1);
                }
            }
        }

        if self.remeasure_all {
            self.remeasure_all = false;
            self.remeasure_items.clear();
            self.remeasure_work_users.clear();
            out.remeasure_all = true;
            return out;
        }

        let spliced_from = out.splice.as_ref().map(|(r, _)| r.start);
        for item_ix in std::mem::take(&mut self.remeasure_items) {
            if let Some(row_ix) = self.row_index_for_item(item_ix)
                && spliced_from.is_none_or(|start| row_ix < start)
            {
                push_unique(&mut out.remeasure, row_ix);
            }
        }
        for user_ix in std::mem::take(&mut self.remeasure_work_users) {
            if let Some(row_ix) = self.row_index_for_work(user_ix)
                && spliced_from.is_none_or(|start| row_ix < start)
            {
                push_unique(&mut out.remeasure, row_ix);
            }
        }
        out
    }

    fn append_turns(&mut self, items: &[Item], from: usize, running: bool) {
        let base_row = self.rows.len();
        let (tail_item, tail_row_offset) =
            build_turns(&self.kinds, items, from, running, &mut self.rows);
        self.tail_item_start = tail_item;
        self.tail_row_start = base_row + tail_row_offset;
    }

    /// Finds the `DisplayRow` index that renders `item_ix`.
    pub(crate) fn row_index_for_item(&self, item_ix: usize) -> Option<usize> {
        // Fast path for streaming deltas in the active tail.
        if item_ix >= self.tail_item_start {
            for row_ix in (self.tail_row_start..self.rows.len()).rev() {
                if row_contains_item(&self.rows[row_ix], item_ix) {
                    return Some(row_ix);
                }
            }
        }
        for (row_ix, row) in self.rows.iter().enumerate() {
            if row_contains_item(row, item_ix) {
                return Some(row_ix);
            }
        }
        None
    }

    /// Finds the `DisplayRow::Row(Row::Work { user, .. })` index for `user_ix`.
    pub(crate) fn row_index_for_work(&self, user_ix: usize) -> Option<usize> {
        self.rows.iter().position(
            |row| matches!(row, DisplayRow::Row(Row::Work { user, .. }) if *user == user_ix),
        )
    }
}

fn push_unique(vec: &mut Vec<usize>, value: usize) {
    if !vec.contains(&value) {
        vec.push(value);
    }
}

fn row_contains_item(row: &DisplayRow, item_ix: usize) -> bool {
    match row {
        DisplayRow::Row(Row::Item(ix)) => *ix == item_ix,
        DisplayRow::Row(Row::Tools(range)) | DisplayRow::Row(Row::Work { range, .. }) => {
            range.contains(&item_ix)
        }
        DisplayRow::WorktreeCard(_) | DisplayRow::Working => false,
    }
}

/// Whether a tool call in the latest turn is waiting for its result.
pub(crate) fn tool_in_flight(items: &[Item]) -> bool {
    items
        .iter()
        .rev()
        .take_while(|item| !matches!(item, Item::User { .. }))
        .any(|item| matches!(item, Item::Tool { output: None, .. }))
}

/// Lays out `items[from..]` into `out`, returning `(tail_item_start, tail_row_offset)`
/// relative to `out`'s length at entry.
fn build_turns(
    kinds: &[Kind],
    items: &[Item],
    from: usize,
    running: bool,
    out: &mut Vec<DisplayRow>,
) -> (usize, usize) {
    let base = out.len();
    let mut tail_item_start = from;
    let mut tail_row_offset = 0;

    let first_user = kinds[from..]
        .iter()
        .position(|k| *k == Kind::User)
        .map_or(kinds.len(), |p| from + p);

    if first_user > from {
        for row in group(kinds, from..first_user) {
            out.push(DisplayRow::Row(row));
        }
        append_worktree_cards(items, from..first_user, out);
    }

    let mut user = first_user;
    while user < kinds.len() {
        let end = kinds[user + 1..]
            .iter()
            .position(|k| *k == Kind::User)
            .map_or(kinds.len(), |p| user + 1 + p);
        if end == kinds.len() {
            tail_item_start = user;
            tail_row_offset = out.len() - base;
        }
        out.push(DisplayRow::Row(Row::Item(user)));
        let body = user + 1..end;
        if running && end == kinds.len() {
            for row in group(kinds, body) {
                out.push(DisplayRow::Row(row));
            }
        } else {
            let mut answer = end;
            while answer > body.start
                && matches!(
                    kinds[answer - 1],
                    Kind::Assistant | Kind::Error | Kind::Notice | Kind::Generated
                )
            {
                answer -= 1;
            }
            let work = body.start..answer;
            if !kinds[work.clone()].contains(&Kind::Generated)
                && kinds[work.clone()]
                    .iter()
                    .any(|k| matches!(k, Kind::Tool | Kind::Thinking))
            {
                out.push(DisplayRow::Row(Row::Work { user, range: work }));
            } else {
                for row in group(kinds, work) {
                    out.push(DisplayRow::Row(row));
                }
            }
            for ix in answer..end {
                out.push(DisplayRow::Row(Row::Item(ix)));
            }
        }
        append_worktree_cards(items, user..end, out);
        user = end;
    }

    if running && !tool_in_flight(items) {
        out.push(DisplayRow::Working);
    }

    (tail_item_start, tail_row_offset)
}

fn append_worktree_cards(items: &[Item], range: Range<usize>, out: &mut Vec<DisplayRow>) {
    for ix in range {
        if crate::worktree_chat::started_by(&items[ix]).is_some()
            || crate::follow_up::sent_by(&items[ix]).is_some()
        {
            out.push(DisplayRow::WorktreeCard(ix));
        }
    }
}

/// Lays out the transcript as ZCode does: each finished turn folds the work
/// before its answer under its prompt, and runs of tool calls fold into a
/// summary line. The turn still running stays open.
#[cfg(test)]
pub(crate) fn layout(kinds: &[Kind], running: bool) -> Vec<Row> {
    let first_user = kinds
        .iter()
        .position(|k| *k == Kind::User)
        .unwrap_or(kinds.len());
    let mut rows = group(kinds, 0..first_user);
    let mut user = first_user;
    while user < kinds.len() {
        let end = kinds[user + 1..]
            .iter()
            .position(|k| *k == Kind::User)
            .map_or(kinds.len(), |p| user + 1 + p);
        rows.push(Row::Item(user));
        let body = user + 1..end;
        if running && end == kinds.len() {
            rows.extend(group(kinds, body));
        } else {
            // The answer: the text (and errors, notices) after the last
            // tool call or thought.
            let mut answer = end;
            while answer > body.start
                && matches!(
                    kinds[answer - 1],
                    Kind::Assistant | Kind::Error | Kind::Notice | Kind::Generated
                )
            {
                answer -= 1;
            }
            let work = body.start..answer;
            if !kinds[work.clone()].contains(&Kind::Generated)
                && kinds[work.clone()]
                    .iter()
                    .any(|k| matches!(k, Kind::Tool | Kind::Thinking))
            {
                rows.push(Row::Work { user, range: work });
            } else {
                rows.extend(group(kinds, work));
            }
            rows.extend((answer..end).map(Row::Item));
        }
        user = end;
    }
    rows
}

/// The items of `range`, with runs holding two or more tool calls folded.
pub(crate) fn group(kinds: &[Kind], range: Range<usize>) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut i = range.start;
    while i < range.end {
        if !matches!(kinds[i], Kind::Tool | Kind::Thinking) {
            rows.push(Row::Item(i));
            i += 1;
            continue;
        }
        let mut j = i;
        while j < range.end && matches!(kinds[j], Kind::Tool | Kind::Thinking) {
            j += 1;
        }
        if kinds[i..j].iter().filter(|k| **k == Kind::Tool).count() >= 2 {
            rows.push(Row::Tools(i..j));
        } else {
            rows.extend((i..j).map(Row::Item));
        }
        i = j;
    }
    rows
}

/// "Explored 2 items, Ran 2 commands, Edited 1 file" for these tool calls.
pub(crate) fn summarize_tools<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    // (count, singular, plural), in the order ZCode lists them.
    let mut counts = [
        (0, "Explored 1 item", "Explored {} items"),
        (0, "Ran 1 command", "Ran {} commands"),
        (0, "Edited 1 file", "Edited {} files"),
        (0, "Searched the web once", "Searched the web {} times"),
        (0, "Ran 1 agent", "Ran {} agents"),
        (0, "Used 1 tool", "Used {} tools"),
    ];
    for name in names {
        let at = match name {
            "read" | "glob" | "grep" | "bash_output" => 0,
            "bash" => 1,
            "edit" | "write" => 2,
            "web_fetch" | "web_search" => 3,
            tools::AGENT_TOOL => 4,
            _ => 5,
        };
        counts[at].0 += 1;
    }
    counts
        .iter()
        .filter(|(n, ..)| *n > 0)
        .map(|(n, one, many)| {
            if *n == 1 {
                one.to_string()
            } else {
                many.replace("{}", &n.to_string())
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// "43s", "2m 5s", "1h 3m".
pub(crate) fn duration_label(d: Duration) -> String {
    let secs = d.as_secs();
    match secs {
        0..60 => format!("{}s", secs.max(1)),
        60..3600 => format!("{}m {}s", secs / 60, secs % 60),
        _ => format!("{}h {}m", secs / 3600, secs % 3600 / 60),
    }
}

/// How a tool call reads in its row: the verb ZCode puts before it.
fn tool_verb(name: &str, done: bool) -> &str {
    let (past, now) = match name {
        generated::TOOL => ("Generated image", "Generating image"),
        "read" => ("Read", "Reading"),
        "write" => ("Wrote", "Writing"),
        "edit" => ("Edited", "Editing"),
        "bash" => ("Ran", "Running"),
        "bash_output" => ("Read output", "Reading output"),
        "kill_shell" => ("Stopped", "Stopping"),
        "glob" | "grep" => ("Searched", "Searching"),
        "web_fetch" => ("Fetched", "Fetching"),
        "web_search" => ("Searched the web", "Searching the web"),
        "todo_write" => ("Updated todos", "Updating todos"),
        "project_status" => ("Read project status", "Reading project status"),
        "follow_up_worktree" => ("Sent a follow-up", "Sending a follow-up"),
        tools::AGENT_TOOL => ("Agent", "Agent"),
        "skill" => ("Used skill", "Using skill"),
        "ask_user_question" => ("Asked", "Asking"),
        "enter_plan_mode" => ("Entered plan mode", "Entering plan mode"),
        "exit_plan_mode" => ("Proposed a plan", "Proposing a plan"),
        other if agentex_core::artifacts::is_tool(other) => ("Artifact", "Artifact"),
        other => (other, other),
    };
    if done { past } else { now }
}

/// The icon of a file by its extension. Drawn in `muted`: chrome carries no
/// colour, only code and status do.
fn file_icon(path: &str) -> Lucide {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "json" | "toml" | "yaml" | "yml" | "lock" => Lucide::Braces,
        "md" | "mdx" | "txt" => Lucide::FileText,
        "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "go" | "html" | "css"
        | "scss" | "swift" | "kt" | "java" | "c" | "h" | "cpp" | "sh" => Lucide::FileCode,
        _ => Lucide::File,
    }
}

/// The open conversation's list. A view of its own, drawn from GPUI's cache
/// unless the app or something in the list changed: what moves around it (a
/// turning mark, the prompt's cursor) redraws the app, and not its rows.
pub(crate) struct TranscriptView {
    app: WeakEntity<AgentexApp>,
    #[cfg(test)]
    pub(crate) renders: usize,
}

impl TranscriptView {
    pub(crate) fn new(cx: &mut Context<AgentexApp>) -> Entity<Self> {
        let app = cx.entity();
        cx.new(|cx| {
            cx.observe(&app, |_, _, cx| cx.notify()).detach();
            Self {
                app: app.downgrade(),
                #[cfg(test)]
                renders: 0,
            }
        })
    }
}

impl Render for TranscriptView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        let transcript = div().id("transcript").relative().size_full();
        let Some(app) = self.app.upgrade() else {
            return transcript.into_any_element();
        };
        let scroll = app.read(cx).scroll.clone();
        transcript
            .child(
                list(scroll.clone(), move |row_ix, window, cx| {
                    app.update(cx, |this, cx| {
                        this.render_transcript_row(row_ix, window, cx)
                    })
                })
                .size_full(),
            )
            .vertical_scrollbar(&scroll)
            .into_any_element()
    }
}

impl AgentexApp {
    /// Renders one row of the virtualized transcript list, centered within the
    /// reading column with vertical spacing matching the original `py_6`/`gap_5`.
    pub(crate) fn render_transcript_row(
        &self,
        row_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let conv = self.conv();
        let rows = conv.transcript.rows();
        let row_count = rows.len();
        let Some(display_row) = rows.get(row_ix).cloned() else {
            return div().into_any_element();
        };
        let content = match display_row {
            DisplayRow::Row(row) => self.render_row(row, conv.transcript.kinds(), window, cx),
            DisplayRow::WorktreeCard(ix) => {
                if let Some(started) = conv
                    .items
                    .get(ix)
                    .and_then(crate::worktree_chat::started_by)
                {
                    self.render_worktree_card(ix, started, cx)
                } else if let Some(sent) = conv.items.get(ix).and_then(crate::follow_up::sent_by) {
                    self.render_follow_up_card(ix, sent, cx)
                } else {
                    div().into_any_element()
                }
            }
            DisplayRow::Working => {
                let p = style::palette(cx);
                h_flex()
                    .gap_2()
                    .text_sm()
                    .text_color(p.faint)
                    .child(Spinner::new().small().color(p.faint))
                    .child("Working…")
                    .into_any_element()
            }
        };
        div()
            .w_full()
            .flex()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .max_w(style::CONTENT_WIDTH + px(64.))
                    .px_8()
                    .when(row_ix == 0, |d| d.pt_6())
                    .when(row_ix > 0, |d| d.pt_5())
                    .when(row_ix + 1 == row_count, |d| d.pb_6())
                    .child(content),
            )
            .into_any_element()
    }

    fn set_rewind_menu(&mut self, menu: Option<u32>) {
        let conv = self.conv_mut();
        let prev = conv.rewind_menu;
        if prev == menu {
            return;
        }
        conv.rewind_menu = menu;
        for target in [prev, menu].into_iter().flatten() {
            if let Some(ix) = conv.items.iter().position(
                |item| matches!(item, Item::User { checkpoint: Some(c), .. } if *c == target),
            ) {
                conv.transcript.mark_item_changed(ix);
            }
        }
    }

    fn render_row(
        &self,
        row: Row,
        kinds: &[Kind],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match row {
            Row::Item(ix) => self.render_item(ix, &self.conv().items[ix], window, cx),
            Row::Tools(range) => self.render_tool_group(range, window, cx),
            Row::Work { user, range } => self.render_work(user, range, kinds, window, cx),
        }
    }

    /// "Worked for 43s ›" over a finished turn's work, which a click opens.
    fn render_work(
        &self,
        user: usize,
        range: Range<usize>,
        kinds: &[Kind],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = style::palette(cx);
        let (elapsed, open) = match &self.conv().items[user] {
            Item::User {
                elapsed, show_work, ..
            } => (*elapsed, *show_work),
            _ => (None, false),
        };
        let label = match elapsed {
            Some(d) => format!("Worked for {}", duration_label(d)),
            None => {
                let steps = kinds[range.clone()]
                    .iter()
                    .filter(|k| **k == Kind::Tool)
                    .count();
                match steps {
                    0 => "Thought it through".to_string(),
                    1 => "Worked through 1 step".to_string(),
                    n => format!("Worked through {n} steps"),
                }
            }
        };
        let header = h_flex()
            .id(("work", user))
            .w_full()
            .gap_1()
            .pb_2()
            .border_b_1()
            .border_color(p.hairline)
            .cursor_pointer()
            .text_sm()
            .text_color(p.muted)
            .hover(|d| d.text_color(p.ink))
            .child(label)
            .child(
                Icon::new(if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .small(),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                let conv = this.conv_mut();
                if let Some(Item::User { show_work, .. }) = conv.items.get_mut(user) {
                    *show_work = !*show_work;
                    conv.transcript.mark_work_changed(user);
                    cx.notify();
                }
            }));
        v_flex()
            .w_full()
            .gap_3()
            .child(header)
            .when(open, |col| {
                col.children(
                    group(kinds, range)
                        .into_iter()
                        .map(|row| self.render_row(row, kinds, window, cx)),
                )
            })
            .into_any_element()
    }

    /// A run of tool calls: its summary line, and the calls under a guide
    /// line when open. The run still going stays open.
    fn render_tool_group(
        &self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = style::palette(cx);
        let start = range.start;
        let items = &self.conv().items;
        let live = self.conv().running && range.end == items.len();
        let open = live || self.conv().expanded_groups.contains(&start);
        let summary = summarize_tools(items[range.clone()].iter().filter_map(|i| match i {
            Item::Tool { name, .. } => Some(name.as_str()),
            _ => None,
        }));
        let failed = items[range.clone()].iter().any(|i| {
            matches!(
                i,
                Item::Tool {
                    output: Some((_, true)),
                    ..
                }
            )
        });
        v_flex()
            .w_full()
            .gap_2()
            .child(
                h_flex()
                    .id(("tools", start))
                    .gap_2()
                    .cursor_pointer()
                    .text_sm()
                    .text_color(p.muted)
                    .hover(|d| d.text_color(p.ink))
                    .child(Icon::new(Lucide::Terminal).medium())
                    .child(summary)
                    .when(failed && !open, |row| {
                        row.child(
                            Icon::new(IconName::CircleAlert)
                                .small()
                                .text_color(cx.theme().danger),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let conv = this.conv_mut();
                        if !conv.expanded_groups.remove(&start) {
                            conv.expanded_groups.insert(start);
                        }
                        conv.transcript.mark_item_changed(start);
                        cx.notify();
                    })),
            )
            .when(open, |col| {
                col.child(
                    v_flex()
                        .ml(px(7.))
                        .pl_4()
                        .gap_2()
                        .border_l_1()
                        .border_color(p.hairline)
                        .children(range.map(|ix| self.render_item(ix, &items[ix], window, cx))),
                )
            })
            .into_any_element()
    }

    pub(crate) fn render_item(
        &self,
        ix: usize,
        item: &Item,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = style::palette(cx);
        match item {
            Item::User {
                text,
                images,
                checkpoint,
                ..
            } => match agentex_core::continuation::parse_message(text) {
                Some((task, then)) => crate::continuation::render_message(task, then, &p),
                None => self.render_user(ix, text, images, *checkpoint, &p, cx),
            },
            Item::Assistant { view, text } => {
                let group = SharedString::from(format!("assistant-{ix}"));
                let copy = text.clone();
                v_flex()
                    .w_full()
                    .gap_1()
                    .group(group.clone())
                    .child(
                        div()
                            .text_color(p.ink_2)
                            .text_size(style::PROSE.size)
                            .line_height(style::PROSE.line)
                            .child(
                                mermaid::text_view(view)
                                    .style(style::text_view_style(&p))
                                    .selectable(true),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_0p5()
                            .invisible()
                            .group_hover(group, |s| s.visible())
                            .child(
                                sidebar::icon_button(("copy-answer", ix), IconName::Copy, "Copy")
                                    .size(style::ROW_BUTTON)
                                    .rounded(style::RADIUS_SM)
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy.clone(),
                                        ))
                                    }),
                            ),
                    )
                    .into_any_element()
            }
            Item::Thinking { text, expanded } => v_flex()
                .id(("thinking", ix))
                .w_full()
                .gap_1()
                .cursor_pointer()
                .child(
                    h_flex()
                        .gap_2()
                        .text_sm()
                        .child(div().flex_none().text_color(p.muted).child("Thought"))
                        .when(!*expanded, |row| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(p.faint)
                                    .child(text.trim().lines().next().unwrap_or("").to_string()),
                            )
                        }),
                )
                .when(*expanded, |col| {
                    col.child(
                        div()
                            .text_sm()
                            .italic()
                            .text_color(p.muted)
                            .child(text.trim().to_string()),
                    )
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let conv = this.conv_mut();
                    if let Some(Item::Thinking { expanded, .. }) = conv.items.get_mut(ix) {
                        *expanded = !*expanded;
                        conv.transcript.mark_item_changed(ix);
                        cx.notify();
                    }
                }))
                .into_any_element(),
            Item::Tool {
                id: call_id,
                name,
                summary,
                diff,
                output,
                output_view,
                output_expanded,
                full_output: _,
                output_total,
                full_text,
                full_shown_lines,
                full_load_pending,
                live,
                expanded,
                ..
            } => {
                let theme = cx.theme();
                let failed = matches!(output, Some((_, true)));
                let verb_color = if failed { theme.danger } else { p.muted };
                let file = file_tool(name);
                let done = output.is_some() || !self.conv().running;
                let mut row = h_flex()
                    .id(("tool", ix))
                    .w_full()
                    .gap_2()
                    .cursor_pointer()
                    .text_sm()
                    .child(
                        div()
                            .flex_none()
                            .text_color(verb_color)
                            .child(tool_verb(name, done).to_string()),
                    );
                if file {
                    let icon = file_icon(summary);
                    let path = PathBuf::from(summary);
                    let hint = if images::is_image_path(&path) {
                        "Preview image"
                    } else {
                        "Open in the side pane"
                    };
                    row = row
                        .child(Icon::new(icon).medium().text_color(p.muted))
                        .child(
                            div()
                                .id(("tool-path", ix))
                                .min_w_0()
                                .truncate()
                                .hover(|d| d.underline())
                                .tooltip(move |window, cx| Tooltip::new(hint).build(window, cx))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.open_file(&path, window, cx);
                                }))
                                .child(summary.clone()),
                        );
                } else if !summary.is_empty() {
                    row = row.child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(p.faint)
                            .when(name == "bash", |d| {
                                d.font_family(theme.mono_font_family.clone())
                            })
                            .child(summary.clone()),
                    );
                }
                if let Some(d) = &**diff {
                    row = row
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(theme.success)
                                .child(format!("+{}", d.added)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(theme.danger)
                                .child(format!("−{}", d.removed)),
                        );
                }
                if !done {
                    row = row.child(Spinner::new().small().color(p.faint));
                }
                let toggle = move |this: &mut Self, cx: &mut Context<Self>| {
                    let conv = this.conv_mut();
                    if let Some(Item::Tool { expanded, .. }) = conv.items.get_mut(ix) {
                        *expanded = !*expanded;
                        conv.transcript.mark_item_changed(ix);
                        cx.notify();
                    }
                };
                let row = row.on_click(cx.listener(move |this, _, _, cx| toggle(this, cx)));
                let mut col = v_flex().w_full().gap_1().child(row);
                if let Some(path) = image_path(item) {
                    col = col.children(self.file_thumbnail(
                        ix,
                        self.conv().cwd.join(path),
                        name == generated::TOOL,
                        window,
                        cx,
                    ));
                }
                if let (Some(d), true) = (diff.as_ref(), *expanded) {
                    col = col.child(d.render(cx));
                }
                // Running output keeps streaming. A finished row hides its
                // output until opened; opening it still folds long results,
                // including errors and agent reports, exactly like live ones.
                if output.is_none() && !live.trim().is_empty() && name != tools::AGENT_TOOL {
                    col = col.child(output_box(&last_lines(live, LIVE_LINES), false, &p, cx));
                }
                let show_output = diff.is_none() || failed;
                if let (Some((content, is_error)), true, true) = (output, *expanded, show_output) {
                    let (preview, line_count) = match output_view.as_ref() {
                        Some((text, count)) => (text.as_str(), *count),
                        _ => ("", 0),
                    };
                    let total = output_total.unwrap_or(line_count);
                    // Only a trimmed result says how long the real output was.
                    if output_total.is_some_and(|t| t > line_count) {
                        let note = format!("{total} lines");
                        col = col.child(div().text_xs().text_color(p.faint).child(note));
                    }
                    // Without a saved transcript, Show all shows the whole
                    // result the row already has.
                    let text = if *output_expanded {
                        full_text.as_deref().unwrap_or(content)
                    } else {
                        preview
                    };
                    col = col.child(output_box_with_cap(
                        text,
                        *is_error,
                        &p,
                        cx,
                        (*output_expanded).then_some(
                            full_shown_lines
                                .unwrap_or(line_count)
                                .min(MAX_EXPANDED_LINES),
                        ),
                        Some(ix),
                    ));
                    if let Some(shown) = full_shown_lines
                        && *shown < total
                    {
                        col = col.child(
                            div()
                                .text_xs()
                                .text_color(p.faint)
                                .child(format!("Showing last {shown} of {total} lines")),
                        );
                    }
                    if *full_load_pending {
                        col = col.child(
                            div()
                                .text_xs()
                                .text_color(p.faint)
                                .child("Loading full output…"),
                        );
                    }
                    if line_count > PREVIEW_LINES
                        || output_total.is_some_and(|total| total > line_count)
                    {
                        let label = if *output_expanded {
                            "Show less"
                        } else {
                            "Show all"
                        };
                        let load_id = call_id.clone();
                        col = col.child(
                            div()
                                .id(("tool-output-toggle", ix))
                                .flex_none()
                                .text_xs()
                                .text_color(p.faint)
                                .hover(|d| d.text_color(p.ink))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    let (expanded, saved, pending) = this
                                        .conv()
                                        .items
                                        .get(ix)
                                        .map(|item| match item {
                                            Item::Tool {
                                                output_expanded,
                                                full_output,
                                                full_load_pending,
                                                ..
                                            } => (
                                                *output_expanded,
                                                full_output.clone(),
                                                *full_load_pending,
                                            ),
                                            _ => (false, None, false),
                                        })
                                        .unwrap_or((false, None, false));
                                    if !expanded && let Some(path) = saved {
                                        let conv = this.conv_mut();
                                        if let Some(Item::Tool {
                                            output_expanded,
                                            full_load_pending,
                                            ..
                                        }) = conv.items.get_mut(ix)
                                        {
                                            *full_load_pending = true;
                                            *output_expanded = true;
                                            conv.transcript.mark_item_changed(ix);
                                        }
                                        cx.notify();
                                        let call_id = load_id.clone();
                                        cx.spawn(async move |this, cx| {
                                            let result = cx
                                                .background_spawn(async move {
                                                    agentex_core::tools::output::read_tail(&path)
                                                })
                                                .await;
                                            this.update(cx, |this, cx| {
                                                // The list may have changed or the
                                                // conversation been switched: find the
                                                // row by its call id wherever it is.
                                                this.with_tool_item(&call_id, |item| {
                                                    if let Item::Tool {
                                                        full_text,
                                                        full_shown_lines,
                                                        full_load_pending,
                                                        output_expanded,
                                                        ..
                                                    } = item
                                                    {
                                                        *full_load_pending = false;
                                                        match &result {
                                                            Ok(full) => {
                                                                *full_text =
                                                                    Some(full.text.clone());
                                                                *full_shown_lines =
                                                                    Some(full.shown_lines);
                                                            }
                                                            // Gone (pruned) or unreadable: stay
                                                            // on the trimmed view, folded.
                                                            Err(_) => *output_expanded = false,
                                                        }
                                                    }
                                                });
                                                cx.notify();
                                            })
                                            .ok();
                                        })
                                        .detach();
                                    } else if !pending {
                                        let conv = this.conv_mut();
                                        if let Some(Item::Tool {
                                            output_expanded, ..
                                        }) = conv.items.get_mut(ix)
                                        {
                                            *output_expanded = !*output_expanded;
                                            conv.transcript.mark_item_changed(ix);
                                            cx.notify();
                                        }
                                    }
                                }))
                                .child(label),
                        );
                    }
                }
                col.into_any_element()
            }
            Item::Error(e) => h_flex()
                .w_full()
                .gap_2()
                .items_start()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(Icon::new(IconName::CircleAlert).small().mt_0p5())
                .child(div().flex_1().min_w_0().child(e.clone()))
                .into_any_element(),
            Item::Status(card) => status_card::render(card, cx),
            // A one-line notice is centered; a listing (/help, /model
            // list) reads better left-aligned.
            Item::Notice(n) => div()
                .w_full()
                .when(!n.contains('\n'), |d| d.text_center())
                .text_xs()
                .text_color(p.faint)
                .child(n.clone())
                .into_any_element(),
        }
    }

    fn render_user(
        &self,
        ix: usize,
        text: &SharedString,
        images: &[Arc<Image>],
        checkpoint: Option<u32>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let group = SharedString::from(format!("user-{ix}"));
        let id = checkpoint.filter(|_| !self.conv().running);
        let menu = id.filter(|id| self.conv().rewind_menu == Some(*id));
        // One the local chat sent shows who sent it, and its instruction
        // alone.
        let follow_up = agentex_core::follow_up_worktree::parse_message(text)
            .map(|(id, instruction)| (id.to_string(), SharedString::from(instruction.to_string())));
        let text = follow_up.as_ref().map_or(text, |(_, text)| text);
        let copy = text.to_string();
        v_flex()
            .w_full()
            .items_end()
            .gap_1()
            .group(group.clone())
            .when_some(follow_up.as_ref(), |col, (id, _)| {
                col.child(self.follow_up_caption(id, p))
            })
            .when(!images.is_empty(), |col| {
                col.child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .justify_end()
                        .children(images.iter().map(|image| {
                            img(image.clone())
                                .max_w(px(240.))
                                .max_h(px(180.))
                                .rounded_lg()
                                .object_fit(ObjectFit::Contain)
                        })),
                )
            })
            .when(!text.is_empty(), |col| {
                col.child(
                    div()
                        .max_w(relative(0.8))
                        .px(px(14.))
                        .py(px(9.))
                        .rounded(style::RADIUS_XL)
                        .bg(p.bubble)
                        .text_color(p.ink)
                        .text_size(style::PROSE.size)
                        .line_height(style::PROSE.line)
                        .child(text.clone()),
                )
            })
            .when(menu.is_none(), |col| {
                col.child(
                    h_flex()
                        .gap_0p5()
                        .invisible()
                        .group_hover(group.clone(), |s| s.visible())
                        .when(!text.is_empty(), |row| {
                            row.child(
                                sidebar::icon_button(("copy-prompt", ix), IconName::Copy, "Copy")
                                    .size(style::ROW_BUTTON)
                                    .rounded(style::RADIUS_SM)
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy.clone(),
                                        ))
                                    }),
                            )
                        })
                        .when_some(id, |row, id| {
                            row.child(
                                sidebar::icon_button(
                                    ("rewind", ix),
                                    IconName::Undo2,
                                    "Rewind: go back to before this message",
                                )
                                .size(style::ROW_BUTTON)
                                .rounded(style::RADIUS_SM)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.set_rewind_menu(Some(id));
                                        cx.notify();
                                    },
                                )),
                            )
                        }),
                )
            })
            .when_some(menu, |col, id| col.child(self.render_rewind_menu(id, cx)))
            .into_any_element()
    }

    /// The rewind choices under a prompt.
    pub(crate) fn render_rewind_menu(&self, id: u32, cx: &mut Context<Self>) -> impl IntoElement {
        let choice = |label: &'static str, scope: Scope, primary: bool| {
            Button::new(label)
                .when(primary, |b| b.primary())
                .when(!primary, |b| b.outline())
                .small()
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_rewind_menu(None);
                    this.conv().session.send(Command::Rewind { id, scope });
                    cx.notify();
                }))
        };
        v_flex()
            .items_end()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .child(choice("Restore code and conversation", Scope::Both, true))
                    .child(choice("Conversation only", Scope::Conversation, false))
                    .child(choice("Code only", Scope::Code, false))
                    .child(
                        Button::new("rewind-fork")
                            .outline()
                            .small()
                            .icon(Lucide::GitFork)
                            .label("Fork from here")
                            .tooltip("Go on in a new session from before this prompt; this one is kept as it is")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_rewind_menu(None);
                                // A task made in this folder: it comes back
                                // to the list if it was removed from it.
                                let cwd = this.conv().cwd.clone();
                                this.unhide_project(&cwd, cx);
                                this.conv().session.send(Command::Fork(Some(id)));
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("rewind-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_rewind_menu(None);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("Files changed by shell commands and MCP tools are not restored."),
            )
    }
}

/// Rebuilds transcript items from a saved history.
/// The transcript of `history`; `marks` are the `(message index, checkpoint
/// id)` of the prompts it can be rewound to.
pub(crate) fn items_from_history(
    history: &[Message],
    marks: &[(usize, u32)],
    cwd: &std::path::Path,
    cx: &mut Context<AgentexApp>,
) -> Vec<Item> {
    let mut items = Vec::new();
    for (i, m) in history.iter().enumerate() {
        let checkpoint = marks.iter().find(|(m, _)| *m == i).map(|(_, id)| *id);
        // Where this message's prompt went, for the images that follow it.
        let mut user_item: Option<usize> = None;
        for b in &m.content {
            match (m.role, b) {
                (Role::User, Block::Text { text }) if text.starts_with(compact::SUMMARY_MARKER) => {
                    items.push(Item::Notice("Earlier conversation was summarized".into()))
                }
                (Role::User, Block::Text { text }) if session::is_hidden(text) => {}
                (Role::User, Block::Text { text }) => {
                    user_item = Some(items.len());
                    let text = followup::unwrap_guide(text).unwrap_or(text);
                    items.push(Item::User {
                        text: text.to_string().into(),
                        images: Vec::new(),
                        checkpoint,
                        elapsed: None,
                        show_work: false,
                    })
                }
                (Role::User, Block::Image { source }) => {
                    let ix = *user_item.get_or_insert_with(|| {
                        items.push(Item::User {
                            text: SharedString::default(),
                            images: Vec::new(),
                            checkpoint,
                            elapsed: None,
                            show_work: false,
                        });
                        items.len() - 1
                    });
                    if let (Some(Item::User { images, .. }), Some(p)) =
                        (items.get_mut(ix), preview(source))
                    {
                        images.push(p);
                    }
                }
                (Role::Assistant, Block::Text { text }) => {
                    let view = cx.new(|cx| crate::prose::view(text, cx));
                    items.push(Item::Assistant {
                        view,
                        text: text.clone(),
                    });
                }
                (Role::Assistant, Block::Thinking { thinking, .. })
                    if !thinking.trim().is_empty() =>
                {
                    items.push(Item::Thinking {
                        text: thinking.clone(),
                        expanded: false,
                    })
                }
                (_, Block::ToolUse { id, name, input }) => items.push(Item::Tool {
                    id: id.clone(),
                    name: name.clone(),
                    summary: tools::summarize_in(name, input, cwd),
                    // The file has changed since; rebuild from the call's arguments.
                    diff: Box::new(
                        diff::from_input(name, input).and_then(|d| DiffView::new(&d, false, cx)),
                    ),
                    output: None,
                    output_view: Box::new(None),
                    output_expanded: false,
                    full_output: None,
                    output_total: None,
                    full_text: None,
                    full_shown_lines: None,
                    full_load_pending: false,
                    live: String::new(),
                    expanded: false,
                }),
                (
                    _,
                    Block::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        output: metadata,
                        ..
                    },
                ) => {
                    for item in items.iter_mut().rev() {
                        if let Item::Tool {
                            id,
                            output,
                            output_view,
                            full_output: saved_output,
                            output_total,
                            full_text,
                            full_shown_lines,
                            full_load_pending,
                            ..
                        } = item
                            && id == tool_use_id
                        {
                            let content =
                                display_output(&agentex_core::agent::unframe_handback(content));
                            let total = metadata.as_ref().and_then(|m| m.total_lines);
                            **output_view = Some((
                                output_preview_tail(&content, total),
                                content.lines().count(),
                            ));
                            *output = Some((content, *is_error));
                            if let Some(metadata) = metadata {
                                *saved_output = metadata.full_output.clone();
                                *output_total = metadata.total_lines;
                            }
                            *full_text = None;
                            *full_shown_lines = None;
                            *full_load_pending = false;
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    items
}

/// Tool output in a muted mono box.
fn output_box(text: &str, error: bool, p: &Palette, cx: &App) -> AnyElement {
    output_box_with_cap(text, error, p, cx, None, None)
}

fn output_box_with_cap(
    text: &str,
    error: bool,
    p: &Palette,
    cx: &App,
    max_lines: Option<usize>,
    scroll_id: Option<usize>,
) -> AnyElement {
    let row = cx.theme().mono_font_size * 1.6;
    let box_ = div()
        .w_full()
        .px_3()
        .py_2()
        .rounded(style::RADIUS_MD)
        .bg(p.sunken)
        .border_1()
        .border_color(p.hairline)
        .text_size(px(12.))
        .font_family(cx.theme().mono_font_family.clone())
        .text_color(if error { cx.theme().danger } else { p.muted })
        .child(text.to_string());
    if let Some(lines) = max_lines {
        let box_ = box_.max_h(row * lines as f32 + px(16.));
        if let Some(id) = scroll_id {
            box_.id(("tool-output-scroll", id))
                .overflow_y_scrollbar()
                .into_any_element()
        } else {
            box_.overflow_y_scrollbar().into_any_element()
        }
    } else {
        box_.into_any_element()
    }
}

/// Lines shown for finished tool output until its Show all control is used.
const PREVIEW_LINES: usize = 8;
/// Expanded results retain all their text but never occupy more than this
/// many rows; longer results scroll within their output box.
const MAX_EXPANDED_LINES: usize = 80;

/// The folded view of a finished tool result. Keep the end: build summaries,
/// test results and errors tend to be there.
/// `total` is the real line count when the text is a trimmed view of a
/// longer output, so the hidden count is what the command really printed.
pub(crate) fn output_preview_tail(s: &str, total: Option<usize>) -> String {
    let count = s.lines().count();
    let shown = last_lines(s, PREVIEW_LINES);
    let shown_count = shown.lines().count();
    let all = total.unwrap_or(count).max(count);
    if all <= shown_count {
        shown
    } else {
        format!("… {} earlier lines\n{shown}", all - shown_count)
    }
}

/// Show the trimmed tail, not model-facing capture metadata.
fn display_output(mut text: &str) -> String {
    let is_internal = |line: &str| {
        line.starts_with("[bash output trimmed:")
            || line.starts_with("[bash-output.txt")
            || line.starts_with("[counts above are for this returned chunk")
    };
    while let Some(first) = text.lines().next() {
        if is_internal(first) {
            text = text.split_once('\n').map_or("", |(_, rest)| rest);
        } else {
            break;
        }
    }
    while let Some((rest, last)) = text.rsplit_once('\n') {
        if is_internal(last) {
            text = rest;
        } else {
            break;
        }
    }
    text.to_string()
}

pub(crate) fn first_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let mut out = lines.iter().take(n).copied().collect::<Vec<_>>().join("\n");
    if lines.len() > n {
        out.push_str(&format!("\n… {} more lines", lines.len() - n));
    }
    out
}

pub(crate) fn last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.trim().lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

fn file_tool(name: &str) -> bool {
    matches!(name, "read" | "write" | "edit" | generated::TOOL)
}

pub(crate) fn image_path(item: &Item) -> Option<&std::path::Path> {
    let Item::Tool { name, summary, .. } = item else {
        return None;
    };
    let path = std::path::Path::new(summary);
    (file_tool(name) && !summary.contains("://") && images::is_image_path(path)).then_some(path)
}

// Decode only the first frame and keep the cached thumbnail small. GPUI
// expects BGRA pixels. Both callers run this on the background executor.
pub(crate) fn file_image(
    path: &std::path::Path,
    width: u32,
    height: u32,
) -> Option<Arc<RenderImage>> {
    if !generated::safe_to_preview(path) || !path.is_file() {
        return None;
    }
    let reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    let decoded = reader.decode().ok()?;
    let mut pixels = if decoded.width() > width || decoded.height() > height {
        decoded.thumbnail(width, height)
    } else {
        decoded
    }
    .into_rgba8();
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new([image::Frame::new(pixels)])))
}

pub(crate) struct Thumbnail;

impl Asset for Thumbnail {
    type Source = PathBuf;
    type Output = Option<(Arc<RenderImage>, Entity<()>)>;

    fn load(path: PathBuf, cx: &mut App) -> impl Future<Output = Self::Output> + Send + 'static {
        // GPUI retains atlas textures after asset eviction. Tie cleanup to
        // the cache entry, including when a tool invalidates a live preview.
        let lifetime = cx.new(|_| ());
        let texture = Arc::new(std::sync::OnceLock::<Arc<RenderImage>>::new());
        let cleanup = texture.clone();
        cx.observe_release(&lifetime, move |_, cx| {
            if let Some(image) = cleanup.get() {
                cx.drop_image(image.clone(), None);
            }
        })
        .detach();
        async move {
            let image = file_image(&path, 240, 160)?;
            let _ = texture.set(image.clone());
            Some((image, lifetime))
        }
    }
}

impl AgentexApp {
    fn file_thumbnail(
        &self,
        ix: usize,
        path: PathBuf,
        generated: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let p = style::palette(cx);
        let slot = div()
            .id(("file-thumbnail", ix))
            .flex_none()
            .w(px(120.))
            .h(px(80.));
        // Reserve the final size while loading. Failed reads leave no slot.
        let slot = match window.use_asset::<Thumbnail>(&path, cx) {
            Some(None) if generated => {
                return Some(
                    div()
                        .text_sm()
                        .text_color(p.muted)
                        .child("Image preview unavailable")
                        .into_any_element(),
                );
            }
            Some(None) => return None,
            None => slot,
            Some(Some((image, _))) => slot
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .rounded(style::RADIUS_SM)
                .bg(p.sunken)
                .overflow_hidden()
                .child(
                    img(image)
                        .max_w(px(120.))
                        .max_h(px(80.))
                        .object_fit(ObjectFit::Contain),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_image_file(path.clone(), window, cx)
                })),
        };
        Some(slot.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{
        Kind, PREVIEW_LINES, Row, display_output, duration_label, group, layout,
        output_preview_tail, summarize_tools, tool_verb,
    };
    use Kind::*;

    #[test]
    fn finished_output_preview_keeps_about_eight_lines_and_the_end() {
        let text = (0..100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let preview = output_preview_tail(&text, None);
        assert!(preview.starts_with("… 92 earlier lines\nline 92"));
        assert_eq!(preview.lines().count(), PREVIEW_LINES + 1);
        assert!(preview.ends_with("line 99"));
    }

    #[test]
    fn short_finished_output_is_not_folded() {
        assert_eq!(
            output_preview_tail("one\ntwo\nthree", None),
            "one\ntwo\nthree"
        );
        assert_eq!(
            output_preview_tail("last line without newline", None),
            "last line without newline"
        );
    }

    #[test]
    fn display_output_hides_model_facing_capture_headers() {
        let text = "[bash output trimmed: kept 1 of 2 lines]\n[bash-output.txt offset 0]\nreal output\n[counts above are for this returned chunk, including its shell status; read the full file at line offset 0.]";
        assert_eq!(display_output(text), "real output");
    }

    #[test]
    fn finished_turn_folds_its_work_before_the_answer() {
        // prompt, thought, two tools, a note in between, a tool, the answer
        let kinds = [User, Thinking, Tool, Tool, Assistant, Tool, Assistant];
        assert_eq!(
            layout(&kinds, false),
            vec![
                Row::Item(0),
                Row::Work {
                    user: 0,
                    range: 1..6
                },
                Row::Item(6),
            ]
        );
    }

    #[test]
    fn turn_without_tools_is_not_folded() {
        let kinds = [User, Assistant, User, Error];
        assert_eq!(
            layout(&kinds, false),
            vec![Row::Item(0), Row::Item(1), Row::Item(2), Row::Item(3)]
        );
    }

    #[test]
    fn running_turn_stays_open_with_tool_runs_grouped() {
        let kinds = [User, Tool, Assistant, User, Tool, Thinking, Tool, Tool];
        assert_eq!(
            layout(&kinds, true),
            vec![
                Row::Item(0),
                Row::Work {
                    user: 0,
                    range: 1..2
                },
                Row::Item(2),
                Row::Item(3),
                Row::Tools(4..8),
            ]
        );
    }

    #[test]
    fn a_single_tool_is_not_grouped() {
        let kinds = [Assistant, Tool, Thinking, Assistant, Tool, Tool];
        assert_eq!(
            group(&kinds, 0..kinds.len()),
            vec![
                Row::Item(0),
                Row::Item(1),
                Row::Item(2),
                Row::Item(3),
                Row::Tools(4..6),
            ]
        );
    }

    #[test]
    fn tool_summary_counts_by_kind_in_order() {
        assert_eq!(
            summarize_tools(["edit", "read", "bash", "grep", "bash", "todo_write"]),
            "Explored 2 items, Ran 2 commands, Edited 1 file, Used 1 tool"
        );
        assert_eq!(
            summarize_tools(["agent", "web_search"]),
            "Searched the web once, Ran 1 agent"
        );
    }

    #[test]
    fn durations_read_like_zcode() {
        assert_eq!(duration_label(Duration::from_millis(300)), "1s");
        assert_eq!(duration_label(Duration::from_secs(43)), "43s");
        assert_eq!(duration_label(Duration::from_secs(125)), "2m 5s");
        assert_eq!(duration_label(Duration::from_secs(3780)), "1h 3m");
    }

    #[test]
    fn running_tools_read_in_the_present() {
        assert_eq!(tool_verb("bash", true), "Ran");
        assert_eq!(tool_verb("bash", false), "Running");
        assert_eq!(tool_verb("mcp__x", false), "mcp__x");
        let artifact = "mcp__claude-artifacts__read_file";
        assert_eq!(tool_verb(artifact, true), "Artifact");
    }

    #[test]
    fn folded_preview_counts_the_real_output() {
        // A trimmed view: a marker and the 30-line tail of a 202-line output.
        let text = format!(
            "… [output omitted]\n{}",
            (173..=202)
                .map(|i| format!("line {i}\n"))
                .collect::<String>()
        );
        let preview = output_preview_tail(&text, Some(202));
        assert!(
            preview.starts_with("… 194 earlier lines\nline 195"),
            "{preview}"
        );
    }

    fn full_display_rows(items: &[super::Item], running: bool) -> Vec<super::DisplayRow> {
        let mut fresh = super::TranscriptCache::default();
        fresh.invalidate_all();
        fresh.sync(items, running);
        fresh.rows().to_vec()
    }

    fn make_tool(id: &str, name: &str, output: Option<(&str, bool)>) -> super::Item {
        super::Item::Tool {
            id: id.into(),
            name: name.into(),
            summary: String::new(),
            diff: Box::new(None),
            output: output.map(|(s, err)| (s.into(), err)),
            output_view: Box::new(None),
            output_expanded: false,
            full_output: None,
            output_total: None,
            full_text: None,
            full_shown_lines: None,
            full_load_pending: false,
            live: String::new(),
            expanded: false,
        }
    }

    #[gpui_kit::test]
    fn generated_images_survive_history_and_work_folding(cx: &mut gpui_kit::TestAppContext) {
        use agentex_core::{
            codex::generated,
            message::{Block, Message, Role},
        };
        let (fixture, cx) = crate::draft::tests::Fixture::open(cx);
        fixture.app.update_in(cx, |app, _, cx| {
            let input = serde_json::json!({"thread":"test-thread","turn":"t","image":"exec-test"});
            let history = [
                Message::user_text("generate"),
                Message {
                    role: Role::Assistant,
                    content: vec![Block::ToolUse {
                        id: "exec-test".into(),
                        name: generated::TOOL.into(),
                        input,
                    }],
                },
            ];
            let mut items = super::items_from_history(&history, &[], &app.conv().cwd, cx);
            let path = super::image_path(&items[1]).unwrap();
            assert!(path.ends_with("generated_images/test-thread/exec-test.png"));
            assert!(super::file_image(path, 120, 80).is_none());
            items.push(make_tool("after", "bash", Some(("ok", false))));
            for running in [true, false] {
                assert!(
                    full_display_rows(&items, running)
                        .contains(&super::DisplayRow::Row(Row::Item(1)))
                );
            }
        });
    }

    #[test]
    fn only_local_image_file_rows_get_thumbnails() {
        for (name, path, image) in [
            ("read", "a.PNG", true),
            ("write", "dir/b.jpg", true),
            ("edit", "/tmp/c.webp", true),
            ("read", "notes.md", false),
            ("bash", "cat a.png", false),
            ("read", "https://example.org/a.png", false),
        ] {
            let mut item = make_tool("id", name, None);
            if let super::Item::Tool { summary, .. } = &mut item {
                *summary = path.into();
            }
            assert_eq!(
                super::image_path(&item),
                image.then(|| std::path::Path::new(path))
            );
        }
    }

    #[test]
    fn incremental_cache_matches_full_layout_across_streaming_lifecycle() {
        let mut cache = super::TranscriptCache::default();
        let mut items: Vec<super::Item> = Vec::new();
        let mut running = false;

        let check = |cache: &mut super::TranscriptCache, items: &[super::Item], running: bool| {
            let sync = cache.sync(items, running);
            assert_eq!(cache.rows(), full_display_rows(items, running).as_slice());
            sync
        };

        // Preamble notice
        items.push(super::Item::Notice("welcome".into()));
        check(&mut cache, &items, running);

        // Turn 1 starts: user -> thinking -> 2 tools (one start_worktree) -> assistant
        items.push(super::Item::user("first prompt".into(), Vec::new()));
        running = true;
        check(&mut cache, &items, running);
        assert!(matches!(
            cache.rows().last(),
            Some(super::DisplayRow::Working)
        ));

        items.push(super::Item::Thinking {
            text: "hmm".into(),
            expanded: false,
        });
        check(&mut cache, &items, running);

        // Thinking delta in place: no splice, only remeasure
        if let Some(super::Item::Thinking { text, .. }) = items.last_mut() {
            text.push_str(" more");
        }
        cache.note_change(super::TranscriptChange::ItemChanged(items.len() - 1));
        let sync = check(&mut cache, &items, running);
        assert!(sync.reset.is_none());
        assert!(sync.splice.is_none());
        assert_eq!(sync.remeasure.len(), 1);

        // Tool 1 in flight -> Working row disappears
        items.push(make_tool("t1", "read", None));
        check(&mut cache, &items, running);
        assert!(!matches!(
            cache.rows().last(),
            Some(super::DisplayRow::Working)
        ));

        // Tool 1 output delta in place -> no splice
        cache.note_change(super::TranscriptChange::ItemChanged(items.len() - 1));
        let sync = check(&mut cache, &items, running);
        assert!(sync.splice.is_none());

        // Tool 1 result arrives (start_worktree with valid Started payload)
        let started_json = serde_json::to_string(&agentex_core::start_worktree::Started {
            issue: 356,
            title: "Virtualize".into(),
            branch: "virtualize-356".into(),
            path: std::path::PathBuf::from("/tmp/wt"),
            session_id: "sess-wt".into(),
            existing: false,
            model: None,
            effort: None,
            reason: None,
            continuation: None,
            warning: None,
        })
        .unwrap();
        let wt_ix = items.len();
        items.push(make_tool(
            "t2",
            agentex_core::start_worktree::TOOL,
            Some((&started_json, false)),
        ));
        if let super::Item::Tool { output, .. } = &mut items[wt_ix - 1] {
            *output = Some(("ok".into(), false));
        }
        cache.note_change(super::TranscriptChange::ToolResult(wt_ix));
        check(&mut cache, &items, running);
        assert!(
            cache
                .rows()
                .contains(&super::DisplayRow::WorktreeCard(wt_ix))
        );

        // Turn 1 ends -> folds work into Row::Work, keeps WorktreeCard
        running = false;
        cache.note_change(super::TranscriptChange::TailChanged);
        check(&mut cache, &items, running);
        assert!(
            cache
                .rows()
                .iter()
                .any(|r| matches!(r, super::DisplayRow::Row(super::Row::Work { .. })))
        );
        assert!(
            cache
                .rows()
                .contains(&super::DisplayRow::WorktreeCard(wt_ix))
        );

        // Turn 2 starts -> Turn 1 is frozen, tail_item_start advances to Turn 2's user
        let turn2_user = items.len();
        items.push(super::Item::user("second prompt".into(), Vec::new()));
        running = true;
        let sync = check(&mut cache, &items, running);
        assert!(sync.reset.is_none());
        let (tail_item, tail_row) = cache.tail_starts();
        assert_eq!(tail_item, turn2_user);
        assert!(tail_row > 0);
        if let Some((range, _)) = sync.splice {
            assert!(range.start >= tail_row);
        }

        // Rewind shrinks items before tail -> triggers clean reset
        items.truncate(2);
        running = false;
        cache.invalidate_all();
        let sync = check(&mut cache, &items, running);
        assert_eq!(sync.reset, Some(cache.row_count()));
    }

    #[test]
    fn streaming_deltas_on_5000_items_do_not_rebuild_completed_turns() {
        let mut items: Vec<super::Item> = Vec::with_capacity(5000);
        for i in 0..1000 {
            items.push(super::Item::user(format!("Prompt {i}"), Vec::new()));
            items.push(super::Item::Thinking {
                text: "thinking".into(),
                expanded: false,
            });
            items.push(make_tool(&format!("a-{i}"), "read", Some(("ok", false))));
            items.push(make_tool(&format!("b-{i}"), "bash", Some(("ok", false))));
            items.push(super::Item::Notice(format!("Answer {i}")));
        }
        assert_eq!(items.len(), 5000);

        let mut cache = super::TranscriptCache::default();
        let initial = cache.sync(&items, true);
        assert_eq!(
            initial.splice.as_ref().map(|(_, n)| *n),
            Some(cache.row_count())
        );
        let (tail_item, tail_row) = cache.tail_starts();
        assert_eq!(tail_item, 4995);
        assert!(tail_row > 2000);

        // Simulate 50 streaming deltas on the last item: zero reset, zero splice,
        // only remeasuring the single last content row.
        for _ in 0..50 {
            if let Some(super::Item::Notice(s)) = items.last_mut() {
                s.push_str(" delta");
            }
            cache.note_change(super::TranscriptChange::ItemChanged(items.len() - 1));
            let sync = cache.sync(&items, true);
            assert!(sync.reset.is_none());
            assert!(sync.splice.is_none());
            assert_eq!(sync.remeasure.len(), 1);
            assert!(sync.remeasure[0] >= tail_row);
        }
    }
}
