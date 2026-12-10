//! The conversation: its items and how each one renders.

use std::ops::Range;
use std::time::{Duration, Instant};

use gpui_kit::component::{Icon, spinner::Spinner};

use super::*;
use crate::icons::Lucide;
use crate::style::Palette;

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
        /// For an agent call: its agent type's color.
        color: Option<String>,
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
        /// When the call started: how long a follow-up waits for it.
        started: Instant,
        expanded: bool,
    },
    Error(String),
    Notice(String),
    /// Live status computed locally, never a model message or saved history.
    Status(StatusItem),
}

impl Item {
    /// A prompt as a message the user sent while a turn ran, or to a
    /// subagent.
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
    /// Streamed text was kept out of its views (see [`apply`]); they are
    /// built again from the text before the transcript shows.
    pub(crate) stale: bool,
}

/// Applies the events that make a transcript to its `items` and `live`
/// state: the main conversation's and an opened subagent's go through here,
/// so they read the same. Other events (cards, usage, rewinds…) are the
/// caller's. With `lazy` (a transcript nobody looks at) streamed text only
/// grows the text, not its markdown view, which is not worth redrawing per
/// token.
pub(crate) fn apply(
    items: &mut Vec<Item>,
    live: &mut Live,
    ev: &AgentEvent,
    lazy: bool,
    cx: &mut App,
) {
    match ev {
        AgentEvent::TurnStarted => {
            live.running = true;
            live.failed = false;
            live.started.get_or_insert_with(std::time::Instant::now);
        }
        AgentEvent::TurnEnded => {
            live.running = false;
            // The turn's prompt shows how long it worked.
            if let Some(started) = live.started.take()
                && let Some(Item::User { elapsed, .. }) = items
                    .iter_mut()
                    .rev()
                    .find(|i| matches!(i, Item::User { .. }))
                && elapsed.is_none()
            {
                *elapsed = Some(started.elapsed());
            }
        }
        AgentEvent::TextDelta(t) => match items.last_mut() {
            Some(Item::Assistant { view, text }) => {
                text.push_str(t);
                if lazy {
                    live.stale = true;
                } else {
                    view.update(cx, |s, cx| s.push_str(t, cx));
                }
            }
            _ => {
                let view = cx.new(|cx| TextViewState::markdown(t, cx));
                items.push(Item::Assistant {
                    view,
                    text: t.clone(),
                });
            }
        },
        AgentEvent::ThinkingDelta(t) => match items.last_mut() {
            Some(Item::Thinking { text, .. }) => text.push_str(t),
            _ => items.push(Item::Thinking {
                text: t.clone(),
                expanded: false,
            }),
        },
        AgentEvent::ToolCall {
            id,
            name,
            summary,
            diff,
            color,
            ..
        } => {
            let diff = diff.as_deref().and_then(|d| DiffView::new(d, true, cx));
            items.push(Item::Tool {
                id: id.clone(),
                name: name.clone(),
                summary: summary.clone(),
                diff: Box::new(diff),
                color: color.clone(),
                output: None,
                output_view: Box::new(None),
                output_expanded: false,
                full_output: None,
                output_total: None,
                full_text: None,
                full_shown_lines: None,
                full_load_pending: false,
                live: String::new(),
                started: Instant::now(),
                expanded: false,
            })
        }
        AgentEvent::ToolOutput { id, text } => {
            for item in items.iter_mut().rev() {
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
                    break;
                }
            }
        }
        AgentEvent::ToolResult {
            id,
            content,
            is_error,
            full_output,
            total_lines,
        } => {
            for item in items.iter_mut().rev() {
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
                    break;
                }
            }
        }
        AgentEvent::Notice(n) => items.push(Item::Notice(n.clone())),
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
        }
        AgentEvent::Error(e) => {
            live.failed |= live.running;
            items.push(Item::Error(e.clone()));
        }
        AgentEvent::Compacted { summarized, kept } => items.push(Item::Notice(format!(
            "Context compacted: {summarized} earlier messages summarized, {kept} kept"
        ))),
        _ => {}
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
            .rounded_md()
            .overflow_hidden()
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

/// Lays out the transcript as ZCode does: each finished turn folds the work
/// before its answer under its prompt, and runs of tool calls fold into a
/// summary line. The turn still running stays open.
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
                    Kind::Assistant | Kind::Error | Kind::Notice
                )
            {
                answer -= 1;
            }
            let work = body.start..answer;
            if kinds[work.clone()]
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
        tools::AGENT_TOOL => ("Agent", "Agent"),
        "skill" => ("Used skill", "Using skill"),
        "ask_user_question" => ("Asked", "Asking"),
        "enter_plan_mode" => ("Entered plan mode", "Entering plan mode"),
        "exit_plan_mode" => ("Proposed a plan", "Proposing a plan"),
        other => (other, other),
    };
    if done { past } else { now }
}

/// The icon and color of a file by its extension, as ZCode tints them.
fn file_icon(path: &str) -> (Lucide, Hsla) {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let color = |hex: u32| -> Hsla { gpui::rgb(hex).into() };
    match ext.as_str() {
        "json" | "toml" | "yaml" | "yml" | "lock" => (Lucide::Braces, color(0xf59e0b)),
        "md" | "mdx" | "txt" => (Lucide::Info, color(0x3b82f6)),
        "rs" => (Lucide::FileCode, color(0xf97316)),
        "ts" | "tsx" => (Lucide::FileCode, color(0x3b82f6)),
        "js" | "jsx" | "mjs" | "cjs" => (Lucide::FileCode, color(0xeab308)),
        "py" => (Lucide::FileCode, color(0x60a5fa)),
        "go" => (Lucide::FileCode, color(0x22d3ee)),
        "html" | "css" | "scss" | "swift" | "kt" | "java" | "c" | "h" | "cpp" | "sh" => {
            (Lucide::FileCode, color(0xa78bfa))
        }
        _ => (Lucide::FileText, color(0x9ca3af)),
    }
}

impl AgentexApp {
    /// The transcript's rows, laid out ZCode's way.
    pub(crate) fn render_transcript(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let kinds: Vec<Kind> = self.shown_items().iter().map(Item::kind).collect();
        let mut rows: Vec<AnyElement> = layout(&kinds, self.shown_running())
            .into_iter()
            .map(|row| self.render_row(row, &kinds, cx))
            .collect();
        if self.shown_running() && !self.tool_in_flight() {
            let p = style::palette(cx);
            rows.push(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .text_color(p.faint)
                    .child(Spinner::new().xsmall().color(p.faint))
                    .child("Working…")
                    .into_any_element(),
            );
        }
        rows
    }

    /// Whether a tool call is waiting for its result: its row has a spinner.
    fn tool_in_flight(&self) -> bool {
        self.shown_items()
            .iter()
            .rev()
            .take_while(|item| !matches!(item, Item::User { .. }))
            .any(|item| matches!(item, Item::Tool { output: None, .. }))
    }

    fn render_row(&self, row: Row, kinds: &[Kind], cx: &mut Context<Self>) -> AnyElement {
        match row {
            Row::Item(ix) => self.render_item(ix, &self.shown_items()[ix], cx),
            Row::Tools(range) => self.render_tool_group(range, cx),
            Row::Work { user, range } => self.render_work(user, range, kinds, cx),
        }
    }

    /// "Worked for 43s ›" over a finished turn's work, which a click opens.
    fn render_work(
        &self,
        user: usize,
        range: Range<usize>,
        kinds: &[Kind],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = style::palette(cx);
        let (elapsed, open) = match &self.shown_items()[user] {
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
            .border_color(p.border)
            .cursor_pointer()
            .text_sm()
            .text_color(p.muted)
            .hover(|d| d.text_color(p.text))
            .child(label)
            .child(
                Icon::new(if open {
                    IconName::ChevronDown
                } else {
                    IconName::ChevronRight
                })
                .xsmall(),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(Item::User { show_work, .. }) = this.shown_items_mut().get_mut(user) {
                    *show_work = !*show_work;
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
                        .map(|row| self.render_row(row, kinds, cx)),
                )
            })
            .into_any_element()
    }

    /// A run of tool calls: its summary line, and the calls under a guide
    /// line when open. The run still going stays open.
    fn render_tool_group(&self, range: Range<usize>, cx: &mut Context<Self>) -> AnyElement {
        let p = style::palette(cx);
        let start = range.start;
        let items = self.shown_items();
        let live = self.shown_running() && range.end == items.len();
        let open = live
            || match self.views.shown() {
                Some(v) => v.expanded_groups.contains(&start),
                None => self.expanded_groups.contains(&start),
            };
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
                    .hover(|d| d.text_color(p.text))
                    .child(Icon::new(Lucide::Terminal).small())
                    .child(summary)
                    .when(failed && !open, |row| {
                        row.child(
                            Icon::new(IconName::CircleAlert)
                                .xsmall()
                                .text_color(cx.theme().danger),
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let groups = this.shown_groups_mut();
                        if !groups.remove(&start) {
                            groups.insert(start);
                        }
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
                        .border_color(p.border)
                        .children(range.map(|ix| self.render_item(ix, &items[ix], cx))),
                )
            })
            .into_any_element()
    }

    pub(crate) fn render_item(&self, ix: usize, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let p = style::palette(cx);
        match item {
            Item::User {
                text,
                images,
                checkpoint,
                ..
            } => self.render_user(ix, text, images, *checkpoint, &p, cx),
            Item::Assistant { view, text } => {
                let group = SharedString::from(format!("assistant-{ix}"));
                let copy = text.clone();
                // Fork from after this answer: before the next prompt.
                let fork_at = self.shown_items()[ix + 1..].iter().find_map(|i| match i {
                    Item::User { checkpoint, .. } => Some(*checkpoint),
                    _ => None,
                });
                v_flex()
                    .w_full()
                    .gap_1()
                    .group(group.clone())
                    .child(TextView::new(view).selectable(true))
                    .child(
                        h_flex()
                            .gap_0p5()
                            .invisible()
                            .group_hover(group, |s| s.visible())
                            .child(
                                sidebar::icon_button(("copy-answer", ix), IconName::Copy, "Copy")
                                    .xsmall()
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy.clone(),
                                        ))
                                    }),
                            )
                            .when(
                                self.views.shown().is_none()
                                    && !self.running
                                    && fork_at != Some(None),
                                |row| {
                                    row.child(
                                    sidebar::icon_button(
                                        ("fork-answer", ix),
                                        Lucide::GitFork,
                                        "Fork from here: go on in a new session from this answer",
                                    )
                                    .xsmall()
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            // A task made in this folder: it
                                            // comes back to the list if it was
                                            // removed from it.
                                            let cwd = this.cwd.clone();
                                            this.unhide_project(&cwd, cx);
                                            this.session.send(Command::Fork(fork_at.flatten()));
                                            cx.notify();
                                        },
                                    )),
                                )
                                },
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
                    if let Some(Item::Thinking { expanded, .. }) =
                        this.shown_items_mut().get_mut(ix)
                    {
                        *expanded = !*expanded;
                        cx.notify();
                    }
                }))
                .into_any_element(),
            Item::Tool {
                id: call_id,
                name,
                summary,
                diff,
                color: agent_color,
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
                let file = matches!(name.as_str(), "read" | "write" | "edit");
                let done = output.is_some() || !self.shown_running();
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
                            .when_some(agent_color.as_deref().and_then(type_color), |d, c| {
                                d.text_color(c)
                            })
                            .child(tool_verb(name, done).to_string()),
                    );
                if file {
                    let (icon, tint) = file_icon(summary);
                    let path = PathBuf::from(summary);
                    row = row.child(Icon::new(icon).small().text_color(tint)).child(
                        div()
                            .id(("tool-path", ix))
                            .min_w_0()
                            .truncate()
                            .hover(|d| d.underline())
                            .tooltip(|window, cx| {
                                Tooltip::new("Open in the side pane").build(window, cx)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.open_file(&path, cx);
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
                    row = row.child(Spinner::new().xsmall().color(p.faint));
                }
                let toggle = move |this: &mut Self, cx: &mut Context<Self>| {
                    if let Some(Item::Tool { expanded, .. }) = this.shown_items_mut().get_mut(ix) {
                        *expanded = !*expanded;
                        cx.notify();
                    }
                };
                // An agent call whose transcript exists opens it; the
                // chevron at its end shows or hides the report.
                let opens = (name == tools::AGENT_TOOL)
                    .then(|| self.agent_of_call(call_id).map(String::from))
                    .flatten();
                let row = match opens {
                    Some(agent) => row
                        .child(div().flex_1())
                        .child(
                            div()
                                .id(("tool-chevron", ix))
                                .flex_none()
                                .text_color(p.faint)
                                .hover(|d| d.text_color(p.text))
                                .tooltip(|window, cx| {
                                    Tooltip::new("Show or hide the report").build(window, cx)
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    toggle(this, cx)
                                }))
                                .child(
                                    Icon::new(if *expanded {
                                        IconName::ChevronDown
                                    } else {
                                        IconName::ChevronRight
                                    })
                                    .xsmall(),
                                ),
                        )
                        .tooltip(|window, cx| Tooltip::new("Open this agent").build(window, cx))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_agent(&agent, window, cx)
                        })),
                    None => row.on_click(cx.listener(move |this, _, _, cx| toggle(this, cx))),
                };
                let mut col = v_flex().w_full().gap_1().child(row);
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
                                .hover(|d| d.text_color(p.text))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    let (expanded, saved, pending) = this
                                        .shown_items()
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
                                        if let Some(Item::Tool {
                                            output_expanded,
                                            full_load_pending,
                                            ..
                                        }) = this.shown_items_mut().get_mut(ix)
                                        {
                                            *full_load_pending = true;
                                            *output_expanded = true;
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
                                    } else if !pending
                                        && let Some(Item::Tool {
                                            output_expanded, ..
                                        }) = this.shown_items_mut().get_mut(ix)
                                    {
                                        *output_expanded = !*output_expanded;
                                        cx.notify();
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
        let id = checkpoint.filter(|_| !self.running);
        let menu = id.filter(|id| self.rewind_menu == Some(*id));
        let copy = text.to_string();
        v_flex()
            .w_full()
            .items_end()
            .gap_1()
            .group(group.clone())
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
                        .px_4()
                        .py_2p5()
                        .rounded(px(18.))
                        .bg(p.bubble)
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
                                    .xsmall()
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
                                .xsmall()
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.rewind_menu = Some(id);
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
                    this.rewind_menu = None;
                    this.session.send(Command::Rewind { id, scope });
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
                                this.rewind_menu = None;
                                // A task made in this folder: it comes back
                                // to the list if it was removed from it.
                                let cwd = this.cwd.clone();
                                this.unhide_project(&cwd, cx);
                                this.session.send(Command::Fork(Some(id)));
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("rewind-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.rewind_menu = None;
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

/// The color of an agent type's `color` name.
pub(crate) fn type_color(name: &str) -> Option<gpui::Hsla> {
    let hex = match name {
        "red" => 0xef4444,
        "blue" => 0x3b82f6,
        "green" => 0x22c55e,
        "yellow" => 0xeab308,
        "purple" => 0xa855f7,
        "orange" => 0xf97316,
        "pink" => 0xec4899,
        "cyan" => 0x06b6d4,
        _ => return None,
    };
    Some(gpui::rgb(hex).into())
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
                    let view = cx.new(|cx| TextViewState::markdown(text, cx));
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
                    color: (name == tools::AGENT_TOOL)
                        .then(|| agentex_core::subagents::color(cwd, input))
                        .flatten(),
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
                    started: Instant::now(),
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
        .p_2()
        .rounded_lg()
        .bg(p.surface)
        .text_xs()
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
}
