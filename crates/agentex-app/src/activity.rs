//! Background activity belongs to the visible conversation. Only metadata
//! is watched while its card in the composer's stack is closed (see
//! [`crate::composer_stack`]).
//!
//! The card lists what runs, one line per task, then what failed. A task that
//! ends any other way leaves the list, unless it is open: then it stays until
//! the user closes it. Failed ones go once nothing runs and the card is
//! closed.
use super::*;
use crate::icons::Lucide;
use crate::style::{IconSize as _, TypeExt as _};
use agentex_core::model_name::{format_model_id, model_display_name};
use agentex_core::tasks::{TaskInfo, TaskKind};
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    time::Duration,
};

/// Height of a task's row.
const ROW: f32 = 32.;
/// How far a task sits in from the one it belongs to.
const INDENT: f32 = 18.;
/// How far an arrow key scrolls the list.
const SCROLL_STEP: f32 = 48.;
/// Characters of a title worth laying out: more than any row shows.
const TITLE_MAX: usize = 400;
/// The end of an output that an open task shows, in lines and characters.
const OUTPUT_LINES: usize = 40;
const OUTPUT_MAX: usize = 8000;

#[derive(Default)]
pub(super) struct Activity {
    pub(super) open: bool,
    /// The conversation it shows, by its token.
    token: u64,
    /// The task a link opened: the card shows only that one until it is
    /// closed.
    target: Option<String>,
    /// The session's tasks, and those it forgot that the card still shows.
    pub(super) tasks: Vec<TaskInfo>,
    /// Ended tasks that aren't listed again: nothing ran and the card was
    /// closed since they ended.
    dismissed: HashSet<String>,
    /// Tasks whose output is open.
    open_tasks: HashSet<String>,
    /// The output of the tasks that are open or failed, read when they change.
    task_outputs: HashMap<String, String>,
    /// How each model of the list is named, by its id, worked out when the
    /// list changes: a row is drawn every frame and must not read anything.
    task_models: HashMap<String, String>,

    _changes: Option<Task<()>>,
    _output: Option<Task<()>>,
}

/// A clock wake invalidates this list independently of the main view.
pub(super) struct ActivityBody {
    app: WeakEntity<AgentexApp>,
    pub(super) height: Pixels,
    scroll: ScrollHandle,
    /// The focus of each row, by its task.
    rows: HashMap<String, FocusHandle>,
    /// The task whose row, or its Stop, has the keys, and its place.
    focused: Option<(usize, String)>,
    /// Holds the keys once the last row leaves.
    list: FocusHandle,
}

impl ActivityBody {
    pub(super) fn new(cx: &mut Context<AgentexApp>) -> Entity<Self> {
        let app = cx.weak_entity();
        cx.new(|cx| Self {
            app,
            height: px(0.),
            scroll: ScrollHandle::new(),
            rows: HashMap::new(),
            focused: None,
            list: cx.focus_handle(),
        })
    }

    #[cfg(test)]
    pub(super) fn focused(&self) -> Option<&String> {
        self.focused.as_ref().map(|(_, id)| id)
    }

    /// Gives each row in `ids` its focus, and scrolls to the one the keys
    /// moved to. When the row that has them leaves, they go to the one that
    /// takes its place, not to the prompt: an Enter there would send it.
    fn follow_focus(&mut self, ids: &[String], window: &mut Window, cx: &mut Context<Self>) {
        let left = self.focused.take_if(|(_, id)| {
            !ids.contains(id)
                && self
                    .rows
                    .get(id)
                    .is_some_and(|row| row.contains_focused(window, cx))
        });
        self.rows.retain(|id, _| ids.contains(id));
        for id in ids {
            self.rows
                .entry(id.clone())
                .or_insert_with(|| cx.focus_handle().tab_stop(true));
        }
        if let Some((ix, _)) = left {
            let next = ids.get(ix).or(ids.last()).map(|id| &self.rows[id]);
            window.focus(next.unwrap_or(&self.list), cx);
        }
        let at = ids
            .iter()
            .position(|id| self.rows[id].contains_focused(window, cx));
        let focused = at.map(|ix| (ix, ids[ix].clone()));
        let id = |f: &Option<(usize, String)>| f.as_ref().map(|(_, id)| id.clone());
        if id(&focused) != id(&self.focused) {
            if let Some(ix) = at {
                self.scroll.scroll_to_item(ix);
            }
        }
        self.focused = focused;
    }

    #[cfg(test)]
    pub(super) fn scroll_to_end(&self) {
        self.scroll.scroll_to_bottom();
    }

    pub(super) fn scroll_to_top(&self) {
        self.scroll.set_offset(Point::default());
    }

    /// The arrow keys scroll the list, and the output open in it, while one
    /// of its rows has the keys.
    fn scroll_key(&mut self, e: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let step = match e.keystroke.key.as_str() {
            "up" => SCROLL_STEP,
            "down" => -SCROLL_STEP,
            _ => return,
        };
        let mut offset = self.scroll.offset();
        offset.y = (offset.y + px(step)).clamp(-self.scroll.max_offset().y, px(0.));
        self.scroll.set_offset(offset);
        cx.stop_propagation();
        cx.notify();
    }
}

impl Render for ActivityBody {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(app) = self.app.upgrade() else {
            return div().into_any_element();
        };
        let ids = app.read(cx).activity.row_ids();
        self.follow_focus(&ids, window, cx);
        let p = style::palette(cx);
        let entries = app.update(cx, |app, cx| app.render_tasks(&self.rows, &p, cx));
        v_flex()
            .id("tasks")
            .debug_selector(|| "activity-list".into())
            .max_h(self.height)
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .track_focus(&self.list)
            .on_key_down(cx.listener(Self::scroll_key))
            .px(px(6.))
            .pb_1()
            .when(entries.is_empty(), |d| {
                d.child(
                    div()
                        .flex_none()
                        .p_2()
                        .type_style(style::LABEL)
                        .text_color(p.faint)
                        .child("No background activity"),
                )
            })
            .children(entries)
            .into_any_element()
    }
}

/// How long a task has run, or ran: "3m". A finished one whose end is
/// unknown says how long ago it started.
fn task_time(t: &TaskInfo) -> String {
    let now = session::now_ms();
    if t.running {
        task_clock::compact(now.saturating_sub(t.started_ms))
    } else if t.ended_ms >= t.started_ms && t.ended_ms > 0 {
        task_clock::compact(t.ended_ms - t.started_ms)
    } else {
        format!("{} ago", style::short_ago(t.started_ms))
    }
}

/// How a failed task ended: "exit 1", "signal 9", else "Failed".
fn failure(status: &str) -> String {
    let (what, code) = if let Some(code) = status.strip_prefix("exit ") {
        ("exit", code.strip_prefix("code ").unwrap_or(code))
    } else if let Some(signal) = status.strip_prefix("signal ") {
        ("signal", signal)
    } else {
        return "Failed".into();
    };
    match code.trim().parse::<i64>() {
        Ok(n) => format!("{what} {n}"),
        Err(_) => "Failed".into(),
    }
}

/// The first line of `text` that says something, short enough to lay out.
fn first_line(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(line.chars().take(TITLE_MAX).collect())
}

/// `t`, which the session forgot: if it ran, it ended, nobody knows how.
fn forgotten(mut t: TaskInfo, now: u64) -> TaskInfo {
    if t.running {
        t.running = false;
        t.ended_ms = now;
        t.status.clear();
    }
    t
}

/// The end of a task's output: its last lines, and not a huge one whole.
fn output_end(out: &str) -> String {
    let text = transcript::last_lines(out, OUTPUT_LINES);
    match text.char_indices().rev().nth(OUTPUT_MAX - 1) {
        Some((at, _)) if at > 0 => format!("…{}", &text[at..]),
        _ => text,
    }
}

/// Its mark: a turning loader while it runs, else how it ended.
fn task_mark(t: &TaskInfo, p: &Palette) -> AnyElement {
    let (icon, color) = if t.running {
        return sidebar::working_mark(p);
    } else if t.failed() {
        (Lucide::X, p.danger)
    } else if t.stopped() {
        (Lucide::CircleSlash, p.faint)
    } else if t.status.is_empty() {
        (Lucide::Minus, p.faint)
    } else {
        (Lucide::Check, p.success)
    };
    sidebar::mark_box(Icon::new(icon).medium().text_color(color))
}

/// Whether something has run without a break since `end`.
fn ran_on_since(tasks: &[TaskInfo], end: u64) -> bool {
    let mut reach = end;
    while let Some(t) = tasks
        .iter()
        .find(|t| t.started_ms <= reach && (t.running || t.ended_ms > reach))
    {
        if t.running {
            return true;
        }
        reach = t.ended_ms;
    }
    false
}

/// Whether a task can be stopped individually. Interim guard until #373's
/// `TaskInfo::can_stop()` lands: Codex subagents (`codex:agent:`) are
/// observable without an individual stop RPC, while Codex background
/// terminals and other tasks support Stop.
pub(super) fn can_stop(t: &TaskInfo) -> bool {
    t.running && !t.id.starts_with("codex:agent:")
}

impl Activity {
    /// Whether the card lists `t`.
    fn lists(&self, t: &TaskInfo) -> bool {
        t.running
            || self.open_tasks.contains(&t.id)
            || (t.failed() && !self.dismissed.contains(&t.id))
    }

    /// The rows of the card, as indexes into the tasks with how deep each
    /// sits: what runs first, then what ended, the latest first. A task goes
    /// under the closest listed one it belongs to; one that runs, only under
    /// another that does.
    fn rows(&self) -> Vec<(usize, usize)> {
        let tasks = &self.tasks;
        if let Some(target) = &self.target {
            return tasks
                .iter()
                .position(|t| t.id == *target)
                .map(|i| (i, 0))
                .into_iter()
                .collect();
        }
        let above = |i: usize| {
            let parent = tasks[i].parent.as_ref()?;
            tasks.iter().position(|t| t.id == parent.id)
        };
        let mut listed: Vec<(usize, Option<usize>)> = (0..tasks.len())
            .filter(|&i| self.lists(&tasks[i]))
            .map(|i| {
                let under = std::iter::successors(above(i), |&a| above(a))
                    .take(tasks.len())
                    .find(|&a| tasks[a].running || (!tasks[i].running && self.lists(&tasks[a])));
                (i, under)
            })
            .collect();
        listed.sort_by_key(|&(i, _)| {
            let t = &tasks[i];
            let ended = if t.running {
                0
            } else {
                t.ended_ms.max(t.started_ms)
            };
            (!t.running, Reverse(ended))
        });
        fn nest(
            listed: &[(usize, Option<usize>)],
            under: Option<usize>,
            depth: usize,
            rows: &mut Vec<(usize, usize)>,
        ) {
            for &(i, _) in listed.iter().filter(|(_, u)| *u == under) {
                rows.push((i, depth));
                nest(listed, Some(i), depth + 1, rows);
            }
        }
        let mut rows = Vec::new();
        nest(&listed, None, 0, &mut rows);
        rows
    }

    fn row_ids(&self) -> Vec<String> {
        let id = |(i, _): (usize, usize)| self.tasks[i].id.clone();
        self.rows().into_iter().map(id).collect()
    }

    /// Takes the session's tasks. The session forgets a shell once the model
    /// has read how it ended, or stops it: the ones the card shows stay.
    fn update(&mut self, mut tasks: Vec<TaskInfo>, now: u64) {
        for t in &self.tasks {
            let failed = t.failed() && !self.dismissed.contains(&t.id);
            if (failed || self.open_tasks.contains(&t.id)) && !tasks.iter().any(|n| n.id == t.id) {
                tasks.push(forgotten(t.clone(), now));
            }
        }
        for t in tasks.iter().filter(|t| t.running) {
            self.dismissed.remove(&t.id);
        }
        self.tasks = tasks;
        self.dismiss_ended();
    }

    /// What ended is not listed again once nothing runs and the card is
    /// closed.
    fn dismiss_ended(&mut self) {
        if !self.open && !self.tasks.iter().any(|t| t.running) {
            self.dismissed
                .extend(self.tasks.iter().map(|t| t.id.clone()));
        }
    }

    /// The same for the time its conversation wasn't watched. `known` is what
    /// it had when it was left: the session may have forgotten what ran on.
    fn dismiss_past(&mut self, mut known: Vec<TaskInfo>) {
        known.retain(|k| !self.tasks.iter().any(|t| t.id == k.id));
        known.extend(self.tasks.iter().cloned());
        let past = self
            .tasks
            .iter()
            .filter(|t| !t.running && !ran_on_since(&known, t.ended_ms.max(t.started_ms)))
            .map(|t| t.id.clone())
            .collect::<Vec<_>>();
        self.dismissed.extend(past);
    }

    fn close(&mut self) {
        self.open = false;
        self.target = None;
        self.open_tasks.clear();
        self._output = None;
        self.dismiss_ended();
    }

    pub(super) fn running_times(&self, now: u64) -> impl Iterator<Item = u64> + '_ {
        self.rows()
            .into_iter()
            .map(|(i, _)| &self.tasks[i])
            .filter(|t| t.running)
            .map(move |t| now.saturating_sub(t.started_ms))
    }

    pub(super) fn selected(&self, id: &str) -> bool {
        self.open && self.open_tasks.contains(id)
    }

    /// How many run; `None` when nothing does.
    pub(super) fn label(&self) -> Option<String> {
        let running = self.tasks.iter().filter(|t| t.running).count();
        (running > 0).then(|| format!("{running} running"))
    }
}

impl AgentexApp {
    pub(super) fn watch_activity(&mut self, cx: &mut Context<Self>) {
        // What the card knows of the chat just left waits there.
        let mut left = std::mem::take(&mut self.activity);
        left.close();
        left._changes = None;
        if let Some(conv) = self.conversations.get_mut(&left.token) {
            conv.activity = left;
        }
        self.activity = std::mem::take(&mut self.conv_mut().activity);
        self.activity.token = self.conv().token;
        let known = self.activity.tasks.clone();
        let mut changes = self.conv().session.tasks_changes();
        self.refresh_tasks(cx);
        self.activity.dismiss_past(known);
        self.activity._changes = Some(cx.spawn(async move |this, cx| {
            while changes.changed().await.is_ok() {
                // Let a burst of changes gather, and take them all.
                cx.background_executor()
                    .timer(Duration::from_millis(150))
                    .await;
                changes.borrow_and_update();
                if this.update(cx, |this, cx| this.refresh_tasks(cx)).is_err() {
                    break;
                }
            }
        }));
    }
    pub(super) fn show_activity(&mut self, target: Option<TaskInfo>, cx: &mut Context<Self>) {
        // One card at a time.
        self.fold_worktrees_card(cx);
        self.activity.open = true;
        self.activity_body.read(cx).scroll_to_top();
        self.activity.open_tasks.clear();
        self.activity.target = target.as_ref().map(|t| t.id.clone());
        if let Some(t) = target {
            self.activity.open_tasks.insert(t.id.clone());
            // The session may have forgotten it.
            if !self.activity.tasks.iter().any(|o| o.id == t.id) {
                let t = forgotten(t, session::now_ms());
                self.activity.tasks.push(t);
            }
        }
        cx.notify();
        let mut output = self.conv().session.tasks_output_changes();
        self.refresh_task_models();
        self.refresh_task_outputs_quiet();
        self.activity._output = Some(cx.spawn(async move |this, cx| {
            while output.changed().await.is_ok() {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                output.borrow_and_update();
                let alive = this.update(cx, |this, cx| {
                    if !this.activity.open_tasks.is_empty() {
                        this.refresh_task_outputs(cx);
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        }));
    }

    /// Reads the task list, and the output the card may show; redraws only
    /// if something is different.
    fn refresh_tasks(&mut self, cx: &mut Context<Self>) {
        let tasks = self.conv().session.tasks();
        let before = std::mem::take(&mut self.activity.tasks);
        self.activity.tasks = before.clone();
        self.activity.update(tasks, session::now_ms());
        self.refresh_task_models();
        if self.refresh_task_outputs_quiet() || before != self.activity.tasks {
            cx.notify();
        }
    }

    /// Works out how the models of the list's tasks are named, again from
    /// scratch: the provider or the catalog they are named with may have
    /// changed since the list was read.
    pub(super) fn refresh_task_models(&mut self) {
        let tasks = std::mem::take(&mut self.activity.tasks);
        if self.activity.open {
            self.name_task_models(&tasks);
        }
        self.activity.tasks = tasks;
    }

    /// Works out how the models the list shows are named. Done with the list,
    /// not while a row is drawn: naming one may read a catalog.
    fn name_task_models(&mut self, tasks: &[TaskInfo]) {
        let mut names = HashMap::new();
        for t in tasks {
            if t.model.is_empty() || names.contains_key(&t.model) {
                continue;
            }
            let name = model_display_name(&self.conv().provider, &t.model);
            names.insert(t.model.clone(), name);
        }
        if names != self.activity.task_models {
            self.activity.task_models = names;
        }
    }

    fn refresh_task_outputs(&mut self, cx: &mut Context<Self>) {
        if self.refresh_task_outputs_quiet() {
            cx.notify();
        }
    }

    /// Reads the output of the open tasks and of the failed ones, which the
    /// session may forget; whether any changed.
    fn refresh_task_outputs_quiet(&mut self) -> bool {
        let mut old = std::mem::take(&mut self.activity.task_outputs);
        let mut changed = false;
        let mut outputs = HashMap::new();
        for t in &self.activity.tasks {
            if !self.activity.open_tasks.contains(&t.id) && (t.running || !self.activity.lists(t)) {
                continue;
            }
            let (new, old) = (self.conv().session.task_output(&t.id), old.remove(&t.id));
            // One that runs again starts with none.
            let out = if t.running { new } else { new.or(old.clone()) };
            changed |= out != old;
            if let Some(out) = out {
                outputs.insert(t.id.clone(), out);
            }
        }
        self.activity.task_outputs = outputs;
        changed
    }

    pub(super) fn close_activity(&mut self, cx: &mut Context<Self>) {
        self.activity.close();
        cx.notify();
    }

    /// Opens a task's output, or closes it.
    pub(super) fn toggle_task(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.activity.open_tasks.remove(id) {
            // Closing the one a link opened goes on to the whole list.
            self.activity.target.take_if(|t| t == id);
        } else {
            self.activity.open_tasks.insert(id.to_string());
        }
        self.refresh_task_outputs_quiet();
        cx.notify();
    }

    fn render_tasks(
        &self,
        focus: &HashMap<String, FocusHandle>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        self.activity
            .rows()
            .into_iter()
            .filter_map(|(i, depth)| {
                let t = &self.activity.tasks[i];
                Some(self.task_entry(t, depth, focus.get(&t.id)?, p, cx))
            })
            .collect()
    }

    /// One task on one line: its state, its name and how long it has run, or
    /// how it ended. One that runs has a Stop. Its output goes under it while
    /// it is open.
    fn task_entry(
        &self,
        t: &TaskInfo,
        depth: usize,
        focus: &FocusHandle,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.activity.open_tasks.contains(&t.id);
        let (id, stop_id) = (t.id.clone(), t.id.clone());
        let selector = |what: &str| {
            let name = format!("{what}-{}", t.id);
            move || name
        };
        let (start, end, running) = (t.started_ms, t.ended_ms, t.running);
        let (how, tone, timed) = if t.failed() {
            (failure(&t.status), p.danger, false)
        } else if t.stopped() {
            ("Stopped".into(), p.faint, false)
        } else {
            (task_time(t), p.faint, running || (end > 0 && end >= start))
        };
        let row = h_flex()
            .id("row")
            .debug_selector(selector("task"))
            .track_focus(focus)
            .focus_visible(|r| r.bg(p.hover))
            // A click leaves the keys in the prompt.
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .h(px(ROW))
            .w_full()
            .overflow_hidden()
            .pl(px(8. + INDENT * depth as f32))
            .pr_1()
            .gap_2p5()
            .rounded(style::RADIUS_MD)
            .cursor_pointer()
            .hover(|r| r.bg(p.hover))
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_task(&id, cx)))
            .child(task_mark(t, p))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .type_style(style::UI)
                    .text_color(if running { p.ink_2 } else { p.muted })
                    .child(first_line(&t.title).unwrap_or_else(|| t.kind.label().into())),
            )
            .child(
                div()
                    .id("duration")
                    .debug_selector(selector("task-how"))
                    .flex_none()
                    .type_style(style::LABEL)
                    .font_weight(FontWeight::NORMAL)
                    .text_color(tone)
                    .child(how)
                    .when(timed, |d| {
                        d.tooltip(move |window, cx| {
                            let until = if running { session::now_ms() } else { end };
                            Tooltip::new(task_clock::exact(until.saturating_sub(start)))
                                .build(window, cx)
                        })
                    }),
            )
            .when(can_stop(t), |row| {
                row.child(
                    div()
                        .flex_none()
                        .debug_selector(selector("task-stop"))
                        .child(
                            Button::new("stop")
                                .ghost()
                                .xsmall()
                                .child(div().size(px(10.)).rounded(px(2.)).bg(p.muted))
                                .tooltip("Stop")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.conv().session.stop_task(&stop_id);
                                    this.refresh_tasks(cx);
                                })),
                        ),
                )
            });
        // By its task: rows come and go, and a click or the keys on one must
        // not land on the next.
        v_flex()
            .id(SharedString::from(format!("task-{}", t.id)))
            .flex_none()
            .w_full()
            .child(row)
            .when(open, |entry| {
                entry.child(
                    self.task_output(t, p, cx)
                        .debug_selector(selector("task-output"))
                        .ml(px(8. + INDENT * (depth + 1) as f32))
                        .mt_1()
                        .mb_2(),
                )
            })
            .into_any_element()
    }

    /// What an open task shows: its latest output, and what an agent is.
    fn task_output(&self, t: &TaskInfo, p: &Palette, cx: &mut Context<Self>) -> Div {
        let out = self
            .activity
            .task_outputs
            .get(&t.id)
            .filter(|out| !out.trim().is_empty());
        let text = match out {
            Some(out) => output_end(out),
            // Nothing yet is only true while it runs.
            None if t.running => "Waiting for output…".to_string(),
            None => "No output".to_string(),
        };
        let mut agent = Vec::new();
        if t.kind == TaskKind::Agent {
            agent.extend(first_line(&t.agent_type));
            if !t.model.is_empty() {
                let name = self.activity.task_models.get(&t.model).cloned();
                agent.push(name.unwrap_or_else(|| format_model_id(&t.model)));
            }
        }
        v_flex()
            .px_3()
            .py_2()
            .gap_1()
            .overflow_hidden()
            .rounded(style::RADIUS_MD)
            .bg(p.sunken)
            .text_xs()
            .when(!agent.is_empty(), |d| {
                d.child(
                    div()
                        .truncate()
                        .text_color(p.faint)
                        .child(agent.join(" · ")),
                )
            })
            .child(
                div()
                    .w_full()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(if out.is_none() { p.faint } else { p.muted })
                    .child(text),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Activity, can_stop, failure, first_line, output_end, ran_on_since};
    use agentex_core::tasks::{TaskInfo, TaskKind, TaskParent};

    #[test]
    fn the_cards_label_counts_running_tasks() {
        let mut activity = Activity::default();
        assert_eq!(activity.label(), None);
        activity.tasks = vec![task("done", TaskKind::Shell, false, None)];
        assert_eq!(activity.label(), None);
        activity.tasks.push(task("s1", TaskKind::Shell, true, None));
        activity.tasks.push(task("a1", TaskKind::Agent, true, None));
        assert_eq!(activity.label().as_deref(), Some("2 running"));
    }

    #[test]
    fn can_stop_gates_codex_agents_only() {
        assert!(can_stop(&task("shell-1", TaskKind::Shell, true, None)));
        assert!(can_stop(&task("agent-1", TaskKind::Agent, true, None)));
        assert!(can_stop(&task("wf-1", TaskKind::Workflow, true, None)));
        assert!(can_stop(&task("codex:term:1", TaskKind::Shell, true, None)));
        assert!(!can_stop(&task(
            "codex:agent:1",
            TaskKind::Agent,
            true,
            None
        )));
        assert!(!can_stop(&task("shell-done", TaskKind::Shell, false, None)));
    }

    fn task(id: &str, kind: TaskKind, running: bool, parent: Option<&str>) -> TaskInfo {
        TaskInfo {
            id: id.into(),
            kind,
            running,
            started_ms: 1000,
            ended_ms: if running { 0 } else { 2000 },
            parent: parent.map(|p| TaskParent {
                id: p.into(),
                title: p.into(),
            }),
            ..TaskInfo::default()
        }
    }

    fn failed(id: &str, ended_ms: u64, parent: Option<&str>) -> TaskInfo {
        TaskInfo {
            status: "exit 1".into(),
            ended_ms,
            ..task(id, TaskKind::Shell, false, parent)
        }
    }

    fn listing(tasks: Vec<TaskInfo>) -> Activity {
        Activity {
            tasks,
            ..Activity::default()
        }
    }

    /// The rows the card draws: each task's id and how deep it sits.
    fn rows(a: &Activity) -> Vec<(&str, usize)> {
        a.rows()
            .into_iter()
            .map(|(i, depth)| (a.tasks[i].id.as_str(), depth))
            .collect()
    }

    #[test]
    fn what_runs_comes_first_then_what_failed_and_the_rest_is_not_listed() {
        let mut stopped = task("stopped", TaskKind::Shell, false, None);
        stopped.status = "killed".into();
        let a = listing(vec![
            failed("old", 2000, None),
            task("done", TaskKind::Shell, false, None),
            stopped,
            failed("new", 3000, None),
            task("sh", TaskKind::Shell, true, None),
            task("wf", TaskKind::Workflow, true, None),
        ]);
        assert_eq!(rows(&a), [("sh", 0), ("wf", 0), ("new", 0), ("old", 0)]);
    }

    #[test]
    fn a_task_sits_under_the_one_it_belongs_to() {
        let a = listing(vec![
            task("ag", TaskKind::Agent, true, None),
            failed("bad", 2000, Some("ag")),
            task("done", TaskKind::Shell, false, Some("ag")),
            task("deep", TaskKind::Shell, true, Some("done")),
            task("sh", TaskKind::Shell, true, Some("ag")),
            task("inner", TaskKind::Shell, true, Some("sh")),
            task("orphan", TaskKind::Shell, true, Some("gone")),
        ]);
        assert_eq!(
            rows(&a),
            [
                ("ag", 0),
                // Its own parent ended: it goes under the agent.
                ("deep", 1),
                ("sh", 1),
                ("inner", 2),
                ("bad", 1),
                ("orphan", 0),
            ]
        );
    }

    #[test]
    fn a_running_child_of_an_ended_parent_stays_listed() {
        let mut a = listing(vec![
            task("fin", TaskKind::Agent, false, None),
            task("fin-sh", TaskKind::Shell, true, Some("fin")),
            failed("bad", 2000, None),
            task("bad-sh", TaskKind::Shell, true, Some("bad")),
            failed("bad-too", 1500, Some("bad")),
        ]);
        assert_eq!(
            rows(&a),
            [("fin-sh", 0), ("bad-sh", 0), ("bad", 0), ("bad-too", 1)]
        );
        // Open, the ended one is listed, after what runs.
        a.open_tasks.insert("fin".into());
        assert_eq!(rows(&a)[..2], [("fin-sh", 0), ("bad-sh", 0)]);
        assert!(rows(&a).contains(&("fin", 0)));
    }

    #[test]
    fn an_open_task_that_ends_stays_until_it_is_closed() {
        let mut a = listing(vec![
            task("a", TaskKind::Shell, true, None),
            task("b", TaskKind::Shell, true, None),
        ]);
        a.open = true;
        a.open_tasks.extend(["a".into(), "b".into()]);
        // One ends well. The session forgets the other while it runs.
        a.update(vec![task("a", TaskKind::Shell, false, None)], 9000);
        assert_eq!(rows(&a), [("b", 0), ("a", 0)]);
        // Nobody knows how that one ended.
        let b = &a.tasks[1];
        assert!(!b.running && b.status.is_empty() && b.ended_ms == 9000);
        a.open_tasks.remove("a");
        assert_eq!(rows(&a), [("b", 0)]);
        a.close();
        assert!(rows(&a).is_empty());
    }

    #[test]
    fn failed_tasks_stay_until_nothing_runs_and_the_card_is_closed() {
        let run = |id| task(id, TaskKind::Shell, true, None);
        let mut a = Activity::default();
        a.update(vec![run("a"), failed("bad", 2000, None)], 3000);
        assert_eq!(rows(&a), [("a", 0), ("bad", 0)]);
        // The model read it, so the session forgot it.
        a.update(vec![run("a")], 3000);
        assert_eq!(rows(&a), [("a", 0), ("bad", 0)]);
        // Nothing runs, but the card is open.
        a.open = true;
        a.update(vec![], 4000);
        assert_eq!(rows(&a), [("bad", 0)]);
        a.update(vec![run("b")], 5000);
        assert_eq!(rows(&a), [("b", 0), ("bad", 0)]);
        a.close();
        assert_eq!(rows(&a), [("b", 0), ("bad", 0)]);
        // Nothing runs and it is closed: gone, also with the next task.
        a.update(vec![failed("bad", 2000, None)], 6000);
        a.update(vec![failed("bad", 2000, None), run("c")], 7000);
        assert_eq!(rows(&a), [("c", 0)]);
        // The same task fails again: news.
        a.update(vec![run("bad"), run("c")], 8000);
        a.update(vec![failed("bad", 9000, None), run("c")], 9000);
        assert_eq!(rows(&a), [("c", 0), ("bad", 0)]);
    }

    #[test]
    fn a_failure_from_before_a_quiet_time_is_past() {
        let at = |id: &str, started_ms, ended_ms| TaskInfo {
            started_ms,
            ended_ms,
            running: ended_ms == 0,
            ..task(id, TaskKind::Shell, false, None)
        };
        let tasks = [at("a", 1000, 3000), at("b", 2500, 5000), at("c", 4000, 0)];
        assert!(ran_on_since(&tasks, 2000));
        assert!(ran_on_since(&tasks, 4500));
        assert!(!ran_on_since(&tasks[..2], 2000));
        let gap = [at("a", 1000, 3000), at("c", 4000, 0)];
        assert!(!ran_on_since(&gap, 2000));

        let mut a = listing(vec![failed("bad", 2000, None), at("c", 4000, 0)]);
        a.dismiss_past(vec![]);
        assert_eq!(rows(&a), [("c", 0)]);

        // What ran in between was forgotten by the session, not by the chat.
        let mut a = listing(vec![failed("bad", 2000, None), at("c", 4000, 0)]);
        a.dismiss_past(vec![at("a", 1000, 5000)]);
        assert_eq!(rows(&a), [("c", 0), ("bad", 0)]);
    }

    #[test]
    fn a_huge_line_of_output_is_cut_to_its_end() {
        assert_eq!(output_end("a\nb\n"), "a\nb");
        assert_eq!(output_end(&"x".repeat(8000)).len(), 8000);
        let cut = output_end(&format!("start{}end", "é".repeat(9000)));
        assert!(cut.starts_with("…é") && cut.ends_with("end"));
        assert_eq!(cut.chars().count(), 8001);
    }

    #[test]
    fn a_name_is_one_line_and_a_failure_says_how_it_ended() {
        assert_eq!(
            first_line("\n  cat <<EOF\nx\nEOF").as_deref(),
            Some("cat <<EOF")
        );
        assert_eq!(first_line("a\r\nb").as_deref(), Some("a"));
        assert_eq!(first_line(" \n"), None);
        assert_eq!(first_line(&"é".repeat(9000)).unwrap().chars().count(), 400);

        for (status, says) in [
            ("exit 1", "exit 1"),
            ("exit code 101", "exit 101"),
            ("signal 9", "signal 9"),
            ("failed (killed by a signal)", "Failed"),
            ("failed: no such\nfile", "Failed"),
            ("exit badly\nand long", "Failed"),
        ] {
            assert_eq!(failure(status), says);
        }
    }
}
