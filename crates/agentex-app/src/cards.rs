//! What waits for the user above the composer: permission, question and
//! plan cards, the todo list and queued messages.

use super::*;

pub(crate) struct PendingPermission {
    pub(crate) tool: String,
    pub(crate) summary: String,
    pub(crate) diff: Option<DiffView>,
    pub(crate) allow_always: bool,
    /// Rules "always allow in this project" saves; empty when not offered.
    pub(crate) project_rules: Vec<String>,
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

/// Questions from ask_user_question waiting for answers.
pub(crate) struct PendingQuestions {
    pub(crate) questions: Vec<Question>,
    /// Indexes of the picked options, per question.
    pub(crate) picked: Vec<Vec<usize>>,
    /// The typed "Other" answer, per question (empty until first rendered).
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
}

/// A plan from exit_plan_mode waiting for approval.
pub(crate) struct PendingPlan {
    pub(crate) plan: Entity<TextViewState>,
    /// What to change, for "Keep planning" (made in render, which has the
    /// window).
    pub(crate) feedback: Option<Entity<InputState>>,
    pub(crate) reply: oneshot::Sender<PlanReply>,
}

impl AgentexApp {
    /// The messages waiting while the agent works.
    pub(crate) fn render_queued(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.queued.is_empty() {
            return None;
        }
        Some(
            v_flex()
                .w_full()
                .gap_1()
                .text_sm()
                .children(self.queued.iter().map(|q| {
                    let id = q.id;
                    let label = match q.mode {
                        Followup::Queue => "Queued · next turn",
                        Followup::Guide => "Guide · this turn",
                    };
                    let mut text = q.text.lines().next().unwrap_or("").to_string();
                    if !q.attachments.is_empty() {
                        text.push_str(&format!(" (+{} image)", q.attachments.len()));
                    }
                    h_flex()
                        .id(("queued", id as usize))
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().muted)
                        .child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(label),
                        )
                        .child(div().flex_1().min_w_0().truncate().child(text))
                        .child(
                            Button::new(("unqueue", id as usize))
                                .ghost()
                                .xsmall()
                                .label("Edit")
                                .tooltip("Take it back into the composer")
                                .on_click(cx.listener(move |this, _, _, cx| this.unqueue(id, cx))),
                        )
                })),
        )
    }

    pub(crate) fn render_permission(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let p = self.pending.front()?;
        let (title, allow, deny) = match p.reply {
            PermissionReply::HookTrust(_) => (
                "This project's .agentex/config.toml runs these hooks. Trust them?".to_string(),
                "Trust",
                "Don’t trust",
            ),
            PermissionReply::Tool(_) => (
                match &p.subagent {
                    Some(a) => format!("Allow {}? (subagent: {a})", p.tool),
                    None => format!("Allow {}?", p.tool),
                },
                "Allow",
                "Deny",
            ),
        };
        Some(
            v_flex()
                .key_context(PERMISSION_CONTEXT)
                .track_focus(&self.permission_focus)
                .w_full()
                .gap_2()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().warning)
                .child(div().text_sm().child(title))
                .map(|card| match &p.diff {
                    Some(d) => card.child(d.render(cx)),
                    None => card.child(
                        div()
                            .text_xs()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_color(cx.theme().muted_foreground)
                            .child(first_lines(&p.summary, 12)),
                    ),
                })
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("allow")
                                .primary()
                                .small()
                                .label(allow)
                                .tooltip("Enter")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.respond(Decision::Allow, window, cx)
                                })),
                        )
                        .when(p.allow_always, |row| {
                            row.child(
                                Button::new("always")
                                    .outline()
                                    .small()
                                    .label(format!("Allow {} this session", p.tool))
                                    .tooltip("A")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.respond(Decision::AllowAlways, window, cx)
                                    })),
                            )
                        })
                        .when(!p.project_rules.is_empty(), |row| {
                            row.child(
                                Button::new("project")
                                    .outline()
                                    .small()
                                    .label("Always allow in this project")
                                    .tooltip("P")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.respond(Decision::AllowProject, window, cx)
                                    })),
                            )
                        })
                        .child(
                            Button::new("deny")
                                .ghost()
                                .small()
                                .label(deny)
                                .tooltip("Esc")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.respond(Decision::Deny, window, cx)
                                })),
                        ),
                )
                .when(!p.project_rules.is_empty(), |card| {
                    card.child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child(format!(
                                "\u{201c}Always allow in this project\u{201d} adds {} to .agentex/config.toml",
                                p.project_rules.join(", ")
                            )),
                    )
                }),
        )
    }

    pub(crate) fn render_questions(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let p = self.questions.as_ref()?;
        let lone_single = p.questions.len() == 1 && !p.questions[0].multi_select;
        Some(
            v_flex()
                .key_context(QUESTION_CONTEXT)
                .track_focus(&self.permission_focus)
                .w_full()
                .gap_3()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().info)
                .children(p.questions.iter().enumerate().map(|(qi, q)| {
                    v_flex()
                        .gap_1p5()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    div()
                                        .px_1p5()
                                        .rounded_sm()
                                        .bg(cx.theme().secondary)
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(q.header.clone()),
                                )
                                .child(div().text_sm().child(q.question.clone()))
                                .when(q.multi_select, |row| {
                                    row.child(
                                        div()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("(pick any)"),
                                    )
                                }),
                        )
                        .child(h_flex().gap_2().flex_wrap().children(
                            q.options.iter().enumerate().map(|(oi, o)| {
                                let button = Button::new(("option", qi * 8 + oi))
                                    .small()
                                    .label(o.label.clone())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.pick(qi, oi, window, cx)
                                    }));
                                let button = if p.picked[qi].contains(&oi) {
                                    button.primary()
                                } else {
                                    button.outline()
                                };
                                if o.description.is_empty() {
                                    button
                                } else {
                                    button.tooltip(o.description.clone())
                                }
                            }),
                        ))
                        .child(Input::new(&p.other[qi]).small())
                }))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("submit-answers")
                                .primary()
                                .small()
                                .label(if lone_single {
                                    "Send answer"
                                } else {
                                    "Send answers"
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.answer_questions(true, window, cx)
                                })),
                        )
                        .child(
                            Button::new("skip-questions")
                                .ghost()
                                .small()
                                .label("Skip")
                                .tooltip("Esc")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.answer_questions(false, window, cx)
                                })),
                        ),
                ),
        )
    }

    pub(crate) fn render_plan(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let p = self.plan.as_ref()?;
        Some(
            v_flex()
                .key_context(PLAN_CONTEXT)
                .track_focus(&self.permission_focus)
                .w_full()
                .gap_2()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(cx.theme().info)
                .child(
                    div()
                        .text_sm()
                        .child("Approve this plan and start implementing?"),
                )
                .child(
                    div()
                        .id("plan")
                        .max_h(px(320.))
                        .overflow_y_scroll()
                        .px_2()
                        .rounded_md()
                        .bg(cx.theme().secondary)
                        .child(TextView::new(&p.plan).selectable(true)),
                )
                .children(p.feedback.as_ref().map(|f| Input::new(f).small()))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Button::new("approve-plan")
                                .primary()
                                .small()
                                .label("Approve")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.answer_plan(true, window, cx)
                                })),
                        )
                        .child(
                            Button::new("keep-planning")
                                .ghost()
                                .small()
                                .label("Keep planning")
                                .tooltip("Esc")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.answer_plan(false, window, cx)
                                })),
                        ),
                ),
        )
    }

    pub(crate) fn render_todos(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.todos.is_empty() || self.todos.iter().all(|t| t.status == "completed") {
            return None;
        }
        Some(
            v_flex()
                .w_full()
                .gap_0p5()
                .text_xs()
                .children(self.todos.iter().map(|t| {
                    let (mark, color) = match t.status.as_str() {
                        "completed" => ("✔", cx.theme().muted_foreground),
                        "in_progress" => ("▶", cx.theme().foreground),
                        _ => ("○", cx.theme().muted_foreground),
                    };
                    h_flex()
                        .gap_1()
                        .text_color(color)
                        .child(div().w_4().flex_none().text_center().child(mark))
                        .child(t.content.clone())
                })),
        )
    }
}
