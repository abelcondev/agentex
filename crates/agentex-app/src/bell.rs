//! The bell in the header, left of the side pane toggle: how many tasks need the user, and a
//! popover listing them (see [`crate::attention`]), then the notices of
//! turns that ended unseen and of tasks that started needing the user. A
//! click opens the task.

use gpui_kit::component::popover::Popover;

use super::*;
use crate::attention::Status;
use crate::icons::Lucide;
use crate::sidebar::{folder_name, title_of};
use crate::style::{self, IconSize, Palette};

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
    fn meta(&self, id: &str) -> Option<&SessionMeta> {
        self.sessions.iter().find(|m| m.id == id)
    }

    /// The popover's rows: tasks that need the user, then the inbox,
    /// without the tasks already listed as needing the user.
    fn bell_entries(&self) -> (Vec<Entry>, Vec<Entry>) {
        let waiting: Vec<Entry> = self
            .needing
            .iter()
            .cloned()
            .filter_map(|(id, status)| {
                let meta = self.meta(&id)?;
                Some(Entry {
                    title: title_of(meta),
                    project: folder_name(&meta.cwd),
                    what: self.status_detail(&id, status),
                    session_id: id,
                    status,
                    at: None,
                    read: false,
                })
            })
            .collect();
        let recent = self
            .inbox
            .notices()
            .iter()
            .filter(|n| !waiting.iter().any(|w| w.session_id == n.session_id))
            .filter_map(|n| {
                let meta = self.meta(&n.session_id)?;
                Some(Entry {
                    session_id: n.session_id.clone(),
                    title: title_of(meta),
                    project: folder_name(&meta.cwd),
                    status: n.status,
                    what: n.status.label().into(),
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
        let unread = recent.iter().filter(|e| !e.read).count();
        let count = waiting.len() + unread;
        // The most urgent color: waiting, then failed, then finished.
        let failed = recent
            .iter()
            .any(|e| !e.read && e.status == Status::Blocked);
        // Only what waits on the user is ember; a soft fill behind the count.
        let (color, fill) = if !waiting.is_empty() {
            (p.ember, p.ember_soft)
        } else if failed {
            (p.danger, p.danger_soft)
        } else {
            (p.ink_2, p.selected)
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
                .bg(p.panel)
                .child(div().absolute().inset_0().rounded_full().bg(fill))
                .text_color(color)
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
                            .size(style::ROW_BUTTON)
                            .rounded(style::RADIUS_SM)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.inbox.mark_all_read();
                                cx.notify();
                            })),
                        )
                    })
                    .when(!recent.is_empty(), |d| {
                        d.child(
                            sidebar::icon_button("bell-clear", Lucide::Trash, "Clear finished")
                                .size(style::ROW_BUTTON)
                                .rounded(style::RADIUS_SM)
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
                                .child(Icon::new(Lucide::BellOff).medium()),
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
        let (icon, color) = e.status.icon(p);
        let icon = Icon::new(icon);
        let tile = h_flex()
            .flex_none()
            .size(px(28.))
            .rounded_lg()
            .justify_center()
            .bg(color.opacity(0.14))
            .text_color(color)
            .when(!fresh, |d| d.opacity(0.55))
            .child(icon.medium());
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
                                    .text_color(if fresh { p.ink } else { p.muted })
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
                    .when(fresh && e.at.is_some(), |d| d.bg(p.ember)),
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
