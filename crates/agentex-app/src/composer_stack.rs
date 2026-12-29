//! The composer as one stack of cards. The base is an outer panel with the
//! prompt's field set into it; the strip it leaves uncovered on top says
//! where the chat works (project and branch on the left, checkout and
//! context use on the right). What moves around the chat tucks in behind it
//! while there is something to say: the background tasks of this
//! conversation, and over them, in Project chat, the project's worktrees
//! ([`crate::worktrees_card`]).
//!
//! Only headers show until one is opened. One card opens at a time, upward,
//! its list scrolling inside a height that leaves the transcript some room:
//! the base stays where it is, and so do the keys.

use gpui_kit::Stateful;

use super::*;
use crate::icons::Lucide;
use crate::style::{IconSize as _, Palette, TypeExt as _};

/// Height of a card's header, and of the base's strip.
pub(crate) const HEADER: f32 = 36.;
/// The cards' corners. The field's are the same less [`INSET`].
const RADIUS: f32 = 18.;
/// Where the text of the cards and of the base's strip starts and ends.
const EDGE: f32 = 14.;
/// The panel seen around the field.
const INSET: f32 = 4.;
/// How far a card goes on under the one before it, so that one's round
/// corners show it and not the chat behind.
pub(crate) const TUCK: f32 = RADIUS;

/// Height of a window from which the stack and what the chat asks for fit
/// whole, one over the other.
const ASK_FITS_FROM: f32 = 640.;
/// Tallest an open card's list gets where they don't.
const TIGHT_BODY: f32 = 72.;

/// Least height of a list over the stack (what waits to be sent, what comes
/// next) where an open card takes the room: one whole row, the rest scrolls.
pub(crate) const LEAST_ROW: Pixels = px(24.);

/// Tallest an open card's list gets in a window `viewport` tall.
pub(crate) fn max_body(viewport: Pixels) -> Pixels {
    (viewport * 0.42).clamp(px(120.), px(360.))
}

/// Least height of a card in a window too low for the whole stack: an open
/// one's list gives way, down to about a row; headers never do.
pub(crate) fn least_height(open: bool) -> Pixels {
    // Its top border is drawn inside its height.
    px(HEADER + TUCK + 1. + if open { 52. } else { 0. })
}

/// A card of the stack: the base's surface, open at the bottom.
pub(crate) fn card(p: &Palette) -> Div {
    v_flex()
        .w_full()
        .rounded_t(px(RADIUS))
        .bg(p.stack)
        .border_1()
        .border_b_0()
        .border_color(p.hairline)
}

/// A card's header: the whole row opens and closes it, with a click or the
/// keyboard. A click leaves the keys where they are, in the prompt.
pub(crate) fn header(
    id: &'static str,
    icon: AnyElement,
    title: &'static str,
    detail: impl IntoElement,
    open: bool,
    p: &Palette,
) -> Stateful<Div> {
    h_flex()
        .id(id)
        .debug_selector(move || id.into())
        .focusable()
        .tab_stop(true)
        .focus_visible(|d| d.bg(p.hover))
        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
        .flex_none()
        .h(px(HEADER))
        .w_full()
        .px(px(EDGE))
        .gap_2()
        .rounded_t(px(RADIUS))
        .cursor_pointer()
        .type_style(style::LABEL)
        .child(icon)
        .when(!title.is_empty(), |d| {
            d.child(
                div()
                    .flex_none()
                    .type_style(style::UI)
                    .font_weight(style::EMPHASIS)
                    .text_color(p.ink)
                    .child(title),
            )
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .pl(px(6.))
                .overflow_hidden()
                .font_weight(FontWeight::NORMAL)
                .text_color(p.muted)
                .child(detail),
        )
        .child(
            Icon::new(if open {
                IconName::ChevronDown
            } else {
                IconName::ChevronUp
            })
            .medium()
            .flex_none()
            .text_color(p.faint),
        )
}

/// Where a chat's edits land.
#[derive(Debug, PartialEq, Eq)]
struct Checkout {
    icon: Lucide,
    label: &'static str,
    detail: String,
}

impl AgentexApp {
    /// Whether the open chat is its project's Project chat, on the main
    /// checkout: the one the project's worktrees are followed from.
    pub(crate) fn in_project_chat(&self) -> bool {
        self.worktree_draft().is_none() && self.main_checkout() && !self.read_only()
    }

    /// Runs after every notification of the app, before it draws: brings
    /// the stack up to date with what the app knows.
    pub(crate) fn sync_composer_stack(&mut self, cx: &mut Context<Self>) {
        let changed = self.sync_project_activity();
        self.sync_worktrees_card(changed, cx);
    }

    /// Whether the stack has more than its base.
    pub(crate) fn has_cards(&self) -> bool {
        self.worktrees_card.model.shows() || self.activity.open || self.activity.label().is_some()
    }

    /// Whether the chat waits on an answer, in the card over the composer,
    /// in a window too low for both. The question comes first: the stack
    /// shows no closed card, the question scrolls in what is left, and the
    /// prompt stays whole.
    pub(crate) fn tight(&self, window: &Window) -> bool {
        self.conv().has_card() && window.viewport_size().height < px(ASK_FITS_FROM)
    }

    /// What the chat asks, over the composer.
    pub(crate) fn render_ask(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let card = self.render_card(cx)?;
        if !self.tight(window) {
            return Some(card);
        }
        Some(
            div()
                .id("ask")
                .debug_selector(|| "ask".into())
                .w_full()
                .min_h_0()
                .overflow_y_scroll()
                .child(card)
                .into_any_element(),
        )
    }

    /// Whether one of the stack's cards is open.
    pub(crate) fn card_open(&self) -> bool {
        self.activity.open || self.worktrees_card.model.open
    }

    /// Esc: a running turn stops, as anywhere in the app; else the open card
    /// closes.
    pub(crate) fn stop_or_fold(&mut self, cx: &mut Context<Self>) {
        if self.conv().turn_active() {
            self.stop(cx);
        } else if self.activity.open {
            self.close_activity(cx);
        } else {
            self.fold_worktrees_card(cx);
        }
    }

    /// The stack around `field`, the prompt's own card.
    pub(crate) fn render_stack(
        &self,
        field: impl IntoElement,
        home: bool,
        narrow: bool,
        context_label: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = style::palette(cx);
        let tight = self.tight(window);
        let max = if tight {
            px(TIGHT_BODY)
        } else {
            max_body(window.viewport_size().height)
        };
        let worktrees = (!tight || self.worktrees_card.model.open)
            .then(|| self.render_worktrees_card(max))
            .flatten();
        let background = (!tight || self.activity.open)
            .then(|| self.render_background_card(max, &p, cx))
            .flatten();
        let (over_background, over_base) = (
            worktrees.is_some(),
            worktrees.is_some() || background.is_some(),
        );
        v_flex()
            .w_full()
            .min_h_0()
            .children(worktrees)
            .children(background.map(|card| card.when(over_background, |d| d.mt(px(-TUCK)))))
            .child(
                v_flex()
                    .debug_selector(|| "composer-base".into())
                    .flex_none()
                    .w_full()
                    .when(over_base, |d| d.mt(px(-TUCK)))
                    .rounded(px(RADIUS))
                    .bg(p.stack)
                    .border_1()
                    .border_color(p.hairline)
                    .child(self.render_context_strip(home, narrow, context_label, &p, cx))
                    .child(div().px(px(INSET)).pb(px(INSET)).child(field)),
            )
    }

    /// The base's uncovered strip: project and branch, then where edits land
    /// and how full the context is.
    fn render_context_strip(
        &self,
        home: bool,
        narrow: bool,
        context_label: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (project, _) = self.chat_project_for(&self.conv().cwd);
        let path = project.display().to_string();
        let checkout = self.checkout();
        let detail = checkout.detail;
        h_flex()
            .debug_selector(|| "context-strip".into())
            .h(px(HEADER))
            .w_full()
            .min_w_0()
            .pl(px(EDGE))
            .pr_2()
            .gap_1()
            .type_style(style::LABEL)
            .text_color(p.muted)
            .child(
                h_flex()
                    .id("context-project")
                    .min_w_0()
                    .gap(px(6.))
                    .child(Icon::new(Lucide::Folder).small().flex_none())
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(p.ink_2)
                            .child(sidebar::folder_name(&project)),
                    )
                    .tooltip(move |window, cx| Tooltip::new(path.clone()).build(window, cx)),
            )
            .child(composer::shrink_button(
                self.render_checkout_chip(home, false, cx),
                false,
            ))
            .child(div().flex_1())
            .child(
                h_flex()
                    .id("context-checkout")
                    .debug_selector(|| "context-checkout".into())
                    .flex_none()
                    .px_1()
                    .gap(px(6.))
                    .child(Icon::new(checkout.icon).small())
                    .when(!narrow, |d| d.child(checkout.label))
                    .tooltip(move |window, cx| Tooltip::new(detail.clone()).build(window, cx)),
            )
            .child(self.render_context_usage(narrow, context_label, p, cx))
    }

    /// Where this chat's edits land, as far as it is known.
    fn checkout(&self) -> Checkout {
        let of = |icon, label, detail: String| Checkout {
            icon,
            label,
            detail,
        };
        if self.worktree_draft().is_some() {
            return of(
                Lucide::FolderGit,
                "New worktree",
                "Edits land on a new branch in its own worktree".into(),
            );
        }
        if self.local_read_only() {
            let codex = self.conv().provider.api == agentex_core::config::ApiKind::Codex;
            return of(
                Lucide::PencilOff,
                if codex {
                    "Protected · Codex read-only"
                } else {
                    "Protected checkout"
                },
                "Local checkout protected in every mode. Code in a worktree.".into(),
            );
        }
        let worktrees = self.workspace.worktrees();
        if let Some(w) = worktrees.linked(&self.conv().cwd) {
            return of(
                Lucide::FolderGit,
                "Worktree",
                if w.branch.is_empty() {
                    "Edits land in this worktree".into()
                } else {
                    format!("Edits land on {} in this worktree", w.branch)
                },
            );
        }
        match worktrees
            .info(&self.conv().cwd)
            .and_then(|f| f.branch.clone())
            .filter(|b| !b.is_empty())
        {
            Some(b) => of(
                Lucide::Monitor,
                "Local checkout",
                format!("Edits land on {b} in this checkout"),
            ),
            None => of(
                Lucide::Monitor,
                "Local folder",
                "Edits land in this folder".into(),
            ),
        }
    }

    /// The conversation's background tasks, while one runs or the card is
    /// open.
    fn render_background_card(
        &self,
        max: Pixels,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let label = self.activity.label();
        let open = self.activity.open;
        if label.is_none() && !open {
            return None;
        }
        let icon = match &label {
            Some(_) => sidebar::working_mark(p),
            None => Icon::new(Lucide::Terminal)
                .medium()
                .text_color(p.muted)
                .into_any_element(),
        };
        let detail = div()
            .truncate()
            .child(label.unwrap_or_else(|| "None running".into()));
        Some(
            card(p)
                .pb(px(TUCK))
                .min_h(least_height(open))
                .child(
                    header(
                        "background-header",
                        icon,
                        "Background tasks",
                        detail,
                        open,
                        p,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.activity.open {
                            this.close_activity(cx);
                        } else {
                            this.show_activity(None, cx);
                        }
                    })),
                )
                .when(open, |d| {
                    self.activity_body.update(cx, |body, _| body.height = max);
                    d.child(self.activity_body.clone())
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Pixels, max_body, px};

    #[test]
    fn an_open_card_leaves_room_in_any_window() {
        let max: Vec<Pixels> = [200., 480., 780., 2000.]
            .map(|h| max_body(px(h)))
            .into_iter()
            .collect();
        assert_eq!(max[0], px(120.));
        assert!(max[1] < px(480. / 2.) && max[2] < px(780. / 2.));
        assert_eq!(max[3], px(360.));
    }
}
