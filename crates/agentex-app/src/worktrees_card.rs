//! The composer stack's Worktrees card, in Project chat: how the project's
//! tasks are going, without opening their chats. Its header counts what
//! waits on the user, what works and the results they haven't gone over;
//! open, it lists them, with older results a click away.
//!
//! It shows [`ProjectActivity`], what the project_status tool answers with,
//! and only draws it: nothing here reads a conversation or GitHub. The card
//! is a view of its own, drawn from GPUI's cache while what it shows stands,
//! so a streamed token redraws the app around it and not the card. Its rows
//! have fixed heights for that: a cached view can't ask its content for one.

use std::hash::{DefaultHasher, Hash, Hasher};

use super::*;
use crate::attention::{PrState, Status};
use crate::composer_stack::{self as stack, HEADER, TUCK};
use crate::icons::Lucide;
use crate::project_activity::{ActivityTask, Group, ProjectActivity};
use crate::reviewed::Reviewed;
use crate::style::{IconSize as _, Palette, TypeExt as _};

const ROW: f32 = 52.;
const SECTION: f32 = 28.;
/// How fresh the pull requests are; a failed read takes two lines to say.
const GITHUB: f32 = 24.;
const GITHUB_FAILED: f32 = 40.;
const PADDING: f32 = 8.;
/// Width of the conversation from which the header has room for its title
/// next to three counts.
const TITLE_FROM: f32 = 400.;

/// What the card shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CardModel {
    pub(crate) open: bool,
    pub(crate) older_open: bool,
    pub(crate) waiting: Vec<ActivityTask>,
    pub(crate) working: Vec<ActivityTask>,
    /// Results the user hasn't gone over, and the rest.
    pub(crate) results: Vec<ActivityTask>,
    pub(crate) older: Vec<ActivityTask>,
    github: String,
    github_failed: bool,
}

impl CardModel {
    /// `current` is the open chat: what it waits on shows in it already.
    fn new(data: &ProjectActivity, current: &str, is_new: impl Fn(&ActivityTask) -> bool) -> Self {
        let of = |group| {
            data.group(group)
                .filter(|t| t.session_id != current)
                .cloned()
                .collect::<Vec<_>>()
        };
        let (results, older) = of(Group::Results).into_iter().partition(|t| is_new(t));
        Self {
            waiting: of(Group::NeedsYou),
            working: of(Group::Working),
            results,
            older,
            github: data.github(),
            github_failed: data.read_error.is_some(),
            ..Self::default()
        }
    }

    fn is_empty(&self) -> bool {
        self.waiting.is_empty() && self.working.is_empty() && self.results.is_empty()
    }

    /// Idle, the stack is only its base.
    pub(crate) fn shows(&self) -> bool {
        self.open || !self.is_empty()
    }

    /// The header's counts, those that aren't zero.
    fn counts(&self) -> Vec<(usize, String)> {
        let results = self.results.len();
        [
            (self.waiting.len(), "waiting"),
            (self.working.len(), "working"),
            (results, if results == 1 { "result" } else { "results" }),
        ]
        .into_iter()
        .enumerate()
        .filter(|(_, (n, _))| *n > 0)
        .map(|(i, (n, what))| (i, format!("{n} {what}")))
        .collect()
    }

    fn body_height(&self) -> f32 {
        let list = |rows: usize| match rows {
            0 => 0.,
            n => SECTION + ROW * n as f32,
        };
        let older = match (self.older.len(), self.older_open) {
            (0, _) => 0.,
            (_, false) => SECTION,
            (n, true) => list(n),
        };
        let github = if self.github_failed {
            GITHUB_FAILED
        } else {
            GITHUB
        };
        github
            + list(self.waiting.len())
            + list(self.working.len())
            + list(self.results.len())
            + older
            + PADDING
    }

    fn height(&self, max: Pixels) -> Pixels {
        let body = if self.open {
            px(self.body_height()).min(max)
        } else {
            px(0.)
        };
        // Its top border is drawn inside its height.
        px(HEADER + TUCK + 1.) + body
    }
}

/// The card's state in the app.
pub(crate) struct WorktreesCard {
    panel: Entity<WorktreesPanel>,
    pub(crate) model: Arc<CardModel>,
    pub(crate) reviewed: Reviewed,
    open: bool,
    older_open: bool,
    /// The chat it was opened in: another one starts with it closed.
    session: String,
    /// The [`Reviewed::revision`] `model` was made at.
    revision: u64,
    /// The last result seen in its own chat.
    seen: Option<u64>,
}

impl WorktreesCard {
    pub(crate) fn new(cx: &mut Context<AgentexApp>) -> Self {
        let app = cx.entity().downgrade();
        let model = Arc::new(CardModel::default());
        Self {
            panel: cx.new(|_| WorktreesPanel {
                app,
                model: model.clone(),
                #[cfg(test)]
                renders: 0,
            }),
            model,
            reviewed: Reviewed::load(
                session::data_dir().join("reviewed-results.json"),
                session::now_ms(),
            ),
            open: false,
            older_open: false,
            session: String::new(),
            revision: 0,
            seen: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn renders(&self, cx: &App) -> usize {
        self.panel.read(cx).renders
    }
}

impl AgentexApp {
    /// Brings the card up to date: `changed`, the project's activity was
    /// read again.
    pub(crate) fn sync_worktrees_card(&mut self, changed: bool, cx: &mut Context<Self>) {
        let session = &self.conv().session_id;
        let moved = self.worktrees_card.session != *session;
        if moved {
            let session = session.clone();
            let card = &mut self.worktrees_card;
            card.session = session;
            (card.open, card.older_open) = (false, false);
        }
        if changed
            || moved
            || self.worktrees_card.revision != self.worktrees_card.reviewed.revision()
        {
            self.refresh_worktrees_card(cx);
        }
    }

    fn refresh_worktrees_card(&mut self, cx: &mut Context<Self>) {
        let card = &self.worktrees_card;
        let mut model = match self.current_activity() {
            Some(data) => CardModel::new(data, &self.conv().session_id, |t| {
                let updated_at = self
                    .workspace
                    .session(&t.session_id)
                    .map_or(0, |m| m.updated_at);
                card.reviewed.is_new(&t.session_id, updated_at, merged(t))
            }),
            None => CardModel::default(),
        };
        (model.open, model.older_open) = (card.open, card.older_open);
        let card = &mut self.worktrees_card;
        card.revision = card.reviewed.revision();
        if *card.model == model {
            return;
        }
        card.model = Arc::new(model);
        let model = card.model.clone();
        card.panel.update(cx, |panel, cx| {
            panel.model = model;
            cx.notify();
        });
        cx.notify();
    }

    /// The user looks at a task's chat with its turn over: they have gone
    /// over its result. What it waits on them for goes on waiting.
    pub(crate) fn note_seen_result(&mut self) {
        let c = self.conv();
        if c.turn_active() || !self.notifications.seen(true, self.settings.is_some()) {
            return;
        }
        let Some(task) = self.task_branch(&c.cwd) else {
            return;
        };
        let id = c.session_id.clone();
        let Some(updated_at) = self.workspace.session(&id).map(|m| m.updated_at) else {
            return;
        };
        let merged = self
            .notifications
            .prs()
            .last_known(&task.repo, &task.branch)
            .is_some_and(|pr| pr.state == PrState::Merged);
        let ended = self.notifications.turn_end(&id);
        let mut h = DefaultHasher::new();
        (&id, updated_at, merged, ended.map(|e| e as u8)).hash(&mut h);
        let seen = Some(h.finish());
        if self.worktrees_card.seen == seen {
            return;
        }
        self.worktrees_card.seen = seen;
        let reviewed = &mut self.worktrees_card.reviewed;
        // A turn that ended just now may not be in the list's dates yet.
        if ended.is_some() || reviewed.is_new(&id, updated_at, merged) {
            reviewed.review([(id.as_str(), merged)], session::now_ms());
        }
    }

    /// Folds results away: `id`'s, or all of them. Only results: nothing
    /// that waits on the user is in this list.
    pub(crate) fn dismiss_results(&mut self, id: Option<&str>, cx: &mut Context<Self>) {
        let model = self.worktrees_card.model.clone();
        let gone = model
            .results
            .iter()
            .filter(|t| id.is_none_or(|id| t.session_id == id))
            .map(|t| (t.session_id.as_str(), merged(t)));
        self.worktrees_card.reviewed.review(gone, session::now_ms());
        self.refresh_worktrees_card(cx);
    }

    pub(crate) fn toggle_worktrees_card(&mut self, cx: &mut Context<Self>) {
        if self.worktrees_card.open {
            self.fold_worktrees_card(cx);
        } else {
            self.open_worktrees_card(false, cx);
        }
    }

    pub(crate) fn open_worktrees_card(&mut self, older: bool, cx: &mut Context<Self>) {
        // One card at a time.
        if self.activity.open {
            self.close_activity(cx);
        }
        let card = &mut self.worktrees_card;
        (card.open, card.older_open) = (true, older);
        self.refresh_worktrees_card(cx);
    }

    pub(crate) fn fold_worktrees_card(&mut self, cx: &mut Context<Self>) {
        let card = &mut self.worktrees_card;
        if std::mem::take(&mut card.open) {
            card.older_open = false;
            self.refresh_worktrees_card(cx);
        }
    }

    fn toggle_older_results(&mut self, cx: &mut Context<Self>) {
        self.worktrees_card.older_open = !self.worktrees_card.older_open;
        self.refresh_worktrees_card(cx);
    }

    /// The card, drawn again only when what it shows changed.
    pub(crate) fn render_worktrees_card(&self, max: Pixels) -> Option<AnyElement> {
        let card = &self.worktrees_card;
        card.model.shows().then(|| {
            card.panel
                .clone()
                .cached(
                    StyleRefinement::default()
                        .w_full()
                        .h(card.model.height(max))
                        // It gives way in a low window, its header doesn't.
                        .min_h(stack::least_height(card.open)),
                )
                .into_any_element()
        })
    }

    /// In the base's strip: the way to older results while the card has
    /// nothing to say.
    pub(crate) fn render_worktree_history_button(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let model = &self.worktrees_card.model;
        (!model.shows() && !model.older.is_empty()).then(|| {
            sidebar::row_icon_button("worktree-history", Lucide::FolderGit)
                .text_color(style::palette(cx).muted)
                .tooltip("Worktree history")
                .on_click(cx.listener(|this, _, _, cx| this.open_worktrees_card(true, cx)))
                .into_any_element()
        })
    }
}

fn merged(t: &ActivityTask) -> bool {
    t.pr.as_ref().is_some_and(|pr| pr.state == PrState::Merged)
}

/// A still mark for a task: a turning one would redraw the card each frame.
fn mark(t: &ActivityTask, p: &Palette) -> (Lucide, Hsla) {
    match (t.status, &t.pr) {
        (Some(s), _) => s.icon(p),
        (None, Some(_)) => (Lucide::GitPullRequest, p.muted),
        (None, None) if t.what.is_some() => Status::Done.icon(p),
        (None, None) => (Lucide::Circle, p.faint),
    }
}

/// The card's content.
struct WorktreesPanel {
    app: WeakEntity<AgentexApp>,
    model: Arc<CardModel>,
    #[cfg(test)]
    renders: usize,
}

impl Render for WorktreesPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        let p = style::palette(cx);
        let m = self.model.clone();
        let width = self
            .app
            .upgrade()
            .map_or(f32::MAX, |app| app.read(cx).conversation_width(window));
        let narrow = width < composer::LABELS_FROM;
        let app = self.app.clone();
        let icon = Icon::new(Lucide::FolderGit)
            .medium()
            .flex_none()
            .text_color(p.muted)
            .into_any_element();
        stack::card(&p)
            .size_full()
            .pb(px(TUCK))
            .child(
                stack::header(
                    "worktrees-header",
                    icon,
                    // The icon says it where the counts need the room.
                    if width < TITLE_FROM { "" } else { "Worktrees" },
                    counts(&m, &p),
                    m.open,
                    &p,
                )
                .on_click(move |_, _, cx| {
                    let _ = app.update(cx, |app, cx| app.toggle_worktrees_card(cx));
                }),
            )
            .when(m.open, |d| d.child(self.body(&m, narrow, &p)))
    }
}

/// "2 waiting · 1 working · 3 results", an ember dot on what waits.
fn counts(m: &CardModel, p: &Palette) -> AnyElement {
    let counts = m.counts();
    if counts.is_empty() {
        return div().truncate().child("Nothing new").into_any_element();
    }
    h_flex()
        .gap_3()
        .children(counts.into_iter().map(|(i, text)| {
            let waits = i == 0;
            h_flex()
                .flex_none()
                .gap(px(6.))
                .when(waits, |d| {
                    d.text_color(p.ink)
                        .child(div().size(px(6.)).rounded_full().bg(p.ember))
                })
                .child(text)
        }))
        .into_any_element()
}

impl WorktreesPanel {
    fn body(&self, m: &CardModel, narrow: bool, p: &Palette) -> AnyElement {
        let github = m.github.clone();
        let section = |title: &str, n: usize| {
            h_flex()
                .flex_none()
                .h(px(SECTION))
                .px_2()
                .gap_1p5()
                .type_style(style::LABEL)
                .text_color(p.faint)
                .child(title.to_string())
                .child(n.to_string())
        };
        let mut list = v_flex()
            .id("worktrees-list")
            .debug_selector(|| "worktrees-list".into())
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_1()
            .pb(px(PADDING))
            .child(
                div()
                    .id("worktrees-github")
                    .flex_none()
                    .h(px(if m.github_failed {
                        GITHUB_FAILED
                    } else {
                        GITHUB
                    }))
                    .px_2()
                    .overflow_hidden()
                    .type_style(style::CAPTION)
                    .text_color(if m.github_failed { p.ink_2 } else { p.faint })
                    .line_clamp(if m.github_failed { 2 } else { 1 })
                    .child(github.clone())
                    .tooltip(move |window, cx| Tooltip::new(github.clone()).build(window, cx)),
            );
        for (title, tasks) in [("Waiting on you", &m.waiting), ("Working", &m.working)] {
            if !tasks.is_empty() {
                list = list
                    .child(section(title, tasks.len()))
                    .children(tasks.iter().map(|t| self.row(t, false, narrow, p)));
            }
        }
        if !m.results.is_empty() {
            let app = self.app.clone();
            list = list
                .child(
                    section("Results", m.results.len())
                        .child(div().flex_1())
                        .child(
                            Button::new("dismiss-results")
                                .ghost()
                                .xsmall()
                                .label("Dismiss all")
                                .on_click(move |_, _, cx| {
                                    let _ = app.update(cx, |app, cx| app.dismiss_results(None, cx));
                                }),
                        ),
                )
                .children(m.results.iter().map(|t| self.row(t, true, narrow, p)));
        }
        if !m.older.is_empty() {
            let app = self.app.clone();
            list = list
                .child(
                    section("Older results", m.older.len())
                        .id("older-results")
                        .debug_selector(|| "older-results".into())
                        .focusable()
                        .tab_stop(true)
                        .focus_visible(|d| d.bg(p.hover))
                        .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                        .rounded(style::RADIUS_SM)
                        .cursor_pointer()
                        .hover(|d| d.text_color(p.muted))
                        .child(
                            Icon::new(if m.older_open {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .small(),
                        )
                        .on_click(move |_, _, cx| {
                            let _ = app.update(cx, |app, cx| app.toggle_older_results(cx));
                        }),
                )
                .when(m.older_open, |d| {
                    d.children(m.older.iter().map(|t| self.row(t, false, narrow, p)))
                });
        }
        list.into_any_element()
    }

    /// A task: its state's mark, its title, how it is going, then its pull
    /// request and, for a new result, a way to fold it. A click opens its
    /// chat.
    fn row(&self, t: &ActivityTask, dismiss: bool, narrow: bool, p: &Palette) -> AnyElement {
        let id = t.session_id.clone();
        let (icon, color) = mark(t, p);
        let needs = Group::of(t.status) == Group::NeedsYou;
        let title = t.title.split_whitespace().collect::<Vec<_>>().join(" ");
        // What it waits on or how it ended, and its pull request's checks.
        let mut how = t.line().to_string();
        if let (Some(_), Some(pr)) = (&t.what, &t.pr) {
            how = format!("{how} · {}", pr.text);
        }
        let facts: Vec<String> = t
            .issue
            .map(|n| format!("#{n}"))
            .into_iter()
            .chain(t.branch.clone())
            .chain(t.model.clone())
            .collect();
        let facts = facts.join(" · ");
        // Whole, as the row cuts it.
        let tip = [title.as_str(), how.as_str(), facts.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let (open, dismissed) = (self.app.clone(), self.app.clone());
        let dismiss_id = id.clone();
        h_flex()
            .id(SharedString::from(format!("worktree-task-{id}")))
            .debug_selector({
                let id = id.clone();
                move || format!("worktree-task-{id}")
            })
            .focusable()
            .tab_stop(true)
            .focus_visible(|d| d.bg(p.hover))
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .flex_none()
            .h(px(ROW))
            .px_2()
            .gap_2p5()
            .rounded(style::RADIUS_MD)
            .cursor_pointer()
            .hover(|d| d.bg(p.hover))
            .child(Icon::new(icon).medium().flex_none().text_color(color))
            .child(
                v_flex()
                    .id("text")
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .truncate()
                            .type_style(style::UI)
                            .text_color(p.ink)
                            .when(needs, |d| d.font_weight(style::EMPHASIS))
                            .child(title),
                    )
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_2()
                            .type_style(style::CAPTION)
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(if needs { p.ink_2 } else { p.muted })
                                    .child(how),
                            )
                            .when(!narrow, |d| {
                                d.child(
                                    div()
                                        .flex_1()
                                        .min_w(px(80.))
                                        .truncate()
                                        .text_color(p.faint)
                                        .child(facts),
                                )
                            }),
                    )
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx)),
            )
            .children(t.pr.as_ref().map(|pr| {
                let url = pr.url.clone();
                Button::new(SharedString::from(format!("worktree-pr-{id}")))
                    .ghost()
                    .xsmall()
                    .flex_none()
                    .rounded(style::RADIUS_SM)
                    .h(style::BUTTON_SM_HEIGHT)
                    .child(composer::chip_body(
                        Lucide::GitPullRequest,
                        Some(format!("#{}", pr.number).into()),
                    ))
                    .tooltip("Open the pull request")
                    .disabled(url.is_empty())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        cx.open_url(&url);
                    })
            }))
            .when(dismiss, |d| {
                d.child(
                    sidebar::row_icon_button(
                        SharedString::from(format!("dismiss-{dismiss_id}")),
                        IconName::Close,
                    )
                    .flex_none()
                    .tooltip("Dismiss")
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let _ = dismissed
                            .update(cx, |app, cx| app.dismiss_results(Some(&dismiss_id), cx));
                    }),
                )
            })
            .on_click(move |_, window, cx| {
                let _ = open.update(cx, |app, cx| app.open_from_side(&id, window, cx));
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    // Not `*`: it would bring GPUI's own `test` attribute.
    use super::{CardModel, GITHUB, HEADER, PADDING, ROW, SECTION, TUCK, px};
    use crate::attention::Status;
    use crate::project_activity::{ActivityTask, ProjectActivity};

    fn task(id: &str, status: Option<Status>) -> ActivityTask {
        ActivityTask {
            session_id: id.into(),
            title: id.into(),
            status,
            what: status.map(|s| s.label().into()),
            model: None,
            branch: Some(id.into()),
            issue: None,
            pr: None,
            follow_up: None,
        }
    }

    fn model() -> CardModel {
        let data = ProjectActivity {
            tasks: vec![
                task("local", Some(Status::Question)),
                task("asks", Some(Status::Question)),
                task("ready", Some(Status::PrReady)),
                task("works", Some(Status::Working)),
                task("new", Some(Status::Done)),
                task("merged", Some(Status::Merged)),
                task("old", None),
            ],
            ..Default::default()
        };
        CardModel::new(&data, "local", |t| t.session_id != "old")
    }

    fn ids(tasks: &[ActivityTask]) -> Vec<&str> {
        tasks.iter().map(|t| t.session_id.as_str()).collect()
    }

    #[test]
    fn tasks_are_split_by_what_they_ask_of_the_user() {
        let m = model();
        // The open chat's own question shows in it, not here.
        assert_eq!(ids(&m.waiting), ["asks", "ready"]);
        assert_eq!(ids(&m.working), ["works"]);
        assert_eq!(ids(&m.results), ["new", "merged"]);
        assert_eq!(ids(&m.older), ["old"]);
        let counts: Vec<String> = m.counts().into_iter().map(|(_, text)| text).collect();
        assert_eq!(counts, ["2 waiting", "1 working", "2 results"]);
    }

    #[test]
    fn history_alone_shows_no_card_unless_opened() {
        let mut m = CardModel {
            older: vec![task("old", None)],
            ..Default::default()
        };
        assert!(!m.shows() && m.counts().is_empty());
        m.open = true;
        assert!(m.shows());
        assert!(model().shows());
    }

    #[test]
    fn its_height_is_its_rows_up_to_the_most_it_may_take() {
        let mut m = model();
        let closed = px(HEADER + TUCK + 1.);
        assert_eq!(m.height(px(400.)), closed);
        m.open = true;
        let rows = GITHUB + 3. * SECTION + 5. * ROW + SECTION + PADDING;
        assert_eq!(m.height(px(1000.)), closed + px(rows));
        assert_eq!(m.height(px(200.)), closed + px(200.));
        m.older_open = true;
        assert_eq!(m.height(px(1000.)), closed + px(rows + ROW));
    }
}
