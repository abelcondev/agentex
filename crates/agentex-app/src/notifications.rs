//! The side pane's Notifications tab, the bell at the rail's foot: the
//! tasks that need the user (see [`crate::attention`]), then the notices of
//! turns that ended unseen and of tasks that started needing the user. A
//! click opens the task and marks its notice read.

use super::*;
use crate::attention::Status;
use crate::icons::Lucide;
use crate::sidebar::{folder_name, title_of};
use crate::style::{self, IconSize, Palette};

/// A row of the list.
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
        self.workspace.session(id)
    }

    /// The list's rows: tasks that need the user, then the inbox,
    /// without the tasks already listed as needing the user.
    fn bell_entries(&self) -> (Vec<Entry>, Vec<Entry>) {
        let waiting: Vec<Entry> = self
            .notifications
            .needing()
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
            .notifications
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

    /// How many tasks need the user, and how many notices are unread
    /// (not counting those tasks): the rail's dot and the pane's header.
    pub(crate) fn notification_counts(&self) -> (usize, usize) {
        let (waiting, recent) = self.bell_entries();
        (waiting.len(), recent.iter().filter(|e| !e.read).count())
    }

    /// The Notifications tab: its actions, then what needs the user, then
    /// the recent notices.
    pub(crate) fn render_notifications(&self, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let (waiting, recent) = self.bell_entries();
        let unread = recent.iter().filter(|e| !e.read).count();
        self.render_inbox(waiting, recent, unread, p, cx)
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
        v_flex()
            .size_full()
            .when(unread > 0 || !recent.is_empty(), |d| {
                d.child(
                    h_flex()
                        .flex_none()
                        .px_2()
                        .pt_2()
                        .gap_1()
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
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.notifications.mark_all_read();
                                        cx.notify();
                                    },
                                )),
                            )
                        })
                        .when(!recent.is_empty(), |d| {
                            d.child(
                                sidebar::icon_button("bell-clear", Lucide::Trash, "Clear finished")
                                    .size(style::ROW_BUTTON)
                                    .rounded(style::RADIUS_SM)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.notifications.clear_inbox();
                                        cx.notify();
                                    })),
                            )
                        }),
                )
            })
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
                    .flex_1()
                    .min_h_0()
                    .px_2()
                    .pb_2()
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
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_from_list(&id, cx);
                this.notifications.mark_read(&id);
                // A drawer over the whole panel would hide the task it opened;
                // beside it, the keys go to that task's composer.
                if this.drawer_fit(window) == Some(side::DrawerFit::Over) {
                    this.close_side(window, cx);
                } else {
                    this.focus_home(window, cx);
                }
                cx.notify();
            }))
            .into_any_element()
    }
}
