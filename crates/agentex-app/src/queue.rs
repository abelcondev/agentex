//! The session owns delivery. Keep the rich input and previews in this chat
//! until the session acknowledges each id, even across a turn boundary.
use super::*;

impl AgentexApp {
    pub(crate) fn recover_prompt(&mut self, index: usize, cx: &mut Context<Self>) {
        // A later dictation result or X must never replace the recovered message.
        self.cancel_dictation(cx);
        // Swap instead of overwriting a draft (including inline tokens).
        let current = self.take_draft(cx);
        let held = &mut self.conv_mut().recovered;
        let draft = if current.is_empty() {
            held.remove(index)
        } else {
            std::mem::replace(&mut held[index], current)
        };
        self.show_draft(draft);
        cx.notify();
    }

    pub(crate) fn edit_queued(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, draft)) = self
            .conv()
            .pending_attachments
            .iter()
            .find(|(key, _)| *key == id)
        else {
            return;
        };
        let content = draft.content.clone().unwrap_or_else(|| "".into());
        let editor = cx.new(|cx| TextareaState::new(window, cx).auto_grow(1, 4));
        editor.update(cx, |s, cx| {
            s.set_value(content, window, cx);
            s.focus(window, cx);
        });
        // Not sent while it is edited. Too late if the agent just took it.
        let conv = self.conv_mut();
        if conv.session.hold_pending(id) {
            conv.editing = Some((id, editor));
        }
        cx.notify();
    }

    pub(crate) fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        let conv = self.conv_mut();
        if let Some((id, _)) = conv.editing.take() {
            conv.session.release_pending(id);
            cx.notify();
        }
    }

    pub(crate) fn save_queued(&mut self, cx: &mut Context<Self>) {
        let Some((id, editor)) = self.conv().editing.as_ref() else {
            return;
        };
        let content = editor.read(cx).content();
        let text = content.text().trim().to_owned();
        let id = *id;
        let conv = self.conv_mut();
        let Some((_, draft)) = conv
            .pending_attachments
            .iter_mut()
            .find(|(key, _)| *key == id)
        else {
            return;
        };
        if text.is_empty() && draft.images.is_empty() {
            return;
        }
        // A concurrent pop wins. Never enqueue another copy.
        if conv.session.edit_pending(id, text) {
            draft.content = Some(content);
            // What it says now is the user's word as of now.
            if let Some(at) = conv.asked_queued.get_mut(&id) {
                *at = std::time::Instant::now();
            }
        }
        conv.editing = None;
        cx.notify();
    }

    pub(crate) fn remove_queued(&mut self, id: u64, cx: &mut Context<Self>) {
        let conv = self.conv_mut();
        let (token, chat) = (conv.token, conv.session_id.clone());
        // If the agent's engine has it, the row stays until the engine says
        // whether it gave it back or the agent had taken it.
        if conv.session.remove_pending(id).is_some() {
            let draft = conv.take_pending(id);
            self.continuations.store.dropped(&chat, id);
            if let Some(draft) = draft {
                self.follow_up_removed(&chat, &draft);
            }
            self.queue_shrank(token);
        }
        cx.notify();
    }

    pub(crate) fn render_queue(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let conv = self.conv();
        if conv.pending_attachments.is_empty() && conv.recovered.is_empty() {
            return None;
        }
        let p = style::palette(cx);
        let summary = |draft: &draft::Draft| {
            let text = draft
                .content
                .as_ref()
                .map(|c| c.text().to_string())
                .unwrap_or_default();
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .child(text)
                .when(!draft.images.is_empty(), |d| {
                    d.child(format!("  ·  Images ({})", draft.images.len()))
                })
        };
        let mut list = v_flex()
            .id(("follow-ups", conv.token))
            .min_h(crate::composer_stack::LEAST_ROW)
            .max_h(px(160.))
            .overflow_y_scroll()
            .gap_1()
            .text_sm();
        for (index, draft) in conv.recovered.iter().enumerate() {
            list = list.child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .child(div().text_color(p.muted).child("Unsent"))
                    .child(summary(draft))
                    .child(
                        Button::new(("restore", index))
                            .small()
                            .label("Restore")
                            .tooltip("Move to composer and keep the current draft here")
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.recover_prompt(index, cx)),
                            ),
                    )
                    .child(
                        Button::new(("discard", index))
                            .small()
                            .ghost()
                            .label("Discard")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.conv_mut().recovered.remove(index);
                                cx.notify();
                            })),
                    ),
            );
        }
        for (index, (id, draft)) in conv.pending_attachments.iter().enumerate() {
            let id = *id;
            let removing = conv.session.removing_pending(id);
            // From the local chat: its words can be taken out, not changed.
            let follow_up = follow_up::queued_instruction(draft);
            let label = match (removing, &follow_up) {
                (true, _) => "Removing…".to_string(),
                (false, Some(_)) => "From Project chat · Queued".to_string(),
                (false, None) => format!("Pending {}", index + 1),
            };
            let mut row = h_flex()
                .flex_none()
                .gap_2()
                .child(div().flex_none().text_color(p.muted).child(label));
            if let Some((_, editor)) = conv.editing.as_ref().filter(|(key, _)| *key == id) {
                row = row
                    .child(div().flex_1().min_w_0().child(Textarea::new(editor)))
                    .child(
                        Button::new(("save", id))
                            .small()
                            .label("Save")
                            .on_click(cx.listener(|this, _, _, cx| this.save_queued(cx))),
                    )
                    .child(
                        Button::new(("cancel-edit", id))
                            .small()
                            .ghost()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_edit(cx))),
                    );
            } else {
                row = row
                    .child(match &follow_up {
                        Some(instruction) => div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(instruction.clone()),
                        None => summary(draft),
                    })
                    .when(follow_up.is_none(), |row| {
                        row.child(
                            Button::new(("edit", id))
                                .small()
                                .label("Edit")
                                .disabled(conv.editing.is_some() || conv.stopping || removing)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.edit_queued(id, window, cx)
                                })),
                        )
                    })
                    .child(
                        Button::new(("remove", id))
                            .small()
                            .ghost()
                            .label("Remove")
                            .disabled(conv.stopping || removing)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.remove_queued(id, cx)),
                            ),
                    );
            }
            list = list.child(row);
        }
        Some(list)
    }
}
