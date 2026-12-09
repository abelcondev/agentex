//! Opening a subagent: its transcript, built from the events the core
//! forwards ([`AgentEvent::Subagent`]), replaces the main one, under a
//! breadcrumb bar. In memory only: a session opened later has just the
//! agents' reports.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::*;
use crate::transcript::{Live, duration_label, type_color};

/// What the composer says of an agent whose session was opened again.
pub(crate) const DETACHED: &str = "This agent is no longer running in this session";

/// How a subagent's run stands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum AgentStatus {
    Running,
    Completed,
    Failed,
    Killed,
}

impl AgentStatus {
    /// From the core's `completed`, `failed` or `killed`.
    fn parse(s: &str) -> Self {
        match s {
            "failed" => Self::Failed,
            "killed" => Self::Killed,
            _ => Self::Completed,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::Completed => "Completed",
            Self::Failed => "Failed",
            Self::Killed => "Killed",
        }
    }
}

/// One subagent's transcript and state.
pub(crate) struct SubView {
    pub(crate) description: String,
    /// Its agent type's color.
    pub(crate) color: Option<String>,
    /// The agent that started it, when it is a subagent's own.
    pub(crate) parent: Option<String>,
    /// Whether it runs in the background: only those can be stopped.
    pub(crate) background: bool,
    pub(crate) status: AgentStatus,
    /// When its latest run started, and how long that run took once ended.
    pub(crate) started: Instant,
    pub(crate) took: Option<Duration>,
    pub(crate) items: Vec<Item>,
    pub(crate) live: Live,
    pub(crate) expanded_groups: HashSet<usize>,
    pub(crate) scroll: ScrollHandle,
    /// Whether it was opened before: the first time it starts at its end.
    opened: bool,
    /// Its session was opened again after being left: the agent is gone
    /// from it, so the transcript is only to read.
    pub(crate) detached: bool,
}

impl SubView {
    fn new(description: String) -> Self {
        Self {
            description,
            color: None,
            parent: None,
            background: false,
            status: AgentStatus::Running,
            started: Instant::now(),
            took: None,
            items: Vec::new(),
            live: Live::default(),
            expanded_groups: HashSet::new(),
            scroll: ScrollHandle::new(),
            opened: false,
            detached: false,
        }
    }

    /// "Running · 1m 12s", or how it ended and how long it took.
    pub(crate) fn status_text(&self) -> String {
        let took = self.took.unwrap_or_else(|| self.started.elapsed());
        format!("{} · {}", self.status.label(), duration_label(took))
    }
}

/// The subagents a conversation has seen, and which one is open.
#[derive(Default)]
pub(crate) struct Views {
    pub(crate) agents: HashMap<String, SubView>,
    /// The `agent` call that started each, to open it from the call's row.
    pub(crate) calls: HashMap<String, String>,
    /// The open agents, outermost first; empty shows the main transcript.
    pub(crate) path: Vec<String>,
    /// The main conversation wrote something while an agent was open.
    pub(crate) news: bool,
}

impl Views {
    /// The agent open now.
    pub(crate) fn shown(&self) -> Option<&SubView> {
        self.agents.get(self.path.last()?)
    }

    pub(crate) fn shown_mut(&mut self) -> Option<&mut SubView> {
        let id = self.path.last()?;
        self.agents.get_mut(id)
    }

    /// Agent `id` and the agents above it, outermost first.
    pub(crate) fn path_to(&self, id: &str) -> Vec<String> {
        let mut path = vec![id.to_string()];
        while let Some(parent) = self
            .agents
            .get(path.last().expect("not empty"))
            .and_then(|v| v.parent.clone())
        {
            // A cycle can't happen, but a loop here would hang the UI.
            if path.contains(&parent) {
                break;
            }
            path.push(parent);
        }
        path.reverse();
        path
    }

    /// Applies an event of subagent `agent_id` (see [`AgentEvent::Subagent`]):
    /// into its transcript, by the code the main one uses. Returns whether
    /// the window needs to redraw: only for an agent on the breadcrumb, or
    /// when a run starts or ends (the rows and the Tasks tab show that).
    pub(crate) fn on_subagent(
        &mut self,
        agent_id: String,
        call_id: Option<String>,
        parent: Option<String>,
        ev: AgentEvent,
        cx: &mut App,
    ) -> bool {
        // Its own subagents, wrapped once more.
        if let AgentEvent::Subagent {
            agent_id: inner,
            call_id: inner_call,
            event,
        } = ev
        {
            return self.on_subagent(inner, inner_call, Some(agent_id), *event, cx);
        }
        let open = self.path.contains(&agent_id);
        let shown = self.path.last() == Some(&agent_id);
        if let Some(call) = call_id {
            self.calls.insert(call, agent_id.clone());
        }
        let view = self
            .agents
            .entry(agent_id)
            .or_insert_with(|| SubView::new("subagent".into()));
        if parent.is_some() {
            view.parent = parent;
        }
        let follow = shown && at_bottom(&view.scroll);
        let mut changed = open;
        match &ev {
            AgentEvent::SubagentStarted {
                description,
                color,
                prompt,
                background,
            } => {
                changed = true;
                if !description.is_empty() {
                    view.description = description.clone();
                }
                view.color = color.clone().or(view.color.take());
                view.background = *background;
                view.status = AgentStatus::Running;
                view.started = Instant::now();
                view.took = None;
                view.items.push(Item::user(prompt.clone(), Vec::new()));
                // Its run is its turn: its loop sends no turn events.
                transcript::apply(
                    &mut view.items,
                    &mut view.live,
                    &AgentEvent::TurnStarted,
                    !shown,
                    cx,
                );
            }
            AgentEvent::SubagentEnded { status } => {
                changed = true;
                view.status = AgentStatus::parse(status);
                view.took = Some(view.started.elapsed());
                // Its turn ended with it, whatever it got to say.
                transcript::apply(
                    &mut view.items,
                    &mut view.live,
                    &AgentEvent::TurnEnded,
                    !shown,
                    cx,
                );
            }
            // A message the user or the main agent sent it.
            AgentEvent::FollowupSent { text, .. } => {
                view.items.push(Item::user(text.clone(), Vec::new()));
            }
            ev => transcript::apply(&mut view.items, &mut view.live, ev, !shown, cx),
        }
        if follow {
            view.scroll.scroll_to_bottom();
        }
        changed
    }
}

impl AgentexApp {
    /// The agent open now, if any.
    pub(crate) fn shown_agent(&self) -> Option<&SubView> {
        self.views.shown()
    }

    /// The items the transcript shows: the open agent's or the main ones.
    pub(crate) fn shown_items(&self) -> &Vec<Item> {
        match self.views.shown() {
            Some(v) => &v.items,
            None => &self.items,
        }
    }

    pub(crate) fn shown_items_mut(&mut self) -> &mut Vec<Item> {
        match self.views.shown_mut() {
            Some(v) => &mut v.items,
            None => &mut self.items,
        }
    }

    pub(crate) fn shown_groups_mut(&mut self) -> &mut HashSet<usize> {
        match self.views.shown_mut() {
            Some(v) => &mut v.expanded_groups,
            None => &mut self.expanded_groups,
        }
    }

    /// Whether the agent whose transcript shows is in a turn.
    pub(crate) fn shown_running(&self) -> bool {
        match self.views.shown() {
            Some(v) => v.live.running,
            None => self.running,
        }
    }

    pub(crate) fn shown_scroll(&self) -> &ScrollHandle {
        match self.views.shown() {
            Some(v) => &v.scroll,
            None => &self.scroll,
        }
    }

    /// Opens agent `id`'s transcript, if there is one.
    pub(crate) fn open_agent(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.views.agents.contains_key(id) {
            return;
        }
        self.views.path = self.views.path_to(id);
        if let Some(v) = self.views.agents.get_mut(id) {
            if std::mem::take(&mut v.live.stale) {
                // Text came in while nobody looked: build its views now.
                for item in &mut v.items {
                    if let Item::Assistant { view, text } = item {
                        *view = cx.new(|cx| TextViewState::markdown(text, cx));
                    }
                }
            }
            if !std::mem::replace(&mut v.opened, true) {
                v.scroll.scroll_to_bottom();
            }
        }
        self.settings = None;
        self.input.update(cx, |s, cx| s.focus(window, cx));
        // One timer for all: the elapsed time of a running agent moves.
        self.agent_tick = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let keep = this.update(cx, |this, cx| {
                    if this
                        .views
                        .shown()
                        .is_some_and(|v| v.status == AgentStatus::Running)
                    {
                        cx.notify();
                    }
                    let open = !this.views.path.is_empty();
                    if !open {
                        this.agent_tick = None;
                    }
                    open
                });
                if !keep.unwrap_or(false) {
                    break;
                }
            }
        }));
        cx.notify();
    }

    /// Goes back up to the first `depth` open agents: 0 is the main
    /// transcript.
    pub(crate) fn close_agents(
        &mut self,
        depth: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.views.path.len() <= depth {
            return;
        }
        self.views.path.truncate(depth);
        if depth == 0 {
            self.views.news = false;
            // The main turn that ended meanwhile is seen now.
            self.mark_open_read(cx);
        }
        self.input.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    /// The agent a tool call started, if its transcript can be opened.
    pub(crate) fn agent_of_call(&self, call_id: &str) -> Option<&str> {
        self.views.calls.get(call_id).map(String::as_str)
    }

    /// Sends the composer's text to the open agent.
    pub(crate) fn message_open_agent(
        &mut self,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.views.path.last().cloned() else {
            return;
        };
        if self.views.shown().is_some_and(|v| v.detached) {
            if let Some(v) = self.views.agents.get_mut(&id) {
                v.items.push(Item::Error(DETACHED.into()));
            }
            cx.notify();
            return;
        }
        self.input.update(cx, |s, cx| s.set_value("", window, cx));
        if let Err(e) = self.session.message_agent(&id, &text)
            && let Some(v) = self.views.agents.get_mut(&id)
        {
            v.items.push(Item::Error(format!("{e:#}")));
        }
        // A resumed agent starts again and shows the message as its prompt;
        // a running one shows it when it takes it, at its next step.
        if let Some(v) = self.views.agents.get(&id) {
            v.scroll.scroll_to_bottom();
        }
        cx.notify();
    }

    /// The bar over an open agent's transcript: where it is, how it stands,
    /// Stop, and news from the main conversation.
    pub(crate) fn render_breadcrumb(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let open = self.shown_agent()?;
        let p = style::palette(cx);
        let path = &self.views.path;
        let mut crumbs = h_flex().gap_1p5().flex_1().min_w_0().overflow_hidden();
        crumbs = crumbs
            .child(
                sidebar::icon_button(
                    "agent-back",
                    IconName::ArrowLeft,
                    "Back to the conversation (Esc)",
                )
                .xsmall()
                .on_click(cx.listener(|this, _, window, cx| this.close_agents(0, window, cx))),
            )
            .child(
                div()
                    .id("crumb-main")
                    .flex_none()
                    .cursor_pointer()
                    .text_sm()
                    .text_color(p.muted)
                    .hover(|d| d.text_color(p.text))
                    .child("Main")
                    .on_click(cx.listener(|this, _, window, cx| this.close_agents(0, window, cx))),
            );
        for (depth, id) in path.iter().enumerate() {
            let Some(v) = self.views.agents.get(id) else {
                continue;
            };
            let last = depth + 1 == path.len();
            crumbs = crumbs
                .child(div().flex_none().text_sm().text_color(p.faint).child("›"))
                .child(
                    h_flex()
                        .id(("crumb", depth))
                        .gap_1p5()
                        .min_w_0()
                        .text_sm()
                        .when(!last, |d| {
                            d.cursor_pointer()
                                .text_color(p.muted)
                                .hover(|d| d.text_color(p.text))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.close_agents(depth + 1, window, cx)
                                }))
                        })
                        .when(last, |d| {
                            d.font_weight(FontWeight::MEDIUM).text_color(p.text)
                        })
                        .child(
                            div().flex_none().size(px(8.)).rounded_full().bg(v
                                .color
                                .as_deref()
                                .and_then(type_color)
                                .unwrap_or(p.faint)),
                        )
                        .child(div().min_w_0().truncate().child(v.description.clone())),
                );
        }
        let status_color = match open.status {
            AgentStatus::Running => p.muted,
            AgentStatus::Completed => p.success,
            AgentStatus::Failed => p.danger,
            AgentStatus::Killed => p.warning,
        };
        let id = self.views.path.last().cloned().unwrap_or_default();
        Some(
            h_flex()
                .w_full()
                .flex_none()
                .gap_3()
                .px_3()
                .py_1p5()
                .border_b_1()
                .border_color(p.border)
                .child(crumbs)
                .when(self.views.news, |row| {
                    row.child(
                        Button::new("main-news")
                            .outline()
                            .xsmall()
                            .label("Main has news")
                            .tooltip("The main conversation wrote something: go back to it")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_agents(0, window, cx)),
                            ),
                    )
                })
                .child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(status_color)
                        .child(open.status_text()),
                )
                .when(
                    open.status == AgentStatus::Running && open.background && !open.detached,
                    |row| {
                        row.child(
                            Button::new("agent-stop")
                                .outline()
                                .xsmall()
                                .label("Stop")
                                .tooltip("Stop this agent")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.session.stop_task(&id);
                                    cx.notify();
                                })),
                        )
                    },
                )
                .into_any_element(),
        )
    }
}

/// Whether a transcript is scrolled to (or near) its end.
pub(crate) fn at_bottom(scroll: &ScrollHandle) -> bool {
    let max = scroll.max_offset().y;
    let offset = -scroll.offset().y;
    max - offset <= px(FOLLOW_SLACK)
}

#[cfg(test)]
mod tests {
    use super::{AgentStatus, SubView, Views};

    fn view(parent: Option<&str>) -> SubView {
        let mut v = SubView::new("task".into());
        v.parent = parent.map(String::from);
        v
    }

    #[test]
    fn breadcrumb_path_runs_from_the_outermost_agent() {
        let mut views = Views::default();
        views.agents.insert("a".into(), view(None));
        views.agents.insert("b".into(), view(Some("a")));
        views.agents.insert("c".into(), view(Some("b")));
        assert_eq!(views.path_to("c"), ["a", "b", "c"]);
        assert_eq!(views.path_to("a"), ["a"]);
        // A parent that is not known stays at the top.
        views.agents.insert("d".into(), view(Some("gone")));
        assert_eq!(views.path_to("d"), ["gone", "d"]);
        views.path = views.path_to("b");
        assert!(views.shown().is_some());
        views.path.truncate(1);
        assert_eq!(views.path.last().map(String::as_str), Some("a"));
    }

    #[test]
    fn status_comes_from_the_core_words() {
        assert_eq!(AgentStatus::parse("failed"), AgentStatus::Failed);
        assert_eq!(AgentStatus::parse("killed"), AgentStatus::Killed);
        assert_eq!(AgentStatus::parse("completed"), AgentStatus::Completed);
    }
}
