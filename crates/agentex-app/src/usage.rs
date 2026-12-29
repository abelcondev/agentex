//! How much of each connected subscription (Claude Code, Codex, Antigravity)
//! is used, from [`agentex_core::usage`]: a row at the sidebar's foot with
//! the most constrained window of each, and a popover with every window.
//!
//! Read when the app starts, when the view opens, when a turn ends and every
//! few minutes while the window is active; running sessions also report
//! changes to the shared [`Board`]. One read at a time per subscription, on
//! the app's runtime. The open popover updates reset countdowns on each tick.

use std::sync::Arc;
use std::time::{Duration, Instant};

use agentex_core::config::ApiKind;
use agentex_core::usage::{
    self as core, Board, Headline, Level, ReadResult, Span, State, Subscription, Window as Limit,
    local_time,
};
use futures::future::BoxFuture;

use super::*;

use crate::style::{Palette, TypeExt};

/// How often what is shown is checked, while the window is active.
const TICK: Duration = Duration::from_secs(60);
/// How old it gets before the tick reads it again.
const MAX_AGE: Duration = Duration::from_secs(5 * 60);
/// A turn's end, or a window that started over, doesn't read it again sooner.
const SOON: Duration = Duration::from_secs(60);
/// Nor does opening the view.
const JUST_READ: Duration = Duration::from_secs(10);

/// The engines, in the order they are shown.
const ENGINES: [ApiKind; 3] = [ApiKind::ClaudeCode, ApiKind::Codex, ApiKind::Antigravity];

type Reader = Arc<dyn Fn(Subscription) -> BoxFuture<'static, ReadResult> + Send + Sync>;

/// The last read of a subscription.
struct Read {
    of: Subscription,
    started: Instant,
    running: bool,
    /// When the last turn that this read may have missed ended; another is
    /// on its way.
    missed: Option<Instant>,
}

pub(crate) struct Usage {
    open: bool,
    /// Shared with every agent.
    pub(crate) board: Board,
    /// The ones the config has, connected or not.
    subscriptions: Vec<Subscription>,
    reads: Vec<Read>,
    /// Runs the CLI; tests give their own, and none run without it.
    reader: Option<Reader>,
}

impl Default for Usage {
    fn default() -> Self {
        let reader: Option<Reader> = if cfg!(test) {
            None
        } else {
            Some(Arc::new(|sub| Box::pin(core::read(sub))))
        };
        Self {
            open: false,
            board: Board::default(),
            subscriptions: Vec::new(),
            reads: Vec::new(),
            reader,
        }
    }
}

/// The subscriptions `config`'s providers run on, each once.
fn subscriptions(config: &Config) -> Vec<Subscription> {
    let mut found: Vec<Subscription> = Vec::new();
    for api in ENGINES {
        for p in config.providers.values().filter(|p| p.api == api) {
            if let Some(sub) = Subscription::of(p).filter(|s| !found.contains(s)) {
                found.push(sub);
            }
        }
    }
    found
}

impl Usage {
    /// Reads with `reader` instead of a real CLI.
    #[cfg(test)]
    pub(crate) fn read_with(
        &mut self,
        reader: impl Fn(Subscription) -> BoxFuture<'static, ReadResult> + Send + Sync + 'static,
    ) {
        self.reader = Some(Arc::new(reader));
    }

    /// As if the last reads were long ago.
    #[cfg(test)]
    pub(crate) fn forget_reads(&mut self) {
        self.reads.clear();
    }

    pub(crate) fn busy(&self) -> bool {
        self.reads.iter().any(|r| r.running)
    }

    /// Takes the turn to read `sub`: not while it is being read, nor if the
    /// last read started less than `min_age` ago.
    fn start(&mut self, sub: &Subscription, min_age: Duration, now: Instant) -> bool {
        let read = Read {
            of: sub.clone(),
            started: now,
            running: true,
            missed: None,
        };
        match self.reads.iter_mut().find(|r| r.of == *sub) {
            Some(r) if r.running || now.duration_since(r.started) < min_age => return false,
            Some(r) => {
                let missed = r.missed;
                *r = Read { missed, ..read };
            }
            None => self.reads.push(read),
        }
        true
    }

    /// What is known of the connected ones.
    fn connected(&self) -> Vec<(Subscription, State)> {
        self.subscriptions
            .iter()
            .filter_map(|s| Some((s.clone(), self.board.get(s)?)))
            .collect()
    }
}

/// A limit's status colour; none while it is fine.
fn level_color(level: Level, p: &Palette) -> Option<Hsla> {
    match level {
        Level::Fine => None,
        Level::Near => Some(p.ember),
        Level::Reached => Some(p.danger),
    }
}

/// What the row says of one: its figure, or a dash when it has none.
fn figure(headline: Option<Headline>) -> String {
    headline.map_or("–".into(), |h| format!("{}%", h.percent))
}

/// When a window starts over, or that it did since it was read.
fn reset_line(w: &Limit, now: u64) -> Option<String> {
    let at = local_time(w.resets_at?);
    Some(if w.passed(now) {
        format!("Started over {at}, not read since")
    } else {
        format!("Resets {at}")
    })
}

/// How fresh a subscription's figures are.
fn read_line(state: &State) -> String {
    let read = (!state.windows.is_empty()).then(|| local_time(state.read_at));
    match (&state.error, read) {
        (None, Some(at)) => format!("Read {at}"),
        (None, None) => "Not read yet".into(),
        (Some(e), Some(at)) => format!("Out of date, last read {at}: {}", one_line(e)),
        (Some(e), None) => format!("Could not be read: {}", one_line(e)),
    }
}

fn one_line(error: &str) -> String {
    crate::project_activity::short(error, 160)
}

/// The windows by the models they count, those for all first; the 5-hour
/// one before the weekly one in each.
fn by_scope(windows: &[Limit]) -> Vec<(Option<&str>, Vec<&Limit>)> {
    let mut groups: Vec<(Option<&str>, Vec<&Limit>)> = Vec::new();
    for w in windows {
        let scope = w.scope.as_deref();
        match groups.iter_mut().find(|(s, _)| *s == scope) {
            Some((_, group)) => group.push(w),
            None => groups.push((scope, vec![w])),
        }
    }
    groups.sort_by_key(|(scope, _)| scope.is_some());
    for (_, group) in &mut groups {
        group.sort_by_key(|w| match w.span {
            Span::FiveHour => 0,
            Span::Weekly => 1,
            Span::Other(_) => 2,
        });
    }
    groups
}

/// "Weekly" from "weekly".
fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

impl AgentexApp {
    /// Reads the usage now and keeps it fresh from then on.
    pub(crate) fn watch_usage(&mut self, cx: &mut Context<Self>) {
        let mut changes = self.usage.board.changes();
        cx.spawn(async move |this, cx| {
            while changes.changed().await.is_ok() {
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();
        self.refresh_usage(None, Duration::ZERO, cx);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                if this.update(cx, |this, cx| this.usage_tick(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn usage_tick(&mut self, cx: &mut Context<Self>) {
        if !self.notifications.window_active() {
            return;
        }
        if self.usage.open {
            cx.notify();
        }
        let now = core::now();
        for (sub, state) in self.usage.connected() {
            if state.windows.iter().any(|w| w.passed(now)) {
                self.refresh_usage(Some(&sub), SOON, cx);
                // Shown as out of date until it is read.
                cx.notify();
            }
        }
        self.refresh_usage(None, MAX_AGE, cx);
    }

    /// The turn of a chat on `provider` ended: it used some. Read now, or as
    /// soon as the last read is old enough.
    pub(crate) fn usage_after_turn(&mut self, provider: &ProviderConfig, cx: &mut Context<Self>) {
        let Some(sub) = Subscription::of(provider) else {
            return;
        };
        let ended = Instant::now();
        self.refresh_usage(Some(&sub), SOON, cx);
        let Some(read) = self.usage.reads.iter_mut().find(|r| r.of == sub) else {
            return;
        };
        if read.started >= ended || read.missed.replace(ended).is_some() {
            return;
        }
        let wait = SOON.saturating_sub(ended.duration_since(read.started));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                let mut reads = this.usage.reads.iter_mut();
                if let Some(ended) = reads.find(|r| r.of == sub).and_then(|r| r.missed.take()) {
                    // Unless one started since the turn ended.
                    this.refresh_usage(Some(&sub), ended.elapsed(), cx);
                }
            });
        })
        .detach();
    }

    /// Settings checked whether engine `api` is signed in: when that isn't
    /// what the row shows, it is read now.
    pub(crate) fn usage_login_checked(
        &mut self,
        api: ApiKind,
        signed_in: bool,
        cx: &mut Context<Self>,
    ) {
        for sub in self.usage.subscriptions.clone() {
            if sub.api == api && self.usage.board.get(&sub).is_some() != signed_in {
                self.refresh_usage(Some(&sub), Duration::ZERO, cx);
            }
        }
    }

    /// Reads `only` one subscription, or all the config has, unless their
    /// last read is younger than `min_age` or still runs.
    pub(crate) fn refresh_usage(
        &mut self,
        only: Option<&Subscription>,
        min_age: Duration,
        cx: &mut Context<Self>,
    ) {
        let Some(reader) = self.usage.reader.clone() else {
            return;
        };
        // Settings may have changed the executables.
        let config = Config::load().unwrap_or_else(|_| self.config.clone());
        self.usage.subscriptions = subscriptions(&config);
        for sub in self.usage.subscriptions.clone() {
            if only.is_some_and(|o| *o != sub) || !self.usage.start(&sub, min_age, Instant::now()) {
                continue;
            }
            let job = self.rt.spawn(reader(sub.clone()));
            cx.spawn(async move |this, cx| {
                let result = job.await.unwrap_or_else(|e| Err(e.to_string()));
                let _ = this.update(cx, |this, cx| {
                    if let Some(r) = this.usage.reads.iter_mut().find(|r| r.of == sub) {
                        r.running = false;
                    }
                    this.usage.board.finish_read(&sub, result, core::now());
                    if this.usage.open && this.usage.connected().is_empty() {
                        this.usage.open = false;
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// The sidebar's usage row: each connected subscription's mark and the
    /// percentage used of its most constrained window. A click opens the
    /// Usage view. None when nothing is connected.
    pub(crate) fn render_usage_row(
        &self,
        p: &Palette,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Popover> {
        let connected = self.usage.connected();
        if connected.is_empty() {
            return None;
        }
        let now = core::now();
        let entries = connected.iter().map(|(sub, state)| {
            let headline = state.headline(now);
            let stale = headline.is_none_or(|h| h.out_of_date);
            let dot = headline.and_then(|h| level_color(h.level, p));

            h_flex()
                .flex_none()
                .gap(px(5.))
                .child(
                    div()
                        .relative()
                        .child(sidebar::provider_badge(sub.name(), px(16.), p, "usage-row"))
                        .when_some(dot, |d, color| {
                            d.child(
                                div()
                                    .absolute()
                                    .top(px(-2.))
                                    .right(px(-2.))
                                    .size(px(6.))
                                    .rounded_full()
                                    .bg(color),
                            )
                        }),
                )
                .child(
                    div()
                        .type_style(style::CAPTION)
                        .text_color(if stale { p.faint } else { p.ink_2 })
                        .child(figure(headline)),
                )
                // Out of date: a fixed mark, not only a fainter figure.
                .when(headline.is_some() && stale, |d| {
                    d.child(
                        Icon::new(crate::icons::Lucide::CircleAlert)
                            .size(px(11.))
                            .text_color(p.faint),
                    )
                })
        });
        let trigger = Button::new("usage")
            .ghost()
            .w_full()
            .h_auto()
            .px_1()
            .py_1()
            .child(
                h_flex()
                    .debug_selector(|| "usage-row".into())
                    .w_full()
                    .min_h(px(22.))
                    .gap_x_2()
                    .gap_y_1()
                    .flex_wrap()
                    .children(entries),
            );
        Some(
            Popover::new("usage-popover")
                .anchor(Anchor::BottomLeft)
                .open(self.usage.open)
                .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                    this.usage.open = *open;
                    if *open {
                        this.refresh_usage(None, JUST_READ, cx);
                    }
                    cx.notify();
                }))
                .trigger(trigger)
                .p_0()
                .bg(p.overlay)
                .when(self.usage.open, |pop| {
                    let viewport = window.viewport_size();
                    pop.child(
                        v_flex()
                            .debug_selector(|| "usage-view".into())
                            .w(px(360.).min((viewport.width - px(32.)).max(px(0.))))
                            .child(
                                h_flex()
                                    .px_3()
                                    .py_1()
                                    .justify_between()
                                    .child(
                                        div()
                                            .type_style(style::TITLE)
                                            .text_color(p.ink)
                                            .child("Usage"),
                                    )
                                    .child(
                                        div().debug_selector(|| "usage-refresh".into()).child(
                                            sidebar::icon_button(
                                                "usage-refresh",
                                                IconName::RefreshCw,
                                                "Refresh usage",
                                            )
                                            .disabled(self.usage.busy())
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.refresh_usage(None, Duration::ZERO, cx)
                                                }),
                                            ),
                                        ),
                                    ),
                            )
                            .child(
                                div()
                                    .id("usage-limits")
                                    .max_h((viewport.height - px(164.)).max(px(0.)))
                                    .overflow_y_scroll()
                                    .children(connected.iter().enumerate().map(
                                        |(index, (sub, state))| {
                                            self.render_subscription(sub, state, now, p)
                                                .id(("usage-provider", index))
                                        },
                                    )),
                            ),
                    )
                }),
        )
    }

    fn render_subscription(&self, sub: &Subscription, state: &State, now: u64, p: &Palette) -> Div {
        let twin = |s: &&Subscription| s.api == sub.api;
        let several = self.usage.subscriptions.iter().filter(twin).count() > 1;
        let name = match several {
            true => format!("{} ({})", sub.name(), sub.program),
            false => sub.name().to_string(),
        };

        let groups = by_scope(&state.windows).into_iter().enumerate().map(
            |(scope_index, (scope, group))| {
                v_flex()
                    .id(("scope", scope_index))
                    .gap_2()
                    .children(scope.map(|s| {
                        div()
                            .type_style(style::LABEL)
                            .text_color(p.muted)
                            .child(s.to_string())
                    }))
                    .children(
                        group
                            .into_iter()
                            .enumerate()
                            .map(|(index, w)| render_limit(w, state, now, p, index)),
                    )
            },
        );
        v_flex()
            .px_3()
            .py_2()
            .gap_2()
            .border_t_1()
            .border_color(p.hairline)
            .child(
                h_flex()
                    .gap_2()
                    .child(sidebar::provider_badge(
                        sub.name(),
                        px(18.),
                        p,
                        "usage-view",
                    ))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .type_style(style::LABEL)
                            .text_color(p.ink)
                            .child(name),
                    )
                    .when(state.error.is_none(), |d| {
                        d.child(
                            div()
                                .type_style(style::CAPTION)
                                .text_color(p.faint)
                                .child(read_line(state)),
                        )
                    }),
            )
            .when(state.error.is_some(), |d| {
                d.child(
                    div()
                        .type_style(style::CAPTION)
                        .text_color(p.ember)
                        .child(read_line(state)),
                )
            })
            .children(groups)
    }
}

fn brief_reset(at: u64, now: u64) -> String {
    let minutes = at.saturating_sub(now).div_ceil(60);
    match minutes {
        0 => "Reset · stale".into(),
        1..60 => format!("{minutes}m"),
        60..1440 => format!("{}h {}m", minutes / 60, minutes % 60),
        _ => format!("{}d {}h", minutes / 1440, minutes / 60 % 24),
    }
}

/// One window: its name and percentage used, a bar, and when it resets.
fn render_limit(w: &Limit, state: &State, now: u64, p: &Palette, index: usize) -> Div {
    let passed = w.passed(now);
    let stale = passed || state.error.is_some();
    let color = level_color(w.level(), p).filter(|_| !passed);
    v_flex()
        .gap_1()
        .child(
            h_flex()
                .type_style(style::UI)
                .child(
                    div()
                        .flex_1()
                        .text_color(p.ink_2)
                        .child(capitalized(w.span.label())),
                )
                .child(
                    div()
                        .text_color(if stale { p.faint } else { p.ink })
                        .child(format!("{}%", w.percent())),
                )
                .children(w.resets_at.map(|at| {
                    let exact = reset_line(w, now).unwrap();
                    div()
                        .id(("reset", index))
                        .ml_2()
                        .type_style(style::CAPTION)
                        .text_color(if passed { p.ember } else { p.muted })
                        .child(brief_reset(at, now))
                        .tooltip(move |window, cx| Tooltip::new(exact.clone()).build(window, cx))
                })),
        )
        .child(
            div()
                .h(px(3.))
                .w_full()
                .rounded_full()
                .overflow_hidden()
                .bg(p.selected)
                .child(
                    div()
                        .h_full()
                        .w(relative(w.used as f32 / 100.))
                        .rounded_full()
                        .bg(color.unwrap_or(if stale { p.faint } else { p.ink_2 })),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::{
        ApiKind, Config, Duration, Instant, Limit, MAX_AGE, ProviderConfig, SOON, Span, State,
        Subscription, Usage, by_scope, figure, local_time, read_line, reset_line, subscriptions,
    };

    const NOW: u64 = 1_800_000_000;

    fn sub(program: &str) -> Subscription {
        Subscription {
            api: ApiKind::Codex,
            program: program.into(),
        }
    }

    #[test]
    fn one_read_at_a_time_and_not_too_often() {
        let mut usage = Usage::default();
        assert!(usage.reader.is_none(), "tests must not run a real CLI");
        let (a, b) = (sub("a"), sub("b"));
        let t = Instant::now();
        assert!(usage.start(&a, MAX_AGE, t));
        // Running: not even when asked for at once; the other may.
        assert!(!usage.start(&a, Duration::ZERO, t + MAX_AGE));
        assert!(usage.start(&b, Duration::ZERO, t));
        usage.reads[0].running = false;
        assert!(!usage.start(&a, MAX_AGE, t + SOON));
        assert!(usage.start(&a, SOON, t + SOON));
    }

    #[test]
    fn each_subscription_is_read_once_in_a_fixed_order() {
        let mut config = Config::load().unwrap();
        let mut add = |name: &str, api, program: &str| {
            let p = ProviderConfig::new(name, api, program, "default");
            config.providers.insert(name.into(), p);
        };
        add("antigravity", ApiKind::Antigravity, "agy");
        add("codex", ApiKind::Codex, "codex");
        add("claude-code", ApiKind::ClaudeCode, "claude");
        add("again", ApiKind::ClaudeCode, "");
        add("work", ApiKind::ClaudeCode, "/work/claude");
        let programs: Vec<String> = subscriptions(&config)
            .into_iter()
            .map(|s| s.program)
            .collect();
        assert_eq!(programs, ["claude", "/work/claude", "codex", "agy"]);
    }

    #[test]
    fn reset_countdown_rounds_up_to_the_next_minute() {
        for (seconds, label) in [
            (0, "Reset · stale"),
            (1, "1m"),
            (3601, "1h 1m"),
            (90000, "1d 1h"),
        ] {
            assert_eq!(super::brief_reset(NOW + seconds, NOW), label);
        }
    }

    #[test]
    fn texts_say_used_and_how_fresh_it_is() {
        assert_eq!(figure(None), "–");
        let w = |scope, span, resets| Limit::new(scope, span, 40., resets);
        let soon = w(None, Span::FiveHour, Some(NOW + 60));
        let at = local_time(NOW + 60);
        assert_eq!(reset_line(&soon, NOW), Some(format!("Resets {at}")));
        let passed = reset_line(&soon, NOW + 60).unwrap();
        assert!(passed.starts_with("Started over"), "{passed}");
        assert_eq!(reset_line(&w(None, Span::Weekly, None), NOW), None);

        let mut state = State::default();
        assert_eq!(read_line(&state), "Not read yet");
        state.error = Some("no\nnetwork".into());
        assert_eq!(read_line(&state), "Could not be read: no network");
        state.windows = vec![soon];
        state.read_at = NOW;
        assert!(read_line(&state).starts_with("Out of date, last read "));
        state.error = None;
        assert_eq!(read_line(&state), format!("Read {}", local_time(NOW)));
    }

    #[test]
    fn windows_group_by_the_models_they_count() {
        let w = |scope, span| Limit::new(scope, span, 1., None);
        let (gemini, others) = (Some("Gemini Models"), Some("Claude and GPT models"));
        let windows = [
            w(gemini, Span::Weekly),
            w(gemini, Span::FiveHour),
            w(others, Span::Weekly),
            w(None, Span::Weekly),
        ];
        let groups: Vec<(Option<&str>, Vec<&str>)> = by_scope(&windows)
            .into_iter()
            .map(|(s, g)| (s, g.iter().map(|w| w.span.label()).collect()))
            .collect();
        assert_eq!(
            groups,
            [
                (None, vec!["weekly"]),
                (gemini, vec!["5-hour", "weekly"]),
                (others, vec!["weekly"]),
            ]
        );
    }
}
