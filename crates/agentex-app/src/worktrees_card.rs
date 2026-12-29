//! The composer stack's Worktrees card, in Project chat: how the project's
//! tasks are going, without opening their chats. One list, a line per task:
//! what is new to the user first, then what works, then the rest, with what
//! is ready to merge last. Its header counts them.
//!
//! What is new is what the sidebar marks unread (see [`crate::notify`]), so
//! seeing a task's chat clears both. Seen, a task stays only while it has an
//! open pull request or waits for an answer.
//!
//! It draws [`ProjectActivity`], what the project_status tool answers with,
//! with local run times and live usage on hover. The one thing it asks GitHub for is the title
//! of an issue it lists, once. The card is a view of its own, drawn from
//! GPUI's cache while what it shows stands, so a streamed token redraws the
//! app around it and not the card. Its rows have fixed heights for that: a
//! cached view can't ask its content for one. While it is open and a task
//! works, that task's mark turns, which redraws the card and the app around
//! it, but not the transcript ([`transcript::TranscriptView`]).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::*;
use crate::attention::{self, Card, Pr, Signals, Status, TurnEnd};
use crate::composer_stack::{self as stack, HEADER, TUCK};
use crate::icons::Lucide;
use crate::project_activity::{ActivityTask, ProjectActivity};
use crate::style::{IconSize as _, Palette, TypeExt as _};
use crate::worktree::{IssueKey, TaskSource};

const ROW: f32 = 36.;
/// The line that says GitHub couldn't be read.
const GITHUB_FAILED: f32 = 24.;
const PADDING: f32 = 4.;
/// The diameter of the dot by what is new.
const DOT: f32 = 7.;
/// Width of a character of a pull request's number, and the least its
/// column takes.
const DIGIT: f32 = 7.25;
const PR_COLUMN: f32 = 40.;
/// Width of the conversation from which the header has room for its title
/// next to three counts.
const TITLE_FROM: f32 = 400.;
/// How often the time a task has worked for is written again.
const CLOCK: Duration = Duration::from_secs(1);
/// How long an issue whose title couldn't be read waits for another try.
const TITLE_RETRY: Duration = Duration::from_secs(180);

/// How a task is going, as its row says it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    Question,
    Permission,
    Plan,
    Failed,
    ConflictsWithMain,
    ChecksFail,
    Finished,
    Working,
    /// A question, a plan or a permission the user has seen.
    Waiting,
    /// Its pull request is open and not ready, and why.
    Open(&'static str),
    Ready,
}

impl State {
    fn label(self) -> &'static str {
        match self {
            State::Question => "Asks a question",
            State::Permission => "Asks permission",
            State::Plan => "Plan to approve",
            State::Failed => "Failed",
            State::ConflictsWithMain => "Conflicts with main",
            State::ChecksFail => "Checks fail",
            State::Finished => "Finished",
            State::Working => "Working",
            State::Waiting => "Waiting for your answer",
            State::Open(why) => why,
            State::Ready => "Ready to merge",
        }
    }

    fn failed(self) -> bool {
        matches!(
            self,
            State::Failed | State::ConflictsWithMain | State::ChecksFail
        )
    }

    /// Its icon once it isn't new; a working one turns instead.
    fn icon(self, p: &Palette) -> (Lucide, Hsla) {
        match self {
            State::Ready => (Lucide::GitPullRequest, p.success),
            State::Open(_) => (Lucide::GitPullRequest, p.muted),
            s if s.failed() => (Lucide::X, p.danger),
            _ => (Lucide::GitBranch, p.muted),
        }
    }
}

/// Why an open pull request isn't ready; `stale`, a turn ran on its branch
/// since it was read.
fn open_label(pr: &Pr, stale: bool) -> &'static str {
    match pr.waiting.filter(|_| !stale) {
        Some("a draft") => "Draft",
        Some("with conflicts") => "Conflicts",
        Some("checks running") => "Checks running",
        Some("no checks yet") => "No checks yet",
        _ => "PR open",
    }
}

/// A task's state in the card and whether it is new to the user; `None`, it
/// isn't listed. `pr` is its branch's pull request as last read, even if a
/// turn ran there since (then `s` has none).
fn state(s: Signals, pr: Option<&Pr>) -> Option<(State, bool)> {
    let blocked = || {
        if s.turn_end == Some(TurnEnd::Failed) {
            State::Failed
        } else if s.main_conflict {
            State::ConflictsWithMain
        } else {
            State::ChecksFail
        }
    };
    if s.unread.is_some() {
        let new = match attention::derive(s) {
            Some(Status::Question) if s.card == Some(Card::Permission) => Some(State::Permission),
            Some(Status::Question) => Some(State::Question),
            Some(Status::Plan) => Some(State::Plan),
            Some(Status::Blocked) => Some(blocked()),
            Some(Status::Done) => Some(State::Finished),
            // A turn that ended after its pull request was merged.
            Some(Status::Merged) if s.unread == Some(Status::Done) => Some(State::Finished),
            // Green checks speak for themselves, and what works again has
            // left its last news behind.
            Some(Status::PrReady | Status::Working | Status::Merged) | None => None,
        };
        if let Some(new) = new {
            return Some((new, true));
        }
    }
    if s.card.is_some() {
        return Some((State::Waiting, false));
    }
    if s.running {
        return Some((State::Working, false));
    }
    let open = pr.filter(|pr| !pr.settled());
    // As the sidebar marks it once seen: a question in the turn's last words
    // yields to a pull request that is ready.
    let seen = attention::sidebar_mark(Signals { unread: None, ..s });
    let asked = s.turn_end == Some(TurnEnd::Question);
    let state = match seen {
        Some(Status::PrReady) => State::Ready,
        _ if asked && (pr.is_none() || open.is_some()) => State::Waiting,
        Some(Status::Blocked) if open.is_some() => blocked(),
        _ => State::Open(open_label(open?, s.pr.is_none())),
    };
    Some((state, false))
}

/// A task in the card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) state: State,
    pub(crate) new: bool,
    /// The pull request's number and page.
    pub(crate) pr: Option<(u64, String)>,
    /// Its state in full, for the tooltip.
    detail: String,
    run: crate::task_time::Run,
}

impl Row {
    fn new(t: &ActivityTask, title: Option<&str>, (state, new): (State, bool)) -> Self {
        let title = title.unwrap_or(&t.title);
        Self {
            id: t.session_id.clone(),
            title: title.split_whitespace().collect::<Vec<_>>().join(" "),
            state,
            new,
            pr: t.pr.as_ref().map(|pr| (pr.number, pr.url.clone())),
            detail: t.line().into(),
            run: Default::default(),
        }
    }

    /// Its place in the list: new, working, the rest, ready to merge.
    fn rank(&self) -> u8 {
        match self.state {
            _ if self.new => 0,
            State::Working => 1,
            State::Ready => 3,
            _ => 2,
        }
    }
}

/// What the card shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CardModel {
    pub(crate) open: bool,
    pub(crate) rows: Vec<Row>,
    /// Why GitHub couldn't be read, in full, if it couldn't.
    pub(crate) github_failed: Option<String>,
}

impl CardModel {
    /// `rows` come as [`ProjectActivity`] has them: the most urgent first,
    /// then the newest.
    fn new(mut rows: Vec<Row>, github_failed: Option<String>) -> Self {
        rows.sort_by_key(Row::rank);
        Self {
            open: false,
            rows,
            github_failed,
        }
    }

    /// With nothing to list, the stack is only its base.
    pub(crate) fn shows(&self) -> bool {
        !self.rows.is_empty()
    }

    fn works(&self) -> bool {
        self.rows
            .iter()
            .any(|r| r.state == State::Working && r.run.ticking())
    }

    /// The header's counts, those that aren't zero, and whether each is of
    /// what is new.
    pub(crate) fn counts(&self) -> Vec<(bool, String)> {
        [(0, "new"), (1, "working"), (3, "ready to merge")]
            .into_iter()
            .map(|(rank, what)| {
                let n = self.rows.iter().filter(|r| r.rank() == rank).count();
                (n, rank == 0, what)
            })
            .filter(|(n, ..)| *n > 0)
            .map(|(n, new, what)| (new, format!("{n} {what}")))
            .collect()
    }

    fn body_height(&self) -> f32 {
        let failed = if self.github_failed.is_some() {
            GITHUB_FAILED
        } else {
            0.
        };
        failed + ROW * self.rows.len() as f32 + PADDING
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

    /// Width of the pull requests' column, the same in every row.
    fn pr_column(&self) -> Pixels {
        let digits = self.rows.iter().filter_map(|r| r.pr.as_ref());
        let digits = digits.map(|(n, _)| n.to_string().len()).max().unwrap_or(0);
        px((DIGIT * (digits + 1) as f32).max(PR_COLUMN))
    }
}

/// The card's state in the app.
pub(crate) struct WorktreesCard {
    panel: Entity<WorktreesPanel>,
    pub(crate) model: Arc<CardModel>,
    open: bool,
    /// The chat it was opened in: another one starts with it closed.
    session: String,
    /// The titles of the issues listed, or when their last read started if
    /// it hasn't given one.
    titles: HashMap<IssueKey, Result<String, Instant>>,
    /// Writes working times again, while one shows.
    clock: Option<Task<()>>,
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
            open: false,
            session: String::new(),
            titles: HashMap::new(),
            clock: None,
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
            card.open = false;
        }
        let timing = std::mem::take(&mut self.runs.changed);
        if timing || changed || moved {
            self.refresh_worktrees_card(cx);
        }
        if changed || moved {
            self.load_issue_titles(cx);
        }
    }

    fn card_model(&self, data: &ProjectActivity) -> CardModel {
        let current = &self.conv().session_id;
        let prs = self.notifications.prs();
        let rows = data
            .tasks
            .iter()
            // What the open chat waits on shows in it already.
            .filter(|t| t.session_id != *current)
            .filter_map(|t| {
                let meta = self.workspace.session(&t.session_id)?;
                let branch = self.task_branch(&meta.cwd);
                let pr = branch.and_then(|b| prs.last_known(&b.repo, &b.branch));
                let state = state(self.signals(&t.session_id, Some(&meta.cwd)), pr)?;
                let mut row = Row::new(t, self.issue_title(meta), state);
                row.run = self.runs.get(&t.session_id);
                Some(row)
            })
            .collect();
        let github_failed = data
            .read_error
            .as_deref()
            .filter(|e| *e != issues::NOT_GITHUB)
            .map(|_| data.github());
        CardModel::new(rows, github_failed)
    }

    fn refresh_worktrees_card(&mut self, cx: &mut Context<Self>) {
        let mut model = self
            .current_activity()
            .map(|data| self.card_model(data))
            .unwrap_or_default();
        let card = &mut self.worktrees_card;
        // Gone with its last task, it comes back closed.
        card.open &= model.shows();
        model.open = card.open;
        if !(model.open && model.works()) {
            card.clock = None;
        } else if card.clock.is_none() {
            card.clock = Some(card.panel.update(cx, |_, cx| {
                cx.spawn(async move |panel, cx| {
                    loop {
                        cx.background_executor().timer(CLOCK).await;
                        if panel.update(cx, |_, cx| cx.notify()).is_err() {
                            break;
                        }
                    }
                })
            }));
        }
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

    /// The title of the issue a task is for, once read. A worktree that only
    /// looks like the issue's by its branch must be named after that title.
    fn issue_title(&self, meta: &SessionMeta) -> Option<&str> {
        let folder = self.workspace.worktrees().info(&meta.cwd)?;
        let linked = folder.linked.as_ref()?;
        let number = self.task_issue(meta)?;
        let key = IssueKey {
            project: folder.project_key.clone(),
            number,
        };
        let title = self.worktrees_card.titles.get(&key)?.as_deref().ok()?;
        let owned = matches!(linked.source, TaskSource::Issue(_))
            || issues::issue_branch(number, title) == linked.branch;
        (owned && !title.is_empty()).then_some(title)
    }

    /// Reads the titles of the issues listed that aren't known yet.
    fn load_issue_titles(&mut self, cx: &mut Context<Self>) {
        #[cfg(test)]
        let Some(gh) = self.side.issues.mock_gh.clone() else {
            return;
        };
        #[cfg(not(test))]
        let gh = issues::gh;
        let Some(data) = self.current_activity() else {
            return;
        };
        let (dir, project) = self.chat_project();
        let card = &self.worktrees_card;
        let wanted: Vec<IssueKey> = data
            .tasks
            .iter()
            .filter(|t| card.model.rows.iter().any(|r| r.id == t.session_id))
            .filter_map(|t| t.issue)
            .map(|number| IssueKey {
                project: project.clone(),
                number,
            })
            .filter(|key| match card.titles.get(key) {
                None => true,
                Some(Err(at)) => at.elapsed() >= TITLE_RETRY,
                Some(Ok(_)) => false,
            })
            .collect();
        if wanted.is_empty() {
            return;
        }
        let started = Instant::now();
        for key in &wanted {
            let titles = &mut self.worktrees_card.titles;
            titles.insert(key.clone(), Err(started));
        }
        let read = cx.background_executor().spawn(async move {
            let read = |key: IssueKey| {
                let n = key.number.to_string();
                let args = issues::args(&["issue", "view", &n, "--json", "title"]);
                let title = worktree_chat::read_title(&gh(&dir, &args).ok()?)?;
                Some((key, title))
            };
            wanted.into_iter().filter_map(read).collect::<Vec<_>>()
        });
        cx.spawn(async move |this, cx| {
            let read = read.await;
            let _ = this.update(cx, |this, cx| {
                let read = read.into_iter().map(|(key, title)| (key, Ok(title)));
                this.worktrees_card.titles.extend(read);
                this.refresh_worktrees_card(cx);
            });
        })
        .detach();
    }

    pub(crate) fn toggle_worktrees_card(&mut self, cx: &mut Context<Self>) {
        if self.worktrees_card.open {
            self.fold_worktrees_card(cx);
        } else {
            self.open_worktrees_card(cx);
        }
    }

    pub(crate) fn open_worktrees_card(&mut self, cx: &mut Context<Self>) {
        // One card at a time.
        if self.activity.open {
            self.close_activity(cx);
        }
        self.worktrees_card.open = true;
        self.refresh_worktrees_card(cx);
    }

    pub(crate) fn fold_worktrees_card(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.worktrees_card.open) {
            self.refresh_worktrees_card(cx);
        }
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
}

fn worked(ms: u64) -> String {
    let s = ms / 1000;
    if s < 3600 {
        format!("{}:{:02}", s / 60, s % 60)
    } else {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    }
}

impl AgentexApp {
    pub(crate) fn task_usage(&self, id: &str) -> String {
        let usage = self
            .conversation(id)
            .map(|c| c.usage)
            .or_else(|| self.workspace.session(id).map(|m| m.usage))
            .unwrap_or_default();
        if usage == agentex_core::message::Usage::default() {
            return "Token usage unavailable".into();
        }
        format!(
            "Reported tokens (partial) · {} input · {} output · {} cache reads",
            usage.input_tokens, usage.output_tokens, usage.cache_read_tokens
        )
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
        let app = self.app.clone();
        let icon = Icon::new(Lucide::FolderGit)
            .medium()
            .flex_none()
            .text_color(p.muted)
            .into_any_element();
        let counts = m.counts();
        // The icon says it where the counts need the room.
        let title = if width < TITLE_FROM && !counts.is_empty() {
            ""
        } else {
            "Worktrees"
        };
        stack::card(&p)
            .size_full()
            .pb(px(TUCK))
            .child(
                stack::header(
                    "worktrees-header",
                    icon,
                    title,
                    render_counts(counts, &p),
                    m.open,
                    &p,
                )
                .on_click(move |_, _, cx| {
                    let _ = app.update(cx, |app, cx| app.toggle_worktrees_card(cx));
                }),
            )
            .when(m.open, |d| d.child(self.body(&m, &p)))
    }
}

fn dot(p: &Palette) -> Div {
    div().flex_none().size(px(DOT)).rounded_full().bg(p.ember)
}

/// "2 new · 1 working · 2 ready to merge", an ember dot by what is new.
fn render_counts(counts: Vec<(bool, String)>, p: &Palette) -> impl IntoElement {
    let mut line = h_flex().gap(px(7.));
    for (i, (new, text)) in counts.into_iter().enumerate() {
        line = line
            .when(i > 0, |d| d.child(div().text_color(p.faint).child("·")))
            .child(
                h_flex()
                    .flex_none()
                    .gap(px(6.))
                    .when(new, |d| {
                        d.text_color(p.ink)
                            .font_weight(style::EMPHASIS)
                            .child(dot(p))
                    })
                    .child(text),
            );
    }
    line
}

impl WorktreesPanel {
    fn body(&self, m: &CardModel, p: &Palette) -> AnyElement {
        let pr_column = m.pr_column();
        v_flex()
            .id("worktrees-list")
            .debug_selector(|| "worktrees-list".into())
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px(px(6.))
            .pb(px(PADDING))
            .children(m.github_failed.clone().map(|why| {
                div()
                    .id("worktrees-github")
                    .debug_selector(|| "worktrees-github".into())
                    .flex_none()
                    .h(px(GITHUB_FAILED))
                    .px_2()
                    .truncate()
                    .type_style(style::CAPTION)
                    .text_color(p.muted)
                    .child("Couldn't read GitHub. PR states may be out of date.")
                    .tooltip(move |window, cx| Tooltip::new(why.clone()).build(window, cx))
            }))
            .children(m.rows.iter().map(|r| self.row(r, pr_column, p)))
            .into_any_element()
    }

    /// A task on one line: its mark, its title, how it is going and its pull
    /// request. A click opens its chat, or the pull request on its number.
    fn row(&self, r: &Row, pr_column: Pixels, p: &Palette) -> AnyElement {
        let id = r.id.clone();
        let mark = if r.new {
            sidebar::mark_box(dot(p))
        } else if r.state == State::Working {
            sidebar::working_mark(p)
        } else {
            let (icon, color) = r.state.icon(p);
            sidebar::mark_box(Icon::new(icon).medium().text_color(color))
        };
        let activity = if r.state == State::Working {
            r.run.activity.unwrap_or("Working")
        } else {
            r.state.label()
        };
        let how = match r.run.elapsed(session::now_ms()) {
            Some(ms) => format!("{} · {activity}", worked(ms)),
            None => activity.to_owned(),
        };
        let source = self.app.clone();
        let task = id.clone();
        // Whole, as the row cuts it.
        let tip = format!("{}\n{}", r.title, r.detail);
        let hover = p.ink;
        let pr = r.pr.clone().map(|(number, url)| {
            div()
                .id(SharedString::from(format!("worktree-pr-{id}")))
                .debug_selector({
                    let id = id.clone();
                    move || format!("worktree-pr-{id}")
                })
                .when(!url.is_empty(), |d| {
                    // A click leaves the keys in the prompt.
                    d.on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                        .focusable()
                        .tab_stop(true)
                        .focus_visible(|d| d.text_color(hover))
                        .hover(|d| d.text_color(hover))
                        .tooltip(|window, cx| {
                            Tooltip::new("Open the pull request").build(window, cx)
                        })
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            cx.open_url(&url);
                        })
                })
                .child(format!("#{number}"))
        });
        let app = self.app.clone();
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
            .child(mark)
            .child(
                div()
                    .id("title")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .type_style(style::UI)
                    .text_color(if r.new { p.ink } else { p.ink_2 })
                    .when(r.new, |d| d.font_weight(style::EMPHASIS))
                    .child(r.title.clone())
                    .tooltip(move |window, cx| {
                        let (source, task, tip) = (source.clone(), task.clone(), tip.clone());
                        Tooltip::element(move |_, cx| {
                            let usage = source
                                .upgrade()
                                .map(|app| app.read(cx).task_usage(&task))
                                .unwrap_or_default();
                            div().max_w(px(400.)).child(format!("{tip}\n{usage}"))
                        })
                        .build(window, cx)
                    }),
            )
            .child(
                div()
                    .debug_selector({
                        let id = id.clone();
                        move || format!("worktree-state-{id}")
                    })
                    // Gives way after the title, in the narrowest windows.
                    .min_w_0()
                    .truncate()
                    .type_style(style::LABEL)
                    .font_weight(FontWeight::NORMAL)
                    .text_color(match r.state {
                        s if s.failed() => p.danger,
                        _ if r.new => p.ink_2,
                        _ => p.muted,
                    })
                    .child(how),
            )
            .child(
                h_flex()
                    .flex_none()
                    .w(pr_column)
                    .justify_end()
                    .font_family(crate::fonts::mono())
                    .type_style(style::CODE_INLINE)
                    .text_color(p.faint)
                    .children(pr),
            )
            .on_click(move |_, window, cx| {
                let _ = app.update(cx, |app, cx| app.open_from_side(&id, window, cx));
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    // Not `*`: it would bring GPUI's own `test` attribute.
    use super::{
        Card, CardModel, GITHUB_FAILED, HEADER, PADDING, PR_COLUMN, ROW, Row, Signals, State,
        Status, TUCK, TurnEnd, px, state, worked,
    };
    use crate::attention::{Pr, PrState};

    fn pr(state: PrState) -> Pr {
        Pr {
            number: 7,
            state,
            waiting: None,
            url: String::new(),
        }
    }

    /// What the card says with `pr` read since the last turn.
    fn says(s: Signals, state_of: Option<PrState>) -> Option<(State, bool)> {
        let s = Signals { pr: state_of, ..s };
        state(s, state_of.map(pr).as_ref())
    }

    fn asked(unread: bool) -> Signals {
        Signals {
            turn_end: Some(TurnEnd::Question),
            unread: unread.then_some(Status::Question),
            ..Signals::default()
        }
    }

    #[test]
    fn each_state_is_new_until_seen() {
        use PrState::{Closed, Failing, Merged, Open, Ready};
        let card = |card, unread: Option<Status>| Signals {
            running: true,
            card: Some(card),
            unread,
            ..Signals::default()
        };
        let ended = |turn_end, unread| Signals {
            turn_end: Some(turn_end),
            unread,
            ..Signals::default()
        };
        // A card waits until it is answered, whatever its pull request says.
        for (which, status, new) in [
            (Card::Question, Status::Question, State::Question),
            (Card::Permission, Status::Question, State::Permission),
            (Card::Plan, Status::Plan, State::Plan),
        ] {
            for pr in [None, Some(Ready), Some(Merged)] {
                assert_eq!(says(card(which, Some(status)), pr), Some((new, true)));
                assert_eq!(says(card(which, None), pr), Some((State::Waiting, false)));
            }
        }
        // A turn that ended leaves once seen, unless its pull request is open.
        for (end, status, new) in [
            (TurnEnd::Failed, Status::Blocked, State::Failed),
            (TurnEnd::Done, Status::Done, State::Finished),
        ] {
            for pr in [None, Some(Merged), Some(Closed)] {
                assert_eq!(says(ended(end, Some(status)), pr), Some((new, true)));
                assert_eq!(says(ended(end, None), pr), None, "{end:?} {pr:?}");
            }
        }
        let done = ended(TurnEnd::Done, None);
        assert_eq!(
            says(done, Some(Open)),
            Some((State::Open("PR open"), false))
        );
        assert_eq!(says(done, Some(Ready)), Some((State::Ready, false)));
        let failed = ended(TurnEnd::Failed, None);
        assert_eq!(says(failed, Some(Open)), Some((State::Failed, false)));
        let red = Signals {
            unread: Some(Status::Blocked),
            ..Signals::default()
        };
        assert_eq!(says(red, Some(Failing)), Some((State::ChecksFail, true)));
        let red = Signals::default();
        assert_eq!(says(red, Some(Failing)), Some((State::ChecksFail, false)));
        // It turned green unseen: no dot for that.
        let green = Signals {
            unread: Some(Status::PrReady),
            ..Signals::default()
        };
        assert_eq!(says(green, Some(Ready)), Some((State::Ready, false)));
        let merged = Signals {
            unread: Some(Status::PrReady),
            ..Signals::default()
        };
        assert_eq!(says(merged, Some(Merged)), None);
        // Back at work, its last news is old.
        let again = Signals {
            running: true,
            unread: Some(Status::Done),
            ..Signals::default()
        };
        assert_eq!(says(again, None), Some((State::Working, false)));
    }

    #[test]
    fn a_closing_question_yields_to_a_ready_pr_once_seen() {
        use PrState::{Closed, Failing, Merged, Open, Ready};
        for pr in [None, Some(Ready), Some(Merged)] {
            assert_eq!(says(asked(true), pr), Some((State::Question, true)));
        }
        assert_eq!(says(asked(false), Some(Ready)), Some((State::Ready, false)));
        for pr in [None, Some(Open), Some(Failing)] {
            assert_eq!(says(asked(false), pr), Some((State::Waiting, false)));
        }
        for pr in [Merged, Closed] {
            assert_eq!(says(asked(false), Some(pr)), None);
        }
        // Not mergeable while main conflicts, whatever its checks say.
        let conflict = Signals {
            main_conflict: true,
            ..Signals::default()
        };
        assert_eq!(
            says(conflict, Some(Ready)),
            Some((State::ConflictsWithMain, false))
        );
    }

    #[test]
    fn a_pr_not_read_since_the_last_turn_is_only_open() {
        let s = Signals::default();
        let mut known = pr(PrState::Ready);
        assert_eq!(
            state(s, Some(&known)),
            Some((State::Open("PR open"), false))
        );
        known.state = PrState::Open;
        known.waiting = Some("checks running");
        assert_eq!(
            state(s, Some(&known)),
            Some((State::Open("PR open"), false))
        );
        let read = Signals {
            pr: Some(PrState::Open),
            ..s
        };
        assert_eq!(
            state(read, Some(&known)),
            Some((State::Open("Checks running"), false))
        );
        known.state = PrState::Merged;
        assert_eq!(state(s, Some(&known)), None);
    }

    fn row(id: &str, state: State, new: bool) -> Row {
        Row {
            id: id.into(),
            title: id.into(),
            state,
            new,
            pr: None,
            detail: String::new(),
            run: Default::default(),
        }
    }

    fn model() -> CardModel {
        CardModel::new(
            vec![
                row("waits", State::Waiting, false),
                row("asks", State::Question, true),
                row("ready", State::Ready, false),
                row("works", State::Working, false),
                row("open", State::Open("Draft"), false),
                row("done", State::Finished, true),
            ],
            None,
        )
    }

    #[test]
    fn one_list_with_the_new_first_and_the_ready_last() {
        let m = model();
        let ids: Vec<&str> = m.rows.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["asks", "done", "works", "waits", "open", "ready"]);
        let counts: Vec<(bool, String)> = m.counts();
        assert_eq!(
            counts,
            [
                (true, "2 new".into()),
                (false, "1 working".into()),
                (false, "1 ready to merge".into())
            ]
        );
        // Nothing counted, it is still listed.
        let quiet = CardModel::new(vec![row("a", State::Waiting, false)], None);
        assert!(quiet.shows() && quiet.counts().is_empty());
        assert!(!CardModel::new(vec![], Some("offline".into())).shows());
    }

    #[test]
    fn its_height_is_its_rows_up_to_the_most_it_may_take() {
        let mut m = model();
        let closed = px(HEADER + TUCK + 1.);
        assert_eq!(m.height(px(400.)), closed);
        m.open = true;
        let rows = 6. * ROW + PADDING;
        assert_eq!(m.height(px(1000.)), closed + px(rows));
        assert_eq!(m.height(px(200.)), closed + px(200.));
        m.github_failed = Some("offline".into());
        assert_eq!(m.height(px(1000.)), closed + px(rows + GITHUB_FAILED));
    }

    #[test]
    fn the_pr_column_fits_the_longest_number() {
        let mut m = model();
        assert_eq!(m.pr_column(), px(PR_COLUMN));
        m.rows[0].pr = Some((123_456, String::new()));
        assert!(m.pr_column() > px(PR_COLUMN));
    }

    #[test]
    fn working_time_keeps_seconds() {
        assert_eq!(worked(999), "0:00");
        assert_eq!(worked(59_999), "0:59");
        assert_eq!(worked(725_000), "12:05");
        assert_eq!(worked(3_901_000), "1:05:01");
    }
}
