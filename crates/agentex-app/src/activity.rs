//! Background activity belongs to the visible conversation. Only metadata
//! is watched while the popover is closed.
use super::*;
use crate::icons::Lucide;
use agentex_core::model_name::{format_model_id, model_display_name};
use agentex_core::tasks::{TaskInfo, TaskKind};
use std::{collections::HashSet, time::Duration};

#[derive(Default)]
pub(super) struct Activity {
    pub(super) open: bool,
    target: Option<TaskInfo>,
    pub(super) tasks: Vec<TaskInfo>,
    /// Whether the older finished tasks are listed too.
    older_tasks: bool,
    /// Tasks whose output is open.
    open_tasks: HashSet<String>,
    /// The output of the tasks that are open, read when they change.
    task_outputs: std::collections::HashMap<String, String>,
    /// How each model of the list is named, by its id, worked out when the
    /// list changes: a row is drawn every frame and must not read anything.
    task_models: std::collections::HashMap<String, String>,

    _changes: Option<Task<()>>,
    _output: Option<Task<()>>,
    _tick: Option<Task<()>>,
}
/// "45s", "3m", "2h 5m".
fn span(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m", secs / 60),
        _ => format!("{}h {}m", secs / 3600, secs % 3600 / 60),
    }
}

/// How long a task has run, or ran: "3m". A finished one whose end is
/// unknown says how long ago it started.
fn task_time(t: &TaskInfo) -> String {
    let now = session::now_ms();
    if t.running {
        span(now.saturating_sub(t.started_ms) / 1000)
    } else if t.ended_ms >= t.started_ms && t.ended_ms > 0 {
        span((t.ended_ms - t.started_ms) / 1000)
    } else {
        format!("{} ago", style::short_ago(t.started_ms))
    }
}

/// Finished tasks (roots) listed before the rest are folded away.
const DONE_SHOWN: usize = 5;

/// A row of the Tasks list and the rows nested under it, as indexes into
/// the task list.
#[derive(Debug, PartialEq, Eq)]
struct Group {
    root: usize,
    /// The rows under it, in the order they show, with how deep they sit: 1
    /// under the root, 2 under those, and so on.
    children: Vec<(usize, usize)>,
    /// For a task listed on its own because the agent that started it ended
    /// first: that agent, whose name the row shows it comes from.
    from: Option<usize>,
}

/// The tasks `i` started directly, as indexes.
fn children_of(tasks: &[TaskInfo], i: usize) -> Vec<usize> {
    let id = &tasks[i].id;
    tasks
        .iter()
        .enumerate()
        .filter(|(j, c)| *j != i && c.parent.as_ref().is_some_and(|p| &p.id == id))
        .map(|(j, _)| j)
        .collect()
}

/// A row for `root` and what it started: a task that still runs stays under
/// it, and one it left running after ending gets a row of its own.
fn group_of(
    tasks: &[TaskInfo],
    root: usize,
    from: Option<usize>,
    running: &mut Vec<Group>,
) -> Group {
    let mut children = Vec::new();
    nest_children(tasks, root, 1, tasks[root].running, &mut children, running);
    Group {
        root,
        children,
        from,
    }
}

/// Adds what `i` started to `rows` while `i` runs; a task that runs under an
/// agent that ended goes to `running` on its own, saying where it comes from.
fn nest_children(
    tasks: &[TaskInfo],
    i: usize,
    depth: usize,
    runs: bool,
    rows: &mut Vec<(usize, usize)>,
    running: &mut Vec<Group>,
) {
    for c in children_of(tasks, i) {
        if runs {
            rows.push((c, depth));
            nest_children(tasks, c, depth + 1, tasks[c].running, rows, running);
        } else if tasks[c].running {
            let group = group_of(tasks, c, Some(i), running);
            running.push(group);
        } else {
            rows.push((c, depth));
            nest_children(tasks, c, depth + 1, false, rows, running);
        }
    }
}

/// The list in three groups, Running first, then Failed and Done (newest end
/// first). A root is an agent, or a task whose agent isn't listed. A root
/// that runs is Running; one that ended goes to Failed or Done with what
/// ended with it, and what it left running is listed on its own, marked with
/// the agent it comes from.
fn task_groups(tasks: &[TaskInfo]) -> (Vec<Group>, Vec<Group>, Vec<Group>) {
    let listed = |t: &TaskInfo| {
        t.parent
            .as_ref()
            .is_some_and(|p| tasks.iter().any(|o| o.id == p.id))
    };
    let mut running = Vec::new();
    let mut failed = Vec::new();
    let mut done = Vec::new();
    for (i, t) in tasks.iter().enumerate().filter(|(_, t)| !listed(t)) {
        let group = group_of(tasks, i, None, &mut running);
        if t.running {
            running.push(group);
        } else if std::iter::once(group.root)
            .chain(group.children.iter().map(|&(i, _)| i))
            .any(|i| tasks[i].failed())
        {
            failed.push(group);
        } else {
            done.push(group);
        }
    }
    let ended = |g: &Group| {
        let t = &tasks[g.root];
        t.ended_ms.max(t.started_ms)
    };
    failed.sort_by_key(|g| std::cmp::Reverse(ended(g)));
    done.sort_by_key(|g| std::cmp::Reverse(ended(g)));
    (running, failed, done)
}

fn grouped_task_count(groups: &[Group]) -> usize {
    groups.iter().map(|g| 1 + g.children.len()).sum()
}

/// The name of the agent a row comes from, when it is listed on its own
/// because that agent ended: the first line of its title.
fn from_title<'a>(tasks: &'a [TaskInfo], g: &Group) -> Option<&'a str> {
    let agent = &tasks[g.from?];
    let title = if agent.title.is_empty() {
        agent.kind.label()
    } else {
        agent.title.lines().next().unwrap_or("")
    };
    Some(title)
}

/// One status indicator: the kind icon tinted by outcome, or a spinner while
/// the task runs.
fn task_icon(t: &TaskInfo, p: &Palette) -> AnyElement {
    let mark = if t.running {
        return crate::sidebar::working_mark(p);
    } else {
        let icon = match t.kind {
            TaskKind::Shell => Lucide::Terminal,
            TaskKind::Agent => Lucide::Sparkles,
            TaskKind::Workflow => Lucide::GitBranch,
        };
        let color = if t.failed() {
            p.danger
        } else if t.stopped() {
            p.faint
        } else {
            p.success
        };
        Icon::new(icon).small().text_color(color).into_any_element()
    };
    h_flex()
        .size(px(14.))
        .flex_none()
        .justify_center()
        .child(mark)
        .into_any_element()
}

/// Whether a task can be stopped individually. Interim guard until #373's
/// `TaskInfo::can_stop()` lands: Codex subagents (`codex:agent:`) are
/// observable without an individual stop RPC, while Codex background
/// terminals and other tasks support Stop.
pub(super) fn can_stop(t: &TaskInfo) -> bool {
    t.running && !t.id.starts_with("codex:agent:")
}

impl Activity {
    pub(super) fn selected(&self, id: &str) -> bool {
        self.open && self.open_tasks.contains(id)
    }
    pub(super) fn show_arrow(&self, at_bottom: bool) -> bool {
        !self.open && !at_bottom
    }
    fn label(&self) -> Option<String> {
        let mut counts = [0usize; 3];
        for t in self.tasks.iter().filter(|t| t.running) {
            counts[match t.kind {
                TaskKind::Shell => 0,
                TaskKind::Agent => 1,
                TaskKind::Workflow => 2,
            }] += 1;
        }
        let parts = counts
            .into_iter()
            .zip(["shell", "agent", "workflow"])
            .filter(|(n, _)| *n > 0)
            .map(|(n, name)| format!("{n} {name}{}", if n == 1 { "" } else { "s" }))
            .collect::<Vec<_>>();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

impl AgentexApp {
    pub(super) fn render_activity(
        &self,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let label = self.activity.label();
        if label.is_none() && !self.activity.open {
            return None;
        }
        let p = style::palette(cx);
        let height = (window.viewport_size().height * 0.48).clamp(px(120.), px(400.));
        let pop_w = (width - 64.).clamp(180., 480.).min((width - 16.).max(160.));
        let active = label.is_some();
        let trigger = Button::new("activity-badge")
            .ghost()
            .small()
            .max_w_full()
            .tab_stop(active)
            .when(active, |b| b.child(sidebar::working_mark(&p)))
            .when_some(label, |b, text| {
                b.child(
                    div()
                        .debug_selector(|| "badge".into())
                        .min_w_0()
                        .text_xs()
                        .text_color(p.muted)
                        .truncate()
                        .child(text),
                )
            })
            .when(!active, |b| {
                b.p_0()
                    .min_w_0()
                    .min_h_0()
                    .size(px(0.))
                    .overflow_hidden()
                    .invisible()
            });
        let popover = Popover::new("background-activity")
            .anchor(Anchor::BottomLeft)
            .open(self.activity.open)
            .p_0()
            .bg(p.overlay)
            .overflow_hidden()
            .w(px(pop_w))
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                if *open {
                    this.show_activity(None, cx);
                } else {
                    this.close_activity(cx);
                }
            }))
            .trigger(trigger)
            .when(self.activity.open, |pop| {
                pop.child(self.render_tasks(height, &p, cx))
            });
        // Keep an anchor for completed detail without reserving a badge row.
        Some(
            h_flex()
                .flex_none()
                .w_full()
                .when(!active, |row| row.absolute().top_0().left_0().h_0())
                .child(popover)
                .into_any_element(),
        )
    }

    pub(super) fn watch_activity(&mut self, cx: &mut Context<Self>) {
        self.activity = Activity::default();
        let mut changes = self.conv().session.tasks_changes();
        self.refresh_tasks(cx);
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
        self.activity.open = true;
        self.activity.open_tasks.clear();
        if let Some(t) = &target {
            self.activity.open_tasks.insert(t.id.clone());
        }
        self.activity.target = target;
        cx.notify();
        let mut output = self.conv().session.tasks_output_changes();
        self.refresh_task_models();
        self.refresh_task_outputs_quiet();
        self.tick_tasks(cx);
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

    /// Reads the task list, and the output of the open tasks; redraws only
    /// if something is different.
    fn refresh_tasks(&mut self, cx: &mut Context<Self>) {
        let tasks = self.conv().session.tasks();
        let changed = tasks != self.activity.tasks;
        if self.activity.open {
            self.name_task_models(&tasks);
        }
        self.activity.tasks = tasks;
        self.tick_tasks(cx);
        if self.refresh_task_outputs_quiet() || changed {
            cx.notify();
        }
    }

    /// Works out how the models of the list's tasks are named, again from
    /// scratch: the provider or the catalog they are named with may have
    /// changed since the list was read.
    fn refresh_task_models(&mut self) {
        let tasks = std::mem::take(&mut self.activity.tasks);
        if self.activity.open {
            self.name_task_models(&tasks);
        }
        self.activity.tasks = tasks;
    }

    /// Works out how the models the list shows are named. Done with the list,
    /// not while a row is drawn: naming one may read a catalog.
    fn name_task_models(&mut self, tasks: &[TaskInfo]) {
        let mut names = std::collections::HashMap::new();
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

    /// Reads the output of the open tasks; whether any changed.
    fn refresh_task_outputs_quiet(&mut self) -> bool {
        let outputs: std::collections::HashMap<String, String> = self
            .activity
            .open_tasks
            .iter()
            .filter_map(|id| Some((id.clone(), self.conv().session.task_output(id)?)))
            .collect();
        let changed = outputs != self.activity.task_outputs;
        self.activity.task_outputs = outputs;
        changed
    }

    /// While a task runs and the popover shows, repaints each second so its
    /// time moves; stops when none does.
    fn tick_tasks(&mut self, cx: &mut Context<Self>) {
        let shows = self.activity.open;
        let running = self.activity.tasks.iter().any(|t| t.running);
        if !(shows && running) {
            self.activity._tick = None;
            return;
        }
        if self.activity._tick.is_some() {
            return;
        }
        self.activity._tick = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let go = this.update(cx, |this, cx| {
                    // A provider or model catalog change renames what a row
                    // shows, without the list itself changing.
                    this.refresh_task_models();
                    let go = this.activity.tasks.iter().any(|t| t.running);
                    if go {
                        cx.notify();
                    }
                    go
                });
                if !go.unwrap_or(false) {
                    break;
                }
            }
        }));
    }

    pub(super) fn close_activity(&mut self, cx: &mut Context<Self>) {
        self.activity.open = false;
        self.activity.target = None;
        self.activity.older_tasks = false;
        self.activity.open_tasks.clear();
        self.activity.task_outputs.clear();
        self.activity._output = None;
        self.activity._tick = None;
        cx.notify();
    }
    fn render_tasks(
        &self,
        height: Pixels,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tasks = &self.activity.tasks;

        if let Some(target) = &self.activity.target {
            let t = tasks.iter().find(|t| t.id == target.id).unwrap_or(target);
            return div()
                .id("task-detail")
                .debug_selector(|| "activity-detail".into())
                .max_h(height)
                .overflow_y_scroll()
                .p_2()
                .text_sm()
                .child(self.task_row(t, 0, 0, None, p, cx))
                .into_any_element();
        }
        let (running, failed, done) = task_groups(tasks);
        let hidden = done.len().saturating_sub(DONE_SHOWN);
        let shown_done = if self.activity.older_tasks {
            done.len()
        } else {
            done.len().min(DONE_SHOWN)
        };
        let header = |label: &str, n: usize| {
            h_flex()
                .h(px(28.))
                .px_2()
                .gap_1p5()
                .text_xs()
                .text_color(p.faint)
                .child(label.to_string())
                .child(n.to_string())
        };
        let mut list = v_flex().p_2().gap_0p5().text_sm();
        if tasks.is_empty() {
            list = list.child(
                div()
                    .px_2()
                    .py_2()
                    .text_xs()
                    .text_color(p.faint)
                    .child("No background activity"),
            );
        }
        let mut row_ix = 0;
        let mut sections = 0;
        if !running.is_empty() {
            list = list.child(header("Running", grouped_task_count(&running)));
            sections += 1;
            for g in &running {
                list = list.child(self.task_row(
                    &tasks[g.root],
                    0,
                    row_ix,
                    from_title(tasks, g),
                    p,
                    cx,
                ));
                row_ix += 1;
                for &(i, depth) in &g.children {
                    list = list.child(self.task_row(&tasks[i], depth, row_ix, None, p, cx));
                    row_ix += 1;
                }
            }
        }
        if !failed.is_empty() {
            list = list.child(
                header("Failed", grouped_task_count(&failed)).when(sections > 0, |h| h.mt_2()),
            );
            sections += 1;
            for g in &failed {
                list = list.child(self.task_row(&tasks[g.root], 0, row_ix, None, p, cx));
                row_ix += 1;
                for &(i, depth) in &g.children {
                    list = list.child(self.task_row(&tasks[i], depth, row_ix, None, p, cx));
                    row_ix += 1;
                }
            }
        }
        if !done.is_empty() {
            let shown = &done[..shown_done];
            list = list
                .child(header("Done", grouped_task_count(shown)).when(sections > 0, |h| h.mt_2()));
            for g in shown {
                list = list.child(self.task_row(&tasks[g.root], 0, row_ix, None, p, cx));
                row_ix += 1;
                for &(i, depth) in &g.children {
                    list = list.child(self.task_row(&tasks[i], depth, row_ix, None, p, cx));
                    row_ix += 1;
                }
            }
            if hidden > 0 {
                let label = if self.activity.older_tasks {
                    "Hide older".to_string()
                } else {
                    format!("Show {hidden} older")
                };
                list = list.child(
                    h_flex()
                        .id("older-tasks")
                        .focusable()
                        .tab_stop(true)
                        .h(px(28.))
                        .px_2()
                        .gap_1p5()
                        .rounded_lg()
                        .cursor_pointer()
                        .text_xs()
                        .text_color(p.faint)
                        .hover(|r| r.bg(p.hover).text_color(p.muted))
                        .child(
                            Icon::new(if self.activity.older_tasks {
                                IconName::ChevronDown
                            } else {
                                IconName::ChevronRight
                            })
                            .small(),
                        )
                        .child(label)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.activity.older_tasks = !this.activity.older_tasks;
                            cx.notify();
                        })),
                );
            }
        }
        div()
            .id("tasks")
            .debug_selector(|| "activity-list".into())
            .max_h(height)
            .overflow_y_scroll()
            .child(list)
            .into_any_element()
    }

    /// One task: its status/kind icon and title, a line saying what it is, and
    /// how long it ran; a running one has a Stop. `depth` 1 sits under the
    /// agent above it.
    fn task_row(
        &self,
        t: &TaskInfo,
        depth: usize,
        ix: usize,
        from: Option<&str>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mono = cx.theme().mono_font_family.clone();
        let open = self.activity.open_tasks.contains(&t.id);
        let (id, stop_id) = (t.id.clone(), t.id.clone());

        // The line under the title: a shell's command, an agent's type and
        // model, and where a row listed on its own comes from.
        let detail: Option<(String, bool)> = match t.kind {
            TaskKind::Shell => {
                let mut bits = Vec::new();
                if let Some(from) = from {
                    bits.push(format!("from {from}"));
                }
                if !t.command.is_empty() {
                    bits.push(t.command.clone());
                }
                // Monospace reads as a command only when it is one.
                (!bits.is_empty()).then(|| (bits.join(" · "), from.is_none()))
            }
            TaskKind::Agent => {
                let mut bits = Vec::new();
                if let Some(from) = from {
                    bits.push(format!("from {from}"));
                }
                if !t.agent_type.is_empty() {
                    bits.push(t.agent_type.clone());
                }
                if !t.model.is_empty() {
                    bits.push(
                        self.activity
                            .task_models
                            .get(&t.model)
                            .cloned()
                            .unwrap_or_else(|| format_model_id(&t.model)),
                    );
                }
                (!bits.is_empty()).then(|| (bits.join(" · "), false))
            }
            TaskKind::Workflow => Some(("Workflow".into(), false)),
        };
        let (label, tone) = if t.running {
            (task_time(t), p.faint)
        } else if t.failed() {
            let what = if t.status.starts_with("exit") {
                t.status.clone()
            } else {
                "Failed".into()
            };
            (format!("{what} · {}", task_time(t)), p.danger)
        } else if t.stopped() {
            (format!("Stopped · {}", task_time(t)), p.faint)
        } else {
            (task_time(t), p.faint)
        };
        let shell_title = t.kind == TaskKind::Shell && t.command.is_empty();
        let title = if t.title.is_empty() {
            t.kind.label().to_string()
        } else {
            t.title.lines().next().unwrap_or("").to_string()
        };
        let row = h_flex()
            .id(("task", ix))
            .focusable()
            .tab_stop(true)
            .focus_visible(|r| r.bg(p.hover))
            .h(px(48.))
            .py_2()
            .pl(px(8. + 18. * depth as f32))
            .pr_1()
            .gap_2()
            .rounded_lg()
            .cursor_pointer()
            .hover(|r| r.bg(p.hover))
            .when(open, |r| r.bg(p.hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.activity.open_tasks.remove(&id) {
                    this.activity.open_tasks.insert(id.clone());
                    this.activity.task_outputs.extend(
                        this.conv()
                            .session
                            .task_output(&id)
                            .map(|out| (id.clone(), out)),
                    );
                } else {
                    this.activity.task_outputs.remove(&id);
                }
                cx.notify();
            }))
            .child(task_icon(t, p))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .when(shell_title, |d| d.font_family(mono.clone()).text_xs())
                            .when(!t.running, |d| d.text_color(p.muted))
                            .child(title),
                    )
                    .when_some(detail, |col, (text, code)| {
                        col.child(
                            div()
                                .truncate()
                                .text_xs()
                                .text_color(p.faint)
                                .when(code, |d| d.font_family(mono.clone()))
                                .child(text),
                        )
                    }),
            )
            .child(div().flex_none().text_xs().text_color(tone).child(label))
            .when(can_stop(t), |row| {
                row.child(
                    Button::new(("stop-task", ix))
                        .ghost()
                        .xsmall()
                        .child(div().size(px(10.)).rounded(px(2.)).bg(p.muted))
                        .tooltip("Stop")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.conv().session.stop_task(&stop_id);
                            this.refresh_tasks(cx);
                        })),
                )
            });
        v_flex()
            .gap_1()
            .child(row)
            .when(open, |col| {
                let out = self.activity.task_outputs.get(&t.id);
                let text = match out {
                    Some(out) if !out.trim().is_empty() => transcript::last_lines(out, 40),
                    // Nothing yet is only true while it runs.
                    _ if t.running => "Waiting for output…".to_string(),
                    _ => "No output".to_string(),
                };
                let empty = out.is_none_or(|o| o.trim().is_empty());
                col.child(
                    div().pl(px(8. + 18. * (depth + 1) as f32)).child(
                        div()
                            .id(("task-output", ix))
                            .max_h(px(320.))
                            .overflow_y_scroll()
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .bg(p.sunken)
                            .text_xs()
                            .font_family(mono)
                            .text_color(if empty { p.faint } else { p.muted })
                            .child(text),
                    ),
                )
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{Activity, can_stop, task_groups};
    use agentex_core::tasks::{TaskInfo, TaskKind, TaskParent};

    #[test]
    fn badge_label_counts_running_tasks_by_kind() {
        let mut activity = Activity::default();
        assert_eq!(activity.label(), None);

        activity.tasks = vec![task("done", TaskKind::Shell, false, None)];
        assert_eq!(activity.label(), None);

        activity.tasks.push(task("s1", TaskKind::Shell, true, None));
        assert_eq!(activity.label().as_deref(), Some("1 shell"));

        activity.tasks.push(task("s2", TaskKind::Shell, true, None));
        activity.tasks.push(task("a1", TaskKind::Agent, true, None));
        activity
            .tasks
            .push(task("w1", TaskKind::Workflow, true, None));
        activity
            .tasks
            .push(task("w2", TaskKind::Workflow, true, None));
        assert_eq!(
            activity.label().as_deref(),
            Some("2 shells · 1 agent · 2 workflows")
        );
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

    #[test]
    fn show_arrow_suppresses_when_popover_open_and_restores_on_close() {
        let mut activity = Activity::default();
        assert!(activity.show_arrow(false));
        assert!(!activity.show_arrow(true));

        activity.open = true;
        assert!(!activity.show_arrow(false));
        assert!(!activity.show_arrow(true));

        activity.open = false;
        assert!(activity.show_arrow(false));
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

    /// The rows a group draws: its root and its children, by index.
    fn rows(gs: &[super::Group]) -> Vec<(usize, Vec<usize>)> {
        gs.iter()
            .map(|g| (g.root, g.children.iter().map(|&(i, _)| i).collect()))
            .collect()
    }

    #[test]
    fn groups_put_running_first_and_children_under_their_agent() {
        let mut old = task("old", TaskKind::Agent, false, None);
        old.ended_ms = 3000;
        let tasks = vec![
            task("done-shell", TaskKind::Shell, false, None),
            old,
            task("ag", TaskKind::Agent, true, None),
            task("sh", TaskKind::Shell, true, Some("ag")),
            // The agent ended, its shell goes on.
            task("fin", TaskKind::Agent, false, None),
            task("fin-sh", TaskKind::Shell, true, Some("fin")),
            task("orphan", TaskKind::Shell, false, Some("gone")),
        ];
        let (running, failed, done) = task_groups(&tasks);
        assert_eq!(rows(&running), [(2, vec![3]), (5, vec![])]);
        assert!(failed.is_empty());
        // Newest end first; the ended agent is Done with its real status,
        // and the shell it left running is Running on its own.
        assert_eq!(
            rows(&done),
            [(1, vec![]), (0, vec![]), (4, vec![]), (6, vec![])]
        );
        assert_eq!(running[1].from, Some(4));
        assert_eq!(running[0].from, None);
        // The rows a header counts are the rows it draws.
        assert_eq!(super::grouped_task_count(&running), 3);
        assert_eq!(super::grouped_task_count(&done), 4);
    }

    #[test]
    fn an_agents_own_running_work_stays_under_it_with_its_depth() {
        let tasks = vec![
            task("ag", TaskKind::Agent, true, None),
            task("sh", TaskKind::Shell, true, Some("ag")),
            task("inner", TaskKind::Shell, true, Some("sh")),
            task("done", TaskKind::Shell, false, Some("ag")),
        ];
        let (running, failed, done) = task_groups(&tasks);
        assert!(failed.is_empty() && done.is_empty());
        // A shell of a shell sits one deeper, and the ended one stays under
        // the agent that started it.
        assert_eq!(rows(&running), [(0, vec![1, 2, 3])]);
        assert_eq!(running[0].children, [(1, 1), (2, 2), (3, 1)]);
    }

    #[test]
    fn a_running_shell_of_an_ended_agent_is_listed_on_its_own() {
        let mut agent = task("ag", TaskKind::Agent, false, None);
        agent.title = "Look at the logs".into();
        let tasks = vec![
            agent,
            task("sh", TaskKind::Shell, true, Some("ag")),
            task("other", TaskKind::Shell, true, Some("ag")),
        ];
        let (running, failed, done) = task_groups(&tasks);
        assert!(failed.is_empty());
        // Both go on their own: neither is under an agent that runs.
        assert_eq!(rows(&running), [(1, vec![]), (2, vec![])]);
        assert_eq!(
            super::from_title(&tasks, &running[0]),
            Some("Look at the logs")
        );
        assert_eq!(running[1].from, Some(0));
        // The agent itself is done, not running with work it left behind.
        assert_eq!(rows(&done), [(0, vec![])]);
    }

    #[test]
    fn failed_groups_are_separate_from_done() {
        let mut failed = task("failed", TaskKind::Shell, false, None);
        failed.status = "exit 1".into();
        let mut failed_agent = task("agent", TaskKind::Agent, false, None);
        failed_agent.ended_ms = 4000;
        let mut failed_child = task("child", TaskKind::Shell, false, Some("agent"));
        failed_child.status = "exit 2".into();
        let tasks = vec![
            task("done", TaskKind::Workflow, false, None),
            failed,
            failed_agent,
            failed_child,
        ];
        let (running, failed, done) = task_groups(&tasks);
        assert!(running.is_empty());
        assert_eq!(failed.iter().map(|g| g.root).collect::<Vec<_>>(), [2, 1]);
        assert_eq!(failed[0].children, [(3, 1)]);
        assert_eq!(done.iter().map(|g| g.root).collect::<Vec<_>>(), [0]);
        assert_eq!(super::grouped_task_count(&failed), 3);
        assert_eq!(super::grouped_task_count(&done), 1);
    }
}
