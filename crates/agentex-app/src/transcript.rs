//! The conversation: its items and how each one renders.

use super::*;

pub(crate) enum Item {
    User {
        text: SharedString,
        images: Vec<Arc<Image>>,
        /// The checkpoint this prompt started, if it can be rewound to.
        checkpoint: Option<u32>,
    },
    Assistant(Entity<TextViewState>),
    Thinking(String),
    Tool {
        id: String,
        name: String,
        summary: String,
        /// For write/edit: what the call changes.
        diff: Option<DiffView>,
        /// For an agent call: its agent type's color.
        color: Option<String>,
        output: Option<(String, bool)>,
        /// Output streamed while the call runs; cleared when it ends.
        live: String,
        expanded: bool,
    },
    Error(String),
    Notice(String),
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

    pub(crate) fn stats(&self) -> String {
        format!("+{} −{}", self.added, self.removed)
    }
}

impl AgentexApp {
    pub(crate) fn render_item(&self, ix: usize, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        match item {
            Item::User {
                text,
                images,
                checkpoint,
            } => {
                let group = SharedString::from(format!("user-{ix}"));
                let id = checkpoint.filter(|_| !self.running);
                let menu = id.filter(|id| self.rewind_menu == Some(*id));
                v_flex()
                    .w_full()
                    .items_end()
                    .gap_1()
                    .group(group.clone())
                    .when(!images.is_empty(), |col| {
                        col.child(h_flex().gap_2().flex_wrap().justify_end().children(
                            images.iter().map(|image| {
                                img(image.clone())
                                    .max_w(px(240.))
                                    .max_h(px(180.))
                                    .rounded_lg()
                                    .object_fit(ObjectFit::Contain)
                            }),
                        ))
                    })
                    .when(!text.is_empty(), |col| {
                        col.child(
                            div()
                                .max_w(relative(0.8))
                                .px_3()
                                .py_2()
                                .rounded_xl()
                                .bg(style::palette(cx).raised)
                                .child(text.clone()),
                        )
                    })
                    .when_some(id.filter(|_| menu.is_none()), |col, id| {
                        col.child(
                            div()
                                .invisible()
                                .group_hover(group.clone(), |s| s.visible())
                                .child(
                                    Button::new(("rewind", ix))
                                        .ghost()
                                        .xsmall()
                                        .label("Rewind")
                                        .tooltip("Go back to before this message")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.rewind_menu = Some(id);
                                            cx.notify();
                                        })),
                                ),
                        )
                    })
                    .when_some(menu, |col, id| col.child(self.render_rewind_menu(id, cx)))
                    .into_any_element()
            }
            Item::Assistant(state) => TextView::new(state).selectable(true).into_any_element(),
            Item::Thinking(text) => div()
                .text_sm()
                .italic()
                .text_color(theme.muted_foreground)
                .pl_3()
                .border_l_2()
                .border_color(theme.border)
                .child(last_lines(text, 3))
                .into_any_element(),
            Item::Tool {
                name,
                summary,
                diff,
                color: agent_color,
                output,
                live,
                expanded,
                ..
            } => {
                let (dot, color) = match output {
                    None => ("○", theme.muted_foreground),
                    Some((_, false)) => ("●", theme.success),
                    Some((_, true)) => ("●", theme.danger),
                };
                let mut col = v_flex().w_full().gap_1().child(
                    h_flex()
                        .id(("tool", ix))
                        .gap_2()
                        .cursor_pointer()
                        .text_sm()
                        .child(div().text_color(color).child(dot))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .when_some(agent_color.as_deref().and_then(type_color), |d, c| {
                                    d.text_color(c)
                                })
                                .child(name.clone()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.muted_foreground)
                                .child(summary.clone()),
                        )
                        .children(diff.as_ref().map(|d| {
                            div()
                                .font_family(theme.mono_font_family.clone())
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(d.stats())
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(Item::Tool { expanded, .. }) = this.items.get_mut(ix) {
                                *expanded = !*expanded;
                                cx.notify();
                            }
                        })),
                );
                if let (Some(d), true) = (diff, *expanded) {
                    col = col.child(div().ml_4().child(d.render(cx)));
                }
                // A running command shows the end of its output as it comes.
                if output.is_none() && !live.trim().is_empty() {
                    col = col.child(
                        div()
                            .ml_4()
                            .p_2()
                            .rounded_md()
                            .bg(theme.muted)
                            .text_xs()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.muted_foreground)
                            .child(last_lines(live, LIVE_LINES)),
                    );
                }
                // A successful write/edit's diff says more than its one-line result.
                let show_output = diff.is_none() || output.as_ref().is_some_and(|(_, e)| *e);
                if let (Some((content, is_error)), true, true) = (output, *expanded, show_output) {
                    col = col.child(
                        div()
                            .ml_4()
                            .p_2()
                            .rounded_md()
                            .bg(theme.muted)
                            .text_xs()
                            .font_family(theme.mono_font_family.clone())
                            .when(*is_error, |d| d.text_color(theme.danger))
                            .child(first_lines(content, 40)),
                    );
                }
                col.into_any_element()
            }
            Item::Error(e) => div()
                .text_sm()
                .text_color(theme.danger)
                .child(e.clone())
                .into_any_element(),
            // A one-line notice is centered; a listing (/help, /model
            // list) reads better left-aligned.
            Item::Notice(n) => div()
                .w_full()
                .when(!n.contains('\n'), |d| d.text_center())
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(n.clone())
                .into_any_element(),
        }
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
                            .label("Fork from here")
                            .tooltip("Go on in a new session from before this prompt; this one is kept as it is")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.rewind_menu = None;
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
                    })
                }
                (Role::User, Block::Image { source }) => {
                    let ix = *user_item.get_or_insert_with(|| {
                        items.push(Item::User {
                            text: SharedString::default(),
                            images: Vec::new(),
                            checkpoint,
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
                    let state = cx.new(|cx| TextViewState::markdown(text, cx));
                    items.push(Item::Assistant(state));
                }
                (Role::Assistant, Block::Thinking { thinking, .. })
                    if !thinking.trim().is_empty() =>
                {
                    items.push(Item::Thinking(thinking.clone()))
                }
                (_, Block::ToolUse { id, name, input }) => items.push(Item::Tool {
                    id: id.clone(),
                    name: name.clone(),
                    summary: tools::summarize_in(name, input, cwd),
                    color: (name == tools::AGENT_TOOL)
                        .then(|| agentex_core::subagents::color(cwd, input))
                        .flatten(),
                    // The file has changed since; rebuild from the call's arguments.
                    diff: diff::from_input(name, input).and_then(|d| DiffView::new(&d, false, cx)),
                    output: None,
                    live: String::new(),
                    expanded: false,
                }),
                (
                    _,
                    Block::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        ..
                    },
                ) => {
                    for item in items.iter_mut().rev() {
                        if let Item::Tool { id, output, .. } = item
                            && id == tool_use_id
                        {
                            let content = agentex_core::agent::unframe_handback(content);
                            *output = Some((content, *is_error));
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
