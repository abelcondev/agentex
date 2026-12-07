//! The composer: the prompt box, its attachments and controls.

use super::*;

/// An image waiting in the composer to go with the next prompt.
pub(crate) struct Attached {
    pub(crate) source: ImageSource,
    pub(crate) preview: Arc<Image>,
    /// File name, or "Pasted image".
    pub(crate) name: SharedString,
}

/// A message sent while a turn runs, waiting to go to the model.
pub(crate) struct Queued {
    pub(crate) id: u64,
    pub(crate) text: String,
    /// Kept to show it once sent, or to give it back if it is dropped.
    pub(crate) attachments: Vec<Attached>,
    pub(crate) mode: Followup,
}

impl AgentexApp {
    pub(crate) fn render_attachments(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if self.attachments.is_empty() {
            return None;
        }
        Some(
            AttachmentGroup::new("attachments").children(self.attachments.iter().enumerate().map(
                |(i, a)| {
                    Attachment::new()
                        .id(("attachment", i))
                        .small()
                        .tooltip(a.name.clone())
                        .media(AttachmentMedia::new().src(a.preview.clone()))
                        .on_remove(cx.listener(move |this, _, _, cx| {
                            if i < this.attachments.len() {
                                this.attachments.remove(i);
                            }
                            cx.notify();
                        }))
                },
            )),
        )
    }
}

impl AgentexApp {
    /// The transcript and, under it, the cards and the composer.
    pub(crate) fn render_conversation(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = style::palette(cx);
        let items: Vec<AnyElement> = self
            .items
            .iter()
            .enumerate()
            .map(|(ix, item)| self.render_item(ix, item, cx))
            .collect();
        let empty = items.is_empty();
        let status = if self.running { "Working…" } else { "" };
        let usage = format!(
            "{} in · {} cached · {} out",
            self.usage.input_tokens, self.usage.cache_read_tokens, self.usage.output_tokens
        );
        let model = match &self.provider.effort {
            Some(e) => format!("{} · {} · {e}", self.provider.name, self.provider.model),
            None => format!("{} · {}", self.provider.name, self.provider.model),
        };
        v_flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(
                div()
                    .id("transcript")
                    .flex_1()
                    .w_full()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .vertical_scrollbar(&self.scroll)
                    .child(
                        v_flex()
                            .w_full()
                            .max_w(style::CONTENT_WIDTH)
                            .mx_auto()
                            .px_6()
                            .py_4()
                            .gap_3()
                            .when(empty, |d| {
                                d.child(
                                    div()
                                        .pt_24()
                                        .text_center()
                                        .text_color(p.muted)
                                        .child(format!(
                                            "What should we build in {}?",
                                            self.cwd.display()
                                        )),
                                )
                            })
                            .children(items),
                    ),
            )
            .child(
                v_flex()
                    .w_full()
                    .max_w(style::CONTENT_WIDTH)
                    .mx_auto()
                    .px_6()
                    .pb_4()
                    .gap_2()
                    .children(self.render_todos(cx))
                    .children(self.render_permission(cx))
                    .children(self.render_questions(cx))
                    .children(self.render_plan(cx))
                    .children(self.render_queued(cx))
                    .child({
                        let this = cx.entity().downgrade();
                        v_flex()
                            .key_context(COMPOSER_CONTEXT)
                            .gap_2()
                            .rounded_lg()
                            .drag_over::<ExternalPaths>(|style, _, _, cx| {
                                style.bg(cx.theme().drop_target)
                            })
                            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                                this.drop_paths(paths, window, cx)
                            }))
                            .children(self.render_attachments(cx))
                            .child(Textarea::new(&self.input).on_paste(move |item, _, cx| {
                                this.update(cx, |this, cx| this.paste(item, cx))
                                    .unwrap_or(false)
                            }))
                    })
                    .child(
                        h_flex()
                            .gap_2()
                            .text_xs()
                            .text_color(p.muted)
                            .child(
                                Button::new("mode")
                                    .ghost()
                                    .xsmall()
                                    .label(self.mode.label())
                                    .when(self.mode == Mode::Bypass, |b| b.text_color(p.warning))
                                    .tooltip("Permission mode (Shift+Tab)")
                                    .on_click(cx.listener(|this, _, _, cx| this.cycle_mode(cx))),
                            )
                            .child(
                                Button::new("provider")
                                    .ghost()
                                    .xsmall()
                                    .label(model)
                                    .tooltip("Provider and model settings")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_settings(window, cx)
                                    })),
                            )
                            .child(status)
                            .child(div().flex_1())
                            .child(
                                Button::new("followup")
                                    .ghost()
                                    .xsmall()
                                    .label(match self.followup {
                                        Followup::Queue => "While working: queue",
                                        Followup::Guide => "While working: guide",
                                    })
                                    .tooltip(match self.followup {
                                        Followup::Queue => {
                                            "Messages sent while the agent works wait for the next turn. Click to guide the running turn instead."
                                        }
                                        Followup::Guide => {
                                            "Messages sent while the agent works join the running turn. Click to queue them instead."
                                        }
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| this.toggle_followup(cx))),
                            )
                            .child(usage)
                            .child(if self.running {
                                Button::new("stop")
                                    .danger()
                                    .small()
                                    .label("Stop")
                                    .tooltip("Esc")
                                    .on_click(cx.listener(|this, _, _, cx| this.stop(cx)))
                            } else {
                                Button::new("send")
                                    .primary()
                                    .small()
                                    .label("Send")
                                    .on_click(
                                        cx.listener(|this, _, window, cx| this.submit(window, cx)),
                                    )
                            }),
                    ),
            )
    }
}
