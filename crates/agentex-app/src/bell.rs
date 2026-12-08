//! The bell in the header, left of the side pane toggle: how many tasks need the user, and a
//! popover listing them, the ones waiting on a card first, then the turns
//! that ended unseen. A click opens the task.

use gpui_kit::component::popover::Popover;

use super::*;
use crate::icons::Lucide;
use crate::notify::Outcome;
use crate::sidebar::{Status, folder_name, title_of};
use crate::style::{self, Palette};

/// A row of the popover.
struct Entry {
    session_id: String,
    title: String,
    project: String,
    status: Status,
    /// What it waits on, or how the turn ended.
    what: String,
    /// When it ended, for finished turns.
    at: Option<u64>,
    read: bool,
}

impl AgentexApp {
    /// What the open or a parked conversation waits on, if anything.
    fn waiting_on(&self, id: &str) -> Option<String> {
        let (pending, questions, plan) = if id == self.session_id {
            (&self.pending, self.questions.is_some(), self.plan.is_some())
        } else {
            let c = self.parked(id)?;
            (&c.pending, c.questions.is_some(), c.plan.is_some())
        };
        if let Some(p) = pending.front() {
            let tool = if p.tool.is_empty() { "a tool" } else { &p.tool };
            return Some(format!("Permission to use {tool}"));
        }
        if questions {
            return Some("Asks you a question".into());
        }
        plan.then(|| "Plan ready for your approval".into())
    }

    fn meta(&self, id: &str) -> Option<&SessionMeta> {
        self.sessions.iter().find(|m| m.id == id)
    }

    /// The popover's rows: tasks waiting on the user, then the inbox.
    fn bell_entries(&self) -> (Vec<Entry>, Vec<Entry>) {
        let ids = std::iter::once(self.session_id.as_str())
            .chain(self.parked.iter().map(|c| c.session_id.as_str()));
        let waiting = ids
            .filter_map(|id| {
                let what = self.waiting_on(id)?;
                let meta = self.meta(id)?;
                Some(Entry {
                    session_id: id.to_string(),
                    title: title_of(meta),
                    project: folder_name(&meta.cwd),
                    status: Status::Waiting,
                    what,
                    at: None,
                    read: false,
                })
            })
            .collect();
        let recent = self
            .inbox
            .notices()
            .iter()
            .filter_map(|n| {
                let meta = self.meta(&n.session_id)?;
                let status = match n.outcome {
                    Outcome::Done => Status::Done,
                    Outcome::Failed => Status::Failed,
                };
                Some(Entry {
                    session_id: n.session_id.clone(),
                    title: title_of(meta),
                    project: folder_name(&meta.cwd),
                    status,
                    what: status.label().into(),
                    at: Some(n.at),
                    read: n.read,
                })
            })
            .collect();
        (waiting, recent)
    }

    /// The bell button with its count, and its popover.
    pub(crate) fn render_bell(&self, id: &'static str, cx: &mut Context<Self>) -> AnyElement {
        let p = style::palette(cx);
        let (waiting, recent) = self.bell_entries();
        let unread = self.inbox.unread_count();
        let count = waiting.len() + unread;
        // The most urgent color: waiting, then failed, then finished.
        let failed = recent.iter().any(|e| !e.read && e.status == Status::Failed);
        let color = if !waiting.is_empty() {
            p.warning
        } else if failed {
            p.danger
        } else {
            p.info
        };
        let badge = (count > 0).then(|| {
            div()
                .absolute()
                .top(px(1.))
                .right(px(1.))
                .min_w(px(14.))
                .h(px(14.))
                .px(px(3.))
                .rounded_full()
                .bg(color)
                .text_color(gpui_kit::white())
                .text_size(px(9.))
                .font_weight(FontWeight::SEMIBOLD)
                .flex()
                .items_center()
                .justify_center()
                .child(if count > 9 {
                    "9+".to_string()
                } else {
                    count.to_string()
                })
        });
        let body = self.render_inbox(waiting, recent, unread, &p, cx);
        div()
            .relative()
            .child(
                Popover::new(id)
                    .anchor(Anchor::TopRight)
                    .open(self.bell_open)
                    .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                        this.bell_open = *open;
                        cx.notify();
                    }))
                    .trigger(sidebar::icon_button(
                        SharedString::from(format!("{id}-button")),
                        IconName::Bell,
                        "Notifications",
                    ))
                    .child(body),
            )
            .children(badge)
            .into_any_element()
    }

    fn render_inbox(
        &self,
        waiting: Vec<Entry>,
        recent: Vec<Entry>,
        unread: usize,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let empty = waiting.is_empty() && recent.is_empty();
        let label = |text: &'static str| {
            div()
                .px_2()
                .pt_3()
                .pb_1()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.faint)
                .child(text)
        };
        let count = waiting.len() + unread;
        v_flex()
            .w(px(360.))
            .child(
                h_flex()
                    .pl_2()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Notifications"),
                    )
                    .when(count > 0, |d| {
                        d.child(
                            div()
                                .px_1p5()
                                .rounded_full()
                                .bg(p.hover)
                                .text_xs()
                                .text_color(p.muted)
                                .child(count.to_string()),
                        )
                    })
                    .child(div().flex_1())
                    .when(unread > 0, |d| {
                        d.child(
                            sidebar::icon_button(
                                "bell-read-all",
                                IconName::Check,
                                "Mark all as read",
                            )
                            .xsmall()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.inbox.mark_all_read();
                                cx.notify();
                            })),
                        )
                    })
                    .when(!recent.is_empty(), |d| {
                        d.child(
                            sidebar::icon_button("bell-clear", Lucide::Trash, "Clear finished")
                                .xsmall()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.inbox.clear();
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .when(empty, |d| {
                d.child(
                    v_flex()
                        .py_8()
                        .gap_2()
                        .items_center()
                        .child(
                            h_flex()
                                .size(px(36.))
                                .rounded_full()
                                .bg(p.hover)
                                .justify_center()
                                .text_color(p.muted)
                                .child(Icon::new(Lucide::BellOff).small()),
                        )
                        .child(div().text_sm().child("You're all caught up"))
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child("Tasks that finish or need you show up here."),
                        ),
                )
            })
            .child(
                v_flex()
                    .id("bell-list")
                    .max_h(px(440.))
                    .overflow_y_scroll()
                    .when(!waiting.is_empty(), |d| {
                        d.child(label("Needs you")).children(
                            waiting
                                .into_iter()
                                .enumerate()
                                .map(|(ix, e)| self.render_entry("bell-waiting", ix, e, p, cx)),
                        )
                    })
                    .when(!recent.is_empty(), |d| {
                        d.child(label("Recent")).children(
                            recent
                                .into_iter()
                                .enumerate()
                                .map(|(ix, e)| self.render_entry("bell-recent", ix, e, p, cx)),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_entry(
        &self,
        kind: &'static str,
        ix: usize,
        e: Entry,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = e.session_id.clone();
        let fresh = !e.read;
        let (icon, color): (Icon, Hsla) = match e.status {
            Status::Waiting => (Icon::new(Lucide::Hand), p.warning),
            Status::Failed => (Icon::new(IconName::CircleX), p.danger),
            _ => (Icon::new(IconName::CircleCheck), p.success),
        };
        let tile = h_flex()
            .flex_none()
            .size(px(28.))
            .rounded_lg()
            .justify_center()
            .bg(color.opacity(0.14))
            .text_color(color)
            .when(!fresh, |d| d.opacity(0.55))
            .child(icon.small());
        h_flex()
            .id((kind, ix))
            .px_2()
            .py_2()
            .gap_2p5()
            .rounded_lg()
            .cursor_pointer()
            .hover(|d| d.bg(p.hover))
            .child(tile)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .text_color(if fresh { p.text } else { p.muted })
                                    .when(fresh, |d| d.font_weight(FontWeight::MEDIUM))
                                    .child(e.title),
                            )
                            .children(e.at.map(|at| {
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(p.faint)
                                    .child(style::short_ago(at))
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .text_xs()
                            .min_w_0()
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(if fresh { color } else { p.muted })
                                    .child(e.what),
                            )
                            .child(div().text_color(p.faint).child("·"))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(p.muted)
                                    .child(e.project),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .size(px(7.))
                    .rounded_full()
                    // Waiting rows need no "new" mark: they wait until answered.
                    .when(fresh && e.at.is_some(), |d| d.bg(p.info)),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.bell_open = false;
                this.open_from_list(&id, cx);
                this.inbox.mark_read(&id);
                cx.notify();
            }))
            .into_any_element()
    }
}
