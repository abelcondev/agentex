//! What waits for the user on top of the composer: permission, question
//! and plan cards, the todo list and queued messages.
//!
//! The cards look like ZCode's: a rounded card docked on the composer with
//! numbered options (click, a digit, or arrows/Tab and Enter), a muted
//! preview of what is asked about, and a keyboard hint over Confirm.

use std::time::{Duration, Instant};

use super::*;
use crate::icons::Lucide;
use crate::style::Palette;
use crate::transcript::duration_label;

pub(crate) struct PendingPermission {
    pub(crate) tool: String,
    pub(crate) summary: String,
    pub(crate) diff: Option<DiffView>,
    pub(crate) allow_always: bool,
    /// Rules "always allow in this project" saves; empty when not offered.
    pub(crate) project_rules: Vec<String>,
    /// The file they are saved to: `.agentex/config.toml`, or Claude Code's
    /// `.claude/settings.local.json` in its sessions.
    pub(crate) rules_file: &'static str,
    /// Description of the subagent asking; `None` for the main agent.
    pub(crate) subagent: Option<String>,
    pub(crate) reply: PermissionReply,
}

/// The permission card asks about a tool call, or whether to trust the
/// project's hooks (Allow trusts them, Deny leaves them off).
pub(crate) enum PermissionReply {
    Tool(oneshot::Sender<Decision>),
    HookTrust(oneshot::Sender<bool>),
}

impl PermissionReply {
    /// Whether whoever asked stopped waiting (its turn was cancelled).
    pub(crate) fn is_closed(&self) -> bool {
        match self {
            Self::Tool(r) => r.is_closed(),
            Self::HookTrust(r) => r.is_closed(),
        }
    }
}

/// One numbered choice on a card.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CardOption {
    pub(crate) decision: Decision,
    pub(crate) label: String,
    pub(crate) description: String,
}

/// Where agentex saves project permission rules.
pub(crate) const AGENTEX_RULES: &str = ".agentex/config.toml";
/// Where Claude Code saves them, in its sessions.
pub(crate) const CLAUDE_RULES: &str = ".claude/settings.local.json";

impl PendingPermission {
    /// The card's choices, in ZCode's order: allow, the "always" ones, deny.
    pub(crate) fn options(&self) -> Vec<CardOption> {
        let option = |decision, label: &str, description: String| CardOption {
            decision,
            label: label.into(),
            description,
        };
        if let PermissionReply::HookTrust(_) = self.reply {
            return vec![
                option(
                    Decision::Allow,
                    "Trust",
                    "Run these hooks in this project".into(),
                ),
                option(Decision::Deny, "Don’t trust", "Leave them off".into()),
            ];
        }
        let mut options = vec![option(
            Decision::Allow,
            "Allow",
            "Allow only this time".into(),
        )];
        if self.allow_always {
            options.push(option(
                Decision::AllowAlways,
                "Allow for session",
                format!("Do not ask again for {} in this session", self.tool),
            ));
        }
        if !self.project_rules.is_empty() {
            options.push(option(
                Decision::AllowProject,
                "Always allow in this project",
                format!(
                    "Adds {} to {}",
                    self.project_rules.join(", "),
                    self.rules_file
                ),
            ));
        }
        options.push(option(Decision::Deny, "Deny", "Reject it for now".into()));
        options
    }
}

/// Questions from ask_user_question waiting for answers, shown one at a
/// time as ZCode does.
pub(crate) struct PendingQuestions {
    pub(crate) questions: Vec<Question>,
    /// The question showing.
    pub(crate) page: usize,
    /// Indexes of the picked options, per question.
    pub(crate) picked: Vec<Vec<usize>>,
    /// The typed answer, per question (empty until first rendered).
    pub(crate) other: Vec<Entity<InputState>>,
    pub(crate) reply: oneshot::Sender<Answers>,
}

impl PendingQuestions {
    /// One answer per question: the picked labels and the typed answer,
    /// joined with ", "; `None` when there is neither.
    pub(crate) fn answers(&self, cx: &App) -> Answers {
        self.questions
            .iter()
            .zip(&self.picked)
            .zip(&self.other)
            .map(|((q, picked), other)| {
                let mut parts: Vec<String> =
                    picked.iter().map(|&i| q.options[i].label.clone()).collect();
                let typed = other.read(cx).value().trim().to_string();
                if !typed.is_empty() {
                    parts.push(typed);
                }
                (!parts.is_empty()).then(|| parts.join(", "))
            })
            .collect()
    }

    pub(crate) fn is_last_page(&self) -> bool {
        self.page + 1 >= self.questions.len()
    }
}

/// A plan from exit_plan_mode waiting for approval.
pub(crate) struct PendingPlan {
    pub(crate) plan: Entity<TextViewState>,
    /// What to change, for "Keep planning" (made in render, which has the
    /// window).
    pub(crate) feedback: Option<Entity<InputState>>,
    pub(crate) reply: oneshot::Sender<PlanReply>,
}

/// Moves a highlighted row by `delta`, wrapping around `len` rows.
pub(crate) fn step(row: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    (row as isize + delta).rem_euclid(len as isize) as usize
}

/// The row a digit key picks: "1" is the first; `None` past the end.
pub(crate) fn digit_row(key: &str, len: usize) -> Option<usize> {
    let n: usize = key.parse().ok().filter(|n| (1..=9).contains(n))?;
    (n <= len).then(|| n - 1)
}

/// Whether Enter or "Confirm" on the plan card approves it: only with
/// Approve highlighted and no feedback typed, so typed feedback is never
/// dropped. "1" and clicking Approve still approve.
pub(crate) fn plan_confirm_approves(row: usize, typed: bool) -> bool {
    row == 0 && !typed
}

/// The card around permission, question and plan prompts.
fn card(p: &Palette) -> Div {
    v_flex()
        .w_full()
        .gap_3()
        .p_3()
        .rounded(px(16.))
        .border_1()
        .border_color(p.border)
        .bg(p.raised)
        .shadow_xs()
}

/// "1.", the label and, after it, the description in a muted color.
fn option_row(
    id: impl Into<ElementId>,
    n: usize,
    label: impl Into<SharedString>,
    description: impl Into<SharedString>,
    selected: bool,
    p: &Palette,
) -> Stateful<Div> {
    let description: SharedString = description.into();
    h_flex()
        .id(id)
        .w_full()
        .gap_3()
        .px_3()
        .py_1p5()
        .rounded(px(12.))
        .cursor_pointer()
        .text_sm()
        .map(|row| {
            if selected {
                row.bg(p.selected)
            } else {
                row.hover(|row| row.bg(p.hover))
            }
        })
        .child(number(n, selected, p))
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .flex_wrap()
                .gap_x_3()
                .child(
                    div()
                        .min_w_0()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(p.text)
                        .child(label.into()),
                )
                .when(!description.is_empty(), |row| {
                    row.child(div().min_w_0().text_color(p.muted).child(description))
                }),
        )
}

fn number(n: usize, selected: bool, p: &Palette) -> Div {
    div()
        .w_5()
        .flex_none()
        .font_weight(FontWeight::MEDIUM)
        .text_color(if selected { p.text } else { p.faint })
        .child(format!("{n}."))
}

/// The keyboard hint at the bottom left of a card.
fn hint(text: &'static str, p: &Palette) -> Div {
    h_flex()
        .flex_1()
        .min_w_0()
        .gap_2()
        .text_xs()
        .text_color(p.muted)
        .child(
            Icon::new(Lucide::Keyboard)
                .small()
                .text_color(p.text)
                .flex_none(),
        )
        .child(div().flex_1().min_w_0().child(text))
}

/// The card's header: a muted title, then the subagent asking, if one is.
fn card_title(title: &str, subagent: Option<&str>, p: &Palette) -> Div {
    h_flex()
        .gap_2()
        .flex_wrap()
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.muted)
                .child(title.to_string()),
        )
        .children(subagent.map(|a| badge(&format!("Subagent: {a}"), p)))
}

fn badge(text: &str, p: &Palette) -> Div {
    div()
        .max_w(px(320.))
        .truncate()
        .px_1p5()
        .rounded(px(6.))
        .border_1()
        .border_color(p.border)
        .text_xs()
        .text_color(p.muted)
        .child(text.to_string())
}

/// The tool call the running turn is inside, which a waiting message waits
/// for.
struct Waiting<'a> {
    name: &'a str,
    summary: &'a str,
    elapsed: Duration,
}

impl Waiting<'_> {
    /// What the label calls it: the subagent's type ("subagent Explore"), or
    /// the tool ("the bash call").
    fn what(&self) -> String {
        if self.name == agentex_core::tools::AGENT_TOOL {
            format!("subagent {}", agent_name(self.summary))
        } else {
            format!("the {} call", self.name)
        }
    }
}

/// The type of an agent call from its summary ("explore the repo (Explore)"
/// gives "Explore"); the description when it has none.
fn agent_name(summary: &str) -> &str {
    match summary.rsplit_once(" (") {
        Some((description, rest))
            if !description.is_empty() && rest.ends_with(')') && rest.len() > 1 =>
        {
            &rest[..rest.len() - 1]
        }
        _ => summary,
    }
}

/// The label of a waiting message: queued or guided, and while a tool call
/// runs, what it waits for and for how long.
fn queued_label(mode: Followup, waiting: Option<&Waiting>) -> String {
    match (mode, waiting) {
        (Followup::Queue, None) => "Queued · next turn".into(),
        (Followup::Guide, None) => "Guide · this turn".into(),
        (Followup::Queue, Some(w)) => format!(
            "Queued · waiting for {} ({})",
            w.what(),
            duration_label(w.elapsed)
        ),
        (Followup::Guide, Some(w)) => format!(
            "Guide · joins after {} ({})",
            w.what(),
            duration_label(w.elapsed)
        ),
    }
}

impl AgentexApp {
    /// The tool call the running turn is inside, if any: a call that has not
    /// given its result yet, after the last message the user sent. With
    /// parallel calls, the one running longest: it says what still blocks.
    fn running_tool(&self) -> Option<Waiting<'_>> {
        let mut running: Option<(&str, &str, Instant)> = None;
        for item in self.items.iter().rev() {
            match item {
                // An older turn's call, if its result never came.
                Item::User { .. } => break,
                Item::Tool {
                    name,
                    summary,
                    output: None,
                    started,
                    ..
                } => {
                    let earlier = match &running {
                        Some((_, _, at)) => started < at,
                        None => true,
                    };
                    if earlier {
                        running = Some((name, summary, *started));
                    }
                }
                _ => {}
            }
        }
        running.map(|(name, summary, started)| Waiting {
            name,
            summary,
            elapsed: started.elapsed(),
        })
    }

    /// The messages waiting while the agent works.
    pub(crate) fn render_queued(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.queued.is_empty() {
            return None;
        }
        let p = style::palette(cx);
        let waiting = if self.running {
            self.running_tool()
        } else {
            None
        };
        Some(
            v_flex()
                .w_full()
                .gap_1()
                .text_sm()
                .children(self.queued.iter().map(|q| {
                    let id = q.id;
                    let label = queued_label(q.mode, waiting.as_ref());
                    let mut text = q.text.lines().next().unwrap_or("").to_string();
                    if !q.attachments.is_empty() {
                        text.push_str(&format!(" (+{} image)", q.attachments.len()));
                    }
                    h_flex()
                        .id(("queued", id as usize))
                        .gap_2()
                        .pl_3()
                        .pr_1()
                        .py_1()
                        .rounded(px(12.))
                        .border_1()
                        .border_color(p.border)
                        .bg(p.raised)
                        .child(div().flex_none().text_xs().text_color(p.muted).child(label))
                        .child(div().flex_1().min_w_0().truncate().child(text))
                        .when(self.running, |row| {
                            row.child(
                                Button::new(("send-now", id as usize))
                                    .ghost()
                                    .xsmall()
                                    .icon(Lucide::Send)
                                    .tooltip("Stop and send now: cancels the running turn")
                                    .on_click(
                                        cx.listener(move |this, _, _, cx| this.send_now(id, cx)),
                                    ),
                            )
                        })
                        .child(
                            Button::new(("unqueue", id as usize))
                                .ghost()
                                .xsmall()
                                .icon(Lucide::Pencil)
                                .tooltip("Edit: take it back into the composer")
                                .on_click(cx.listener(move |this, _, _, cx| this.unqueue(id, cx))),
                        )
                })),
        )
    }

    /// The card on top: a permission request, else the questions, else the
    /// plan. The others wait their turn.
    pub(crate) fn render_card(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.pending.is_empty() {
            self.render_permission(cx)
                .map(IntoElement::into_any_element)
        } else if self.questions.is_some() {
            self.render_questions(cx).map(IntoElement::into_any_element)
        } else {
            self.render_plan(cx).map(IntoElement::into_any_element)
        }
    }

    /// Keys for the card on top, while it (not a field in it) has focus:
    /// digits pick, arrows move, Enter confirms, Space toggles.
    pub(crate) fn card_key(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.permission_focus.is_focused(window) || ev.keystroke.modifiers.modified() {
            return;
        }
        let key = ev.keystroke.key.as_str();
        match key {
            "up" | "left" => self.move_card_row(-1, window, cx),
            "down" | "right" => self.move_card_row(1, window, cx),
            "enter" => self.confirm_card(window, cx),
            "space" => {
                if self.pending.is_empty()
                    && let Some(q) = &self.questions
                    && q.questions[q.page].multi_select
                    && self.card_row < q.questions[q.page].options.len()
                {
                    let row = self.card_row;
                    self.toggle_option(row, cx);
                }
            }
            _ => {
                let Some(row) = digit_row(key, self.card_rows()) else {
                    return;
                };
                self.card_row = row;
                self.activate_row(row, window, cx);
            }
        }
        cx.stop_propagation();
    }

    /// How many rows the card on top has.
    fn card_rows(&self) -> usize {
        if let Some(p) = self.pending.front() {
            p.options().len()
        } else if let Some(q) = &self.questions {
            // The options, then the typed answer.
            q.questions[q.page].options.len() + 1
        } else if self.plan.is_some() {
            // Approve, then the feedback for "Keep planning".
            2
        } else {
            0
        }
    }

    pub(crate) fn move_card_row(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.card_row = step(self.card_row, delta, self.card_rows());
        self.focus_card_row(window, cx);
        cx.notify();
    }

    /// The last row of a question or plan card is a text field: moving onto
    /// it focuses it, moving off gives focus back to the card.
    fn focus_card_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let field = if !self.pending.is_empty() {
            None
        } else if let Some(q) = &self.questions {
            (self.card_row == q.questions[q.page].options.len())
                .then(|| q.other.get(q.page).cloned())
                .flatten()
        } else if let Some(p) = &self.plan {
            (self.card_row == 1).then(|| p.feedback.clone()).flatten()
        } else {
            None
        };
        match field {
            Some(f) => f.update(cx, |s, cx| s.focus(window, cx)),
            None => window.focus(&self.permission_focus, cx),
        }
    }

    /// Enter: picks the highlighted row.
    fn confirm_card(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending.is_empty()
            && let Some(q) = &self.questions
            && q.questions[q.page].multi_select
            && self.card_row < q.questions[q.page].options.len()
        {
            // As in ZCode, Enter on a multiple-choice question moves on.
            return self.advance_questions(window, cx);
        }
        if self.pending.is_empty() && self.questions.is_none() && self.plan.is_some() {
            return self.confirm_plan(window, cx);
        }
        self.activate_row(self.card_row, window, cx);
    }

    fn activate_row(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(p) = self.pending.front() {
            if let Some(o) = p.options().get(row) {
                let decision = o.decision;
                self.respond(decision, window, cx);
            }
        } else if let Some(q) = &self.questions {
            let options = q.questions[q.page].options.len();
            if row < options {
                self.pick(row, window, cx);
            } else {
                self.focus_card_row(window, cx);
            }
        } else if self.plan.is_some() {
            if row == 0 {
                self.answer_plan(true, window, cx);
            } else {
                self.focus_card_row(window, cx);
            }
        }
    }

    pub(crate) fn render_permission(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let pending = self.pending.front()?;
        let p = style::palette(cx);
        let hooks = matches!(pending.reply, PermissionReply::HookTrust(_));
        let options = pending.options();
        let selected = self.card_row.min(options.len() - 1);
        let (title, question) = if hooks {
            (
                "Trust this project's hooks?".to_string(),
                "This project's .agentex/config.toml runs these commands:".to_string(),
            )
        } else {
            ("Permission required".to_string(), pending.tool.clone())
        };
        let preview = match &pending.diff {
            Some(d) => d.render(cx).into_any_element(),
            None => code_block(&first_lines(&pending.summary, 12), &p, cx).into_any_element(),
        };
        let more = if self.pending.len() > 1 {
            format!("{} more waiting", self.pending.len() - 1)
        } else {
            String::new()
        };
        Some(
            card(&p)
                .key_context(PERMISSION_CONTEXT)
                .track_focus(&self.permission_focus)
                .on_key_down(cx.listener(Self::card_key))
                .child(
                    v_flex()
                        .gap_2()
                        .child(
                            h_flex()
                                .child(div().flex_1().child(card_title(
                                    &title,
                                    pending.subagent.as_deref(),
                                    &p,
                                )))
                                .child(div().text_xs().text_color(p.faint).child(more)),
                        )
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .child(question),
                        )
                        .child(preview),
                )
                .child(v_flex().gap_0p5().children(options.iter().enumerate().map(
                    |(i, o)| {
                        option_row(
                            ("permission-option", i),
                            i + 1,
                            o.label.clone(),
                            o.description.clone(),
                            i == selected,
                            &p,
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.card_row = i;
                            this.activate_row(i, window, cx)
                        }))
                    },
                )))
                .child(
                    h_flex()
                        .gap_2()
                        .px_1()
                        .child(hint(
                            "Use Tab / arrow keys or a number to choose, then press Enter to confirm",
                            &p,
                        ))
                        .child(
                            Button::new("confirm-permission")
                                .primary()
                                .small()
                                .label("Confirm")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.confirm_card(window, cx)
                                })),
                        ),
                ),
        )
    }

    pub(crate) fn render_questions(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let pending = self.questions.as_ref()?;
        let p = style::palette(cx);
        let page = pending.page;
        let q = &pending.questions[page];
        let count = pending.questions.len();
        let typed_row = q.options.len();
        let other = pending.other.get(page).cloned();
        let typed = other
            .as_ref()
            .is_some_and(|o| !o.read(cx).value().trim().is_empty());
        let pager = (count > 1).then(|| {
            h_flex()
                .flex_none()
                .gap_1()
                .text_xs()
                .text_color(p.faint)
                .child(
                    Button::new("previous-question")
                        .ghost()
                        .xsmall()
                        .icon(IconName::ChevronLeft)
                        .disabled(page == 0)
                        .tooltip("Previous question")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.turn_question_page(-1, window, cx)
                        })),
                )
                .child(
                    div()
                        .min_w_8()
                        .text_center()
                        .child(format!("{} / {count}", page + 1)),
                )
                .child(
                    Button::new("next-question")
                        .ghost()
                        .xsmall()
                        .icon(IconName::ChevronRight)
                        .disabled(page + 1 >= count)
                        .tooltip("Next question")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.turn_question_page(1, window, cx)
                        })),
                )
        });
        let row = self.card_row.min(typed_row);
        Some(
            card(&p)
                .key_context(QUESTION_CONTEXT)
                .track_focus(&self.permission_focus)
                .on_key_down(cx.listener(Self::card_key))
                .child(
                    h_flex()
                        .items_start()
                        .gap_3()
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .flex_wrap()
                                .gap_2()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .when(!q.header.is_empty(), |row| row.child(badge(&q.header, &p)))
                                .child(div().min_w_0().child(q.question.clone()))
                                .when(q.multi_select, |row| {
                                    row.child(
                                        div()
                                            .min_w_0()
                                            .text_xs()
                                            .font_weight(FontWeight::NORMAL)
                                            .text_color(p.muted)
                                            .child("Pick any"),
                                    )
                                }),
                        )
                        .children(pager),
                )
                .child(
                    v_flex()
                        .gap_0p5()
                        .children(q.options.iter().enumerate().map(|(oi, o)| {
                            let picked = pending.picked[page].contains(&oi);
                            let row_el = if q.multi_select {
                                h_flex()
                                    .id(("question-option", page * 16 + oi))
                                    .w_full()
                                    .gap_3()
                                    .px_3()
                                    .py_1p5()
                                    .rounded(px(12.))
                                    .cursor_pointer()
                                    .text_sm()
                                    .items_start()
                                    .map(|r| {
                                        if picked {
                                            r.bg(p.selected)
                                        } else if oi == row {
                                            r.bg(p.hover)
                                        } else {
                                            r.hover(|r| r.bg(p.hover))
                                        }
                                    })
                                    .child(checkbox(picked, &p, cx))
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .flex_wrap()
                                            .gap_x_3()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .child(o.label.clone()),
                                            )
                                            .when(!o.description.is_empty(), |r| {
                                                r.child(
                                                    div()
                                                        .min_w_0()
                                                        .text_color(p.muted)
                                                        .child(o.description.clone()),
                                                )
                                            }),
                                    )
                            } else {
                                option_row(
                                    ("question-option", page * 16 + oi),
                                    oi + 1,
                                    o.label.clone(),
                                    o.description.clone(),
                                    picked || oi == row,
                                    &p,
                                )
                                .items_start()
                            };
                            row_el.on_click(cx.listener(move |this, _, window, cx| {
                                this.card_row = oi;
                                this.pick(oi, window, cx)
                            }))
                        }))
                        .children(other.map(|other| {
                            h_flex()
                                .id(("question-typed", page))
                                .w_full()
                                .gap_3()
                                .px_3()
                                .py_1()
                                .rounded(px(12.))
                                .text_sm()
                                .items_start()
                                .map(|r| {
                                    if typed {
                                        r.bg(p.selected)
                                    } else if row == typed_row {
                                        r.bg(p.hover)
                                    } else {
                                        r.hover(|r| r.bg(p.hover))
                                    }
                                })
                                .child(number(typed_row + 1, typed || row == typed_row, &p))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(Input::new(&other).appearance(false).small()),
                                )
                        })),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .px_1()
                        .child(hint(
                            "Use Tab / arrow keys or a number to choose, then Enter to confirm",
                            &p,
                        ))
                        .child(
                            Button::new("skip-questions")
                                .outline()
                                .small()
                                .label("Dismiss")
                                .tooltip("Esc")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.answer_questions(false, window, cx)
                                })),
                        )
                        .child(
                            Button::new("submit-answers")
                                .primary()
                                .small()
                                .label(if pending.is_last_page() {
                                    "Submit"
                                } else {
                                    "Continue"
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.advance_questions(window, cx)
                                })),
                        ),
                ),
        )
    }

    pub(crate) fn render_plan(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let pending = self.plan.as_ref()?;
        let p = style::palette(cx);
        let typed = pending
            .feedback
            .as_ref()
            .is_some_and(|f| !f.read(cx).value().trim().is_empty());
        // Typed feedback is what Enter and Confirm send, so it is the
        // highlighted row.
        let row = if plan_confirm_approves(self.card_row, typed) {
            0
        } else {
            1
        };
        Some(
            card(&p)
                .key_context(PLAN_CONTEXT)
                .track_focus(&self.permission_focus)
                .on_key_down(cx.listener(Self::card_key))
                .child(
                    v_flex()
                        .gap_2()
                        .child(card_title("Plan ready", None, &p))
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .child("Approve this plan and start implementing?"),
                        )
                        .child(
                            div()
                                .id("plan")
                                .max_h(px(280.))
                                .overflow_y_scroll()
                                .px_3()
                                .rounded(px(10.))
                                .bg(p.panel)
                                .border_1()
                                .border_color(p.border)
                                .child(TextView::new(&pending.plan).selectable(true)),
                        ),
                )
                .child(
                    v_flex()
                        .gap_0p5()
                        .child(
                            option_row(
                                "approve-plan",
                                1,
                                "Approve",
                                "Exit plan mode and start implementation.",
                                row == 0,
                                &p,
                            )
                            .on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.answer_plan(true, window, cx)
                                }),
                            ),
                        )
                        .children(pending.feedback.as_ref().map(|f| {
                            h_flex()
                                .id("plan-feedback")
                                .w_full()
                                .gap_3()
                                .px_3()
                                .py_1()
                                .rounded(px(12.))
                                .text_sm()
                                .map(|r| {
                                    if row == 1 {
                                        r.bg(p.selected)
                                    } else {
                                        r.hover(|r| r.bg(p.hover))
                                    }
                                })
                                .child(number(2, row == 1, &p))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .child(Input::new(f).appearance(false).small()),
                                )
                        })),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .px_1()
                        .child(hint(
                            "1 approves; type what to change and press Enter to keep planning",
                            &p,
                        ))
                        .child(
                            Button::new("keep-planning")
                                .outline()
                                .small()
                                .label("Keep planning")
                                .tooltip("Esc")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.answer_plan(false, window, cx)
                                })),
                        )
                        .child(
                            Button::new("submit-plan")
                                .primary()
                                .small()
                                .label("Confirm")
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.confirm_plan(window, cx)
                                    }),
                                ),
                        ),
                ),
        )
    }

    /// ZCode's todo panel: one row with the current task and the count,
    /// opening to the whole list.
    pub(crate) fn render_todos(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.todos.is_empty() || self.todos.iter().all(|t| t.status == "completed") {
            return None;
        }
        let p = style::palette(cx);
        let done = self
            .todos
            .iter()
            .filter(|t| t.status == "completed")
            .count();
        let current = self
            .todos
            .iter()
            .find(|t| t.status == "in_progress")
            .or_else(|| self.todos.iter().find(|t| t.status != "completed"))
            .map_or(String::new(), |t| t.content.clone());
        let open = self.todos_open;
        Some(
            v_flex()
                .w_full()
                .px_1()
                .py_1()
                .rounded(px(12.))
                .border_1()
                .border_color(p.border)
                .bg(p.raised)
                .text_sm()
                .child(
                    h_flex()
                        .id("todos-toggle")
                        .gap_2()
                        .px_2()
                        .py_0p5()
                        .rounded(px(8.))
                        .cursor_pointer()
                        .hover(|r| r.bg(p.hover))
                        .tooltip(|window, cx| Tooltip::new("Toggle todo panel").build(window, cx))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.todos_open = !this.todos_open;
                            cx.notify();
                        }))
                        .child(Icon::new(Lucide::ListTodo).small().text_color(p.muted))
                        .child(div().font_weight(FontWeight::MEDIUM).child("Todo"))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(p.faint)
                                .when(!open, |d| d.child(current)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(p.faint)
                                .child(format!("{done}/{}", self.todos.len())),
                        )
                        .child(
                            Icon::new(if open {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronUp
                            })
                            .small()
                            .text_color(p.faint),
                        ),
                )
                .when(open, |panel| {
                    panel.child(
                        v_flex()
                            .id("todos")
                            .max_h(px(220.))
                            .overflow_y_scroll()
                            .px_2()
                            .pb_1()
                            .children(self.todos.iter().map(|t| {
                                let (icon, icon_color, text_color) = match t.status.as_str() {
                                    "completed" => {
                                        (Icon::new(IconName::CircleCheck), p.success, p.faint)
                                    }
                                    "in_progress" => (Icon::new(Lucide::CircleDot), p.text, p.text),
                                    _ => (Icon::new(Lucide::Circle), p.faint, p.muted),
                                };
                                h_flex()
                                    .gap_2()
                                    .py_1()
                                    .child(icon.small().text_color(icon_color))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_color(text_color)
                                            .when(t.status == "completed", |d| d.line_through())
                                            .child(t.content.clone()),
                                    )
                            })),
                    )
                }),
        )
    }
}

/// What a permission asks about, as a muted code block.
fn code_block(text: &str, p: &Palette, cx: &App) -> impl IntoElement + use<> {
    div()
        .id("permission-preview")
        .w_full()
        .max_h(px(200.))
        .overflow_y_scroll()
        .px_3()
        .py_2()
        .rounded(px(10.))
        .bg(p.panel)
        .border_1()
        .border_color(p.border)
        .text_xs()
        .font_family(cx.theme().mono_font_family.clone())
        .text_color(p.muted)
        .child(text.to_string())
}

fn checkbox(checked: bool, p: &Palette, cx: &App) -> impl IntoElement + use<> {
    div()
        .size_4()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .border_1()
        .map(|b| {
            if checked {
                b.border_color(cx.theme().primary)
                    .bg(cx.theme().primary)
                    .text_color(cx.theme().primary_foreground)
                    .child(Icon::new(IconName::Check).xsmall())
            } else {
                b.border_color(p.border)
            }
        })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use agentex_core::Followup;

    use super::{
        Decision, PendingPermission, PermissionReply, Waiting, agent_name, digit_row, oneshot,
        plan_confirm_approves, queued_label, step,
    };

    #[test]
    fn typed_plan_feedback_is_never_dropped_by_confirm() {
        // Approve highlighted, nothing typed: Enter and Confirm approve.
        assert!(plan_confirm_approves(0, false));
        // Feedback typed (e.g. after clicking into the field): keep planning.
        assert!(!plan_confirm_approves(0, true));
        assert!(!plan_confirm_approves(1, true));
        // The feedback row picked, even empty: keep planning.
        assert!(!plan_confirm_approves(1, false));
    }

    #[test]
    fn queued_labels_say_what_they_wait_for() {
        let explore = Waiting {
            name: agentex_core::tools::AGENT_TOOL,
            summary: "Map the repo (Explore)",
            elapsed: Duration::from_secs(125),
        };
        assert_eq!(
            queued_label(Followup::Queue, Some(&explore)),
            "Queued · waiting for subagent Explore (2m 5s)"
        );
        assert_eq!(
            queued_label(Followup::Guide, Some(&explore)),
            "Guide · joins after subagent Explore (2m 5s)"
        );
        let bash = Waiting {
            name: "bash",
            summary: "cargo test",
            elapsed: Duration::from_secs(43),
        };
        assert_eq!(
            queued_label(Followup::Queue, Some(&bash)),
            "Queued · waiting for the bash call (43s)"
        );
        assert_eq!(queued_label(Followup::Queue, None), "Queued · next turn");
        assert_eq!(queued_label(Followup::Guide, None), "Guide · this turn");
    }

    #[test]
    fn agent_names_come_from_the_summary() {
        assert_eq!(agent_name("Map the repo (Explore)"), "Explore");
        assert_eq!(agent_name("Map the repo"), "Map the repo");
        assert_eq!(agent_name("a (b) (Explore)"), "Explore");
        assert_eq!(agent_name("odd ()"), "odd ()");
        assert_eq!(agent_name("(Explore)"), "(Explore)");
    }

    fn permission(allow_always: bool, project_rules: &[&str]) -> PendingPermission {
        let (tx, _rx) = oneshot::channel();
        PendingPermission {
            tool: "bash".into(),
            summary: "ls".into(),
            diff: None,
            allow_always,
            project_rules: project_rules.iter().map(|r| r.to_string()).collect(),
            rules_file: super::AGENTEX_RULES,
            subagent: None,
            reply: PermissionReply::Tool(tx),
        }
    }

    #[test]
    fn permission_options_follow_what_is_offered() {
        let decisions = |p: &PendingPermission| -> Vec<Decision> {
            p.options().iter().map(|o| o.decision).collect()
        };
        assert_eq!(
            decisions(&permission(false, &[])),
            [Decision::Allow, Decision::Deny]
        );
        let all = permission(true, &["Bash(ls:*)"]);
        assert_eq!(
            decisions(&all),
            [
                Decision::Allow,
                Decision::AllowAlways,
                Decision::AllowProject,
                Decision::Deny
            ]
        );
        assert_eq!(
            all.options()[2].description,
            "Adds Bash(ls:*) to .agentex/config.toml"
        );
        let (tx, _rx) = oneshot::channel();
        let hooks = PendingPermission {
            reply: PermissionReply::HookTrust(tx),
            ..permission(true, &["x"])
        };
        assert_eq!(decisions(&hooks), [Decision::Allow, Decision::Deny]);
    }

    #[test]
    fn rows_wrap_and_digits_pick() {
        assert_eq!(step(0, -1, 3), 2);
        assert_eq!(step(2, 1, 3), 0);
        assert_eq!(step(1, 1, 3), 2);
        assert_eq!(step(0, 1, 0), 0);
        assert_eq!(digit_row("1", 3), Some(0));
        assert_eq!(digit_row("3", 3), Some(2));
        assert_eq!(digit_row("4", 3), None);
        assert_eq!(digit_row("0", 3), None);
        assert_eq!(digit_row("a", 3), None);
    }
}
