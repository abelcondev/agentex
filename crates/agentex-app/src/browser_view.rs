//! The side pane's Browser tab: the page the open chat's agent has in ego
//! lite, live ([`watch`]). View only: the user acts in ego's own window.
//!
//! It watches only while the tab shows in the active window. The view is an
//! entity of its own, so a new frame draws it, and not the transcript nor
//! the sidebar.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use agentex_core::browser::{
    self,
    watch::{Cli, Page, Status, View, Watch},
};
use gpui_kit::component::{Icon, Sizable, button::Button, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use tokio::sync::Notify;

use crate::AgentexApp;
use crate::icons::Lucide;
use crate::side::SideTab;
use crate::style::{self, Palette, TypeExt};
use crate::transcript::Item;

/// The most pixels asked for, whatever the drawer's size.
const MAX_FRAME: Size<u32> = Size {
    width: 1600,
    height: 2000,
};
/// Frames are asked for in steps of this many pixels, so dragging the
/// drawer's edge doesn't ask at every move.
const SIZE_STEP: u32 = 64;
/// Narrower, the header's button is only its icon.
const LABEL_FROM: Pixels = px(320.);

/// The browser in the side pane.
pub(crate) struct Browser {
    /// The user's `ego-browser`, while the browser is on and ready.
    pub(crate) cli: Option<Cli>,
    pub(crate) view: Entity<BrowserView>,
    /// Whether the open chat's agent has a page open, for the rail.
    pub(crate) page_open: bool,
    /// Whether the open chat's agent ran it in this turn.
    pub(crate) used: bool,
    finding: Option<Task<()>>,
    looking: Option<Task<()>>,
    /// What [`Cli::find`] finds.
    #[cfg(test)]
    pub(crate) fake: Option<Cli>,
}

impl Browser {
    pub(crate) fn new(cx: &mut Context<AgentexApp>) -> Self {
        let view = cx.new(BrowserView::new);
        cx.subscribe(&view, |this, _, &PageOpen(open), cx| {
            // Newer than what a look on its way will say.
            this.side.browser.looking = None;
            this.set_page_open(open, cx);
        })
        .detach();
        Self {
            cli: None,
            view,
            page_open: false,
            used: false,
            finding: None,
            looking: None,
            #[cfg(test)]
            fake: None,
        }
    }
}

/// Whether `item`, a call that ended, may have opened or closed a page.
pub(crate) fn used_browser(item: &Item) -> bool {
    matches!(item, Item::Tool { name, summary, .. }
        if name == "bash" && summary.contains("ego-browser"))
}

impl AgentexApp {
    /// Looks for the user's browser again: it may have been installed, or
    /// turned on or off.
    pub(crate) fn find_browser(&mut self, cx: &mut Context<Self>) {
        #[cfg(test)]
        let fake = self.side.browser.fake.clone();
        let found = cx.background_spawn(async move {
            #[cfg(test)]
            return fake.or_else(Cli::find);
            #[cfg(not(test))]
            Cli::find()
        });
        self.side.browser.finding = Some(cx.spawn(async move |this, cx| {
            let found = found.await;
            let _ = this.update(cx, |this, cx| {
                if this.side.browser.cli != found {
                    this.side.browser.cli = found;
                    cx.notify();
                }
                this.look_for_page(cx);
            });
        }));
    }

    /// Reads whether the open chat's agent has a page open.
    pub(crate) fn look_for_page(&mut self, cx: &mut Context<Self>) {
        let Some(cli) = self.side.browser.cli.clone() else {
            self.side.browser.looking = None;
            return self.set_page_open(false, cx);
        };
        // The view says it as it changes.
        if self.side.browser.view.read(cx).tells() {
            return;
        }
        let chat = Chat::open_in(self);
        let looked = {
            let chat = chat.clone();
            cx.background_spawn(async move { cli.page_open(&chat.space()) })
        };
        self.side.browser.looking = Some(cx.spawn(async move |this, cx| {
            let open = looked.await;
            let _ = this.update(cx, |this, cx| {
                if Chat::open_in(this) == chat {
                    this.set_page_open(open, cx);
                }
            });
        }));
    }

    /// A turn of the open chat starts, whose agent is told its space's name
    /// again: its branch may have changed.
    pub(crate) fn check_browser_space(&mut self, cx: &mut Context<Self>) {
        self.side.browser.used = false;
        let view = self.side.browser.view.clone();
        view.update(cx, |view, cx| view.check_space(cx));
    }

    pub(crate) fn set_page_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.side.browser.page_open != open {
            self.side.browser.page_open = open;
            cx.notify();
        }
    }

    /// Starts and stops the live view: it runs only for the open chat,
    /// while its tab shows in the active window.
    pub(crate) fn sync_browser(&mut self, cx: &mut Context<Self>) {
        let shows = self.side.open && self.side.tab == SideTab::Browser && self.settings.is_none();
        let view = &self.side.browser.view;
        if !shows && view.read(cx).watch.is_none() {
            return;
        }
        let chat = Chat::open_in(self);
        let active = shows && self.notifications.window_active();
        let cli = self.side.browser.cli.clone().filter(|_| active);
        view.clone().update(cx, |view, cx| view.sync(chat, cli, cx));
    }

    pub(crate) fn render_browser(&self, p: &Palette) -> AnyElement {
        match self.side.browser.cli {
            Some(_) => self.side.browser.view.clone().into_any_element(),
            None => note(
                "The browser isn't ready",
                "Settings › Browser says what is missing, or turns it on.".into(),
                p,
            )
            .into_any_element(),
        }
    }
}

/// Whose browser it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Chat {
    session_id: String,
    cwd: PathBuf,
}

impl Chat {
    fn open_in(app: &AgentexApp) -> Self {
        let conv = app.conv();
        Self {
            session_id: conv.session_id.clone(),
            cwd: conv.cwd.clone(),
        }
    }

    /// Runs git.
    fn space(&self) -> String {
        browser::space_name(&self.cwd, &self.session_id)
    }
}

/// The agent opened its first page, or has none now.
pub(crate) struct PageOpen(bool);

struct Watching {
    watch: Watch,
    cli: Cli,
    /// The name of the space it watches, once known.
    space: Arc<OnceLock<String>>,
    /// Whether it said anything yet.
    told: bool,
    _frames: Task<()>,
}

pub(crate) struct BrowserView {
    chat: Option<Chat>,
    watch: Option<Watching>,
    status: Status,
    /// The page as last seen; it stays while nothing is watched.
    image: Option<Arc<RenderImage>>,
    /// The page the user picked, instead of the one the agent used last.
    pick: Option<String>,
    /// The most pixels a frame needs.
    size: Size<u32>,
    /// No room for the header's button's label.
    narrow: bool,
    /// ego lite, to open it.
    ego: Option<PathBuf>,
    #[cfg(test)]
    pub(crate) frames: usize,
}

impl EventEmitter<PageOpen> for BrowserView {}

impl BrowserView {
    fn new(cx: &mut Context<Self>) -> Self {
        // GPUI keeps an image's texture until told otherwise.
        cx.on_release(|this, cx| {
            if let Some(image) = this.image.take() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        Self {
            chat: None,
            watch: None,
            status: Status::Starting,
            image: None,
            pick: None,
            size: frame_size(size(px(420.), px(600.)), 2.),
            narrow: false,
            ego: None,
            #[cfg(test)]
            frames: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn seen(&self) -> (&Status, bool, bool) {
        (&self.status, self.image.is_some(), self.watch.is_some())
    }

    /// Shows `chat`, live through `cli`; without one, as last seen.
    fn sync(&mut self, chat: Chat, cli: Option<Cli>, cx: &mut Context<Self>) {
        if self.chat.as_ref() != Some(&chat) {
            self.watch = None;
            self.pick = None;
            self.status = Status::Starting;
            self.set_image(None, cx);
            self.chat = Some(chat);
            cx.notify();
        }
        if self.watch.as_ref().map(|w| &w.cli) == cli.as_ref() {
            return;
        }
        self.watch = None;
        if let Some(cli) = cli {
            self.start(cli, cx);
        }
        cx.notify();
    }

    fn start(&mut self, cli: Cli, cx: &mut Context<Self>) {
        let Some(chat) = self.chat.clone() else {
            return;
        };
        self.ego = browser::app();
        let news = Arc::new(Notify::new());
        let wake = news.clone();
        let space = Arc::new(OnceLock::new());
        let known = space.clone();
        let watch = Watch::start(
            cli.clone(),
            move || known.get_or_init(|| chat.space()).clone(),
            self.wanted(),
            move || wake.notify_one(),
        );
        let decoder = cx.svg_renderer();
        let frames = cx.spawn(async move |this, cx| {
            loop {
                // Frames that come while one is decoded are dropped but the
                // last.
                news.notified().await;
                let Ok(frame) = this.update(cx, |this, cx| this.take(cx)) else {
                    return;
                };
                let Some((page, jpeg)) = frame else {
                    continue;
                };
                let decoder = decoder.clone();
                let image = cx.background_spawn(async move {
                    Image::from_bytes(ImageFormat::Jpeg, jpeg).to_image_data(decoder)
                });
                // A broken frame is skipped: another follows.
                let Ok(image) = image.await else {
                    continue;
                };
                let shown = this.update(cx, |this, cx| {
                    if this.shown() == Some(page.as_str()) {
                        this.set_image(Some(image), cx);
                        cx.notify();
                    }
                });
                if shown.is_err() {
                    return;
                }
            }
        });
        self.watch = Some(Watching {
            watch,
            cli,
            space,
            told: false,
            _frames: frames,
        });
    }

    /// Whether a watch is running, and says when pages open and close.
    fn tells(&self) -> bool {
        self.watch.is_some() && !matches!(self.status, Status::Failed(_))
    }

    /// Watches the chat's space anew if it has another name now.
    fn check_space(&mut self, cx: &mut Context<Self>) {
        let (Some(watching), Some(chat)) = (&self.watch, self.chat.clone()) else {
            return;
        };
        let watched = watching.space.clone();
        let name = cx.background_spawn(async move { chat.space() });
        cx.spawn(async move |this, cx| {
            let name = name.await;
            let _ = this.update(cx, |this, cx| {
                let current = |w: &Watching| Arc::ptr_eq(&w.space, &watched);
                if this.watch.as_ref().is_some_and(current)
                    && watched.get().is_some_and(|old| *old != name)
                {
                    this.pick = None;
                    this.set_image(None, cx);
                    this.retry(cx);
                }
            });
        })
        .detach();
    }

    /// The watch's news: its status, and the newest frame with its page.
    fn take(&mut self, cx: &mut Context<Self>) -> Option<(String, Vec<u8>)> {
        let watching = self.watch.as_mut()?;
        let (status, frame) = (watching.watch.status(), watching.watch.take_frame());
        // While it starts, what was last seen stays.
        let news = status != Status::Starting;
        // The rail may have learned otherwise since the last watch.
        let first = news && !std::mem::replace(&mut watching.told, news);
        if first || news && status != self.status {
            match status {
                Status::Live { .. } | Status::UserControl => cx.emit(PageOpen(true)),
                Status::NoPage | Status::Closed | Status::EgoClosed => cx.emit(PageOpen(false)),
                Status::Starting | Status::Failed(_) => {}
            }
            let before = self.shown().map(String::from);
            self.status = status;
            if self.shown() != before.as_deref() {
                self.set_image(None, cx);
            }
            // The picked page was closed: follow the agent again.
            if let (Status::Live { pages, .. }, Some(pick)) = (&self.status, &self.pick)
                && !pages.iter().any(|p| p.id == *pick)
            {
                self.pick = None;
                self.ask();
            }
            cx.notify();
        }
        Some((self.shown()?.to_string(), frame?))
    }

    fn shown(&self) -> Option<&str> {
        match &self.status {
            Status::Live { shown, .. } => Some(shown),
            _ => None,
        }
    }

    fn set_image(&mut self, image: Option<Arc<RenderImage>>, cx: &mut Context<Self>) {
        #[cfg(test)]
        {
            self.frames += usize::from(image.is_some());
        }
        if let Some(old) = std::mem::replace(&mut self.image, image) {
            cx.drop_image(old, None);
        }
    }

    fn wanted(&self) -> View {
        View {
            pick: self.pick.clone(),
            width: self.size.width,
            height: self.size.height,
        }
    }

    fn ask(&self) {
        if let Some(w) = &self.watch {
            w.watch.set_view(self.wanted());
        }
    }

    pub(crate) fn pick(&mut self, page: Option<String>, cx: &mut Context<Self>) {
        self.pick = page;
        self.ask();
        cx.notify();
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        if let Some(w) = self.watch.take() {
            self.status = Status::Starting;
            self.start(w.cli, cx);
            cx.notify();
        }
    }

    /// The page's address and title, and the way to ego.
    fn header(&self, page: Option<&Page>, p: &Palette) -> Div {
        let title = page.map_or("", |page| page_title(page));
        h_flex()
            .flex_none()
            .gap_2()
            .px_3()
            .py_2()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .type_style(style::UI)
                            .text_color(p.ink)
                            .child(title.to_string()),
                    )
                    .child(
                        div()
                            .truncate()
                            .type_style(style::CAPTION)
                            .text_color(p.faint)
                            .child(page.map_or(String::new(), |page| page.url.clone())),
                    ),
            )
            .when(self.watch.is_none(), |d| {
                d.child(
                    div()
                        .flex_none()
                        .type_style(style::CAPTION)
                        .text_color(p.faint)
                        .child("Paused"),
                )
            })
            .children(self.open_button(self.narrow))
    }

    /// Brings ego to the front. It has no way to bring one space there.
    fn open_button(&self, narrow: bool) -> Option<Button> {
        let app = self.ego.clone()?;
        let button = Button::new("browser-open-ego")
            .outline()
            .small()
            .icon(Icon::new(Lucide::ExternalLink).small())
            .tooltip("Open ego lite, to use the page there")
            .on_click(move |_, _, cx| cx.open_with_system(&app));
        Some(match narrow {
            true => button,
            false => button.label("Open in ego"),
        })
    }

    /// The pages to pick from, when there are several.
    fn selector(&self, pages: &[Page], p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        if pages.len() < 2 {
            return None;
        }
        let chip = |ix: usize, label: String, page: Option<String>| {
            let on = self.pick == page;
            div()
                .id(("browser-page", ix))
                .debug_selector(move || format!("browser-page-{ix}"))
                .flex_none()
                .max_w(px(140.))
                .px_2()
                .py(px(2.))
                .rounded(style::RADIUS_SM)
                .truncate()
                .cursor_pointer()
                .type_style(style::CAPTION)
                .text_color(if on { p.ink } else { p.muted })
                .map(|d| match on {
                    true => d.bg(p.selected),
                    false => d.hover(|d| d.bg(p.hover)),
                })
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| this.pick(page.clone(), cx)))
        };
        let chips: Vec<_> = std::iter::once(chip(0, "Follow agent".into(), None))
            .chain(pages.iter().enumerate().map(|(ix, page)| {
                chip(ix + 1, page_title(page).to_string(), Some(page.id.clone()))
            }))
            .collect();
        Some(
            h_flex()
                .id("browser-pages")
                .flex_none()
                .gap_1()
                .px_2()
                .pb_2()
                .overflow_x_scroll()
                .children(chips)
                .into_any_element(),
        )
    }

    /// The page itself, as large as fits.
    fn page(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let (view, image, line) = (cx.entity(), self.image.clone(), p.hairline);
        canvas(
            move |bounds, window, cx| {
                let wanted = frame_size(bounds.size, window.scale_factor());
                let narrow = bounds.size.width < LABEL_FROM;
                view.update(cx, |view, cx| {
                    if view.size != wanted {
                        view.size = wanted;
                        view.ask();
                    }
                    if view.narrow != narrow {
                        view.narrow = narrow;
                        cx.notify();
                    }
                });
            },
            move |bounds, (), window, _| {
                if let Some(image) = image {
                    let at = fit(bounds, image.size(0).map(|d| d.0 as f32));
                    window
                        .paint_image(at, at, Corners::default(), image, 0, false)
                        .ok();
                    window.paint_quad(outline(at, line, BorderStyle::Solid));
                }
            },
        )
        .size_full()
    }
}

/// Its title, or its address while it has none.
fn page_title(page: &Page) -> &str {
    match page.title.trim() {
        "" => &page.url,
        title => title,
    }
}

/// What shows instead of a page.
fn note(title: &'static str, detail: SharedString, p: &Palette) -> Div {
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_1()
        .p_6()
        .text_center()
        .child(div().type_style(style::UI).text_color(p.ink_2).child(title))
        .child(
            div()
                .max_w(px(320.))
                .type_style(style::CAPTION)
                .text_color(p.faint)
                .child(detail),
        )
}

/// The most pixels a frame needs to fill `area`.
fn frame_size(area: Size<Pixels>, scale: f32) -> Size<u32> {
    let steps = |length: Pixels, most: u32| {
        let pixels = (f32::from(length) * scale).max(1.) as u32;
        pixels.next_multiple_of(SIZE_STEP).min(most)
    };
    size(
        steps(area.width, MAX_FRAME.width),
        steps(area.height, MAX_FRAME.height),
    )
}

/// Where a picture of `natural` size goes in `area`: whole, undistorted, at
/// its top.
fn fit(area: Bounds<Pixels>, natural: Size<f32>) -> Bounds<Pixels> {
    let (width, height) = (f32::from(area.size.width), f32::from(area.size.height));
    let scale = (width / natural.width.max(1.)).min(height / natural.height.max(1.));
    let fitted = size(px(natural.width * scale), px(natural.height * scale));
    let left = area.origin.x + (area.size.width - fitted.width) / 2.;
    Bounds::new(point(left, area.origin.y), fitted)
}

impl Render for BrowserView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = style::palette(cx);
        let body = match &self.status {
            Status::Live { shown, pages } => {
                let page = pages.iter().find(|page| page.id == *shown);
                return v_flex()
                    .size_full()
                    .debug_selector(|| "browser-live".into())
                    .child(self.header(page, &p))
                    .children(self.selector(pages, &p, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .px_3()
                            .pb_3()
                            .child(self.page(&p, cx)),
                    );
            }
            Status::Starting => note("Connecting to ego…", "".into(), &p),
            Status::NoPage => note(
                "No page open",
                "When this chat's agent opens one, it shows here.".into(),
                &p,
            ),
            Status::Closed => note(
                "The agent closed its pages",
                "The next one it opens shows here.".into(),
                &p,
            ),
            Status::EgoClosed => note(
                "ego lite isn't running",
                "It opens when the agent uses the browser.".into(),
                &p,
            ),
            Status::UserControl => note(
                "You have control in ego",
                "The agent waits until you are done there and tell it so in the chat.".into(),
                &p,
            )
            .child(div().pt_2().children(self.open_button(false))),
            Status::Failed(why) => note("The live view stopped", why.clone().into(), &p).child(
                div().pt_2().child(
                    Button::new("browser-retry")
                        .debug_selector(|| "browser-retry".into())
                        .outline()
                        .small()
                        .label("Try again")
                        .on_click(cx.listener(|this, _, _, cx| this.retry(cx))),
                ),
            ),
        };
        v_flex()
            .size_full()
            .debug_selector(|| "browser-note".into())
            .child(body)
    }
}

/// The browser's key in the rail: a muted dot while a page is open.
pub(crate) fn rail_dot(browser: &Browser, p: &Palette) -> Option<Hsla> {
    browser.page_open.then_some(p.muted)
}

#[cfg(test)]
mod tests {
    use super::{MAX_FRAME, SIZE_STEP, fit, frame_size};
    use gpui_kit::{Bounds, point, px, size};

    #[test]
    fn a_page_fits_whole_and_undistorted() {
        let area = Bounds::new(point(px(10.), px(20.)), size(px(400.), px(600.)));
        // Wide: as wide as the area, at its top.
        let wide = fit(area, size(1200., 900.));
        assert_eq!(wide.origin, area.origin);
        assert_eq!(wide.size, size(px(400.), px(300.)));
        // Tall: as high, in the middle.
        let tall = fit(area, size(300., 900.));
        assert_eq!(tall.size, size(px(200.), px(600.)));
        assert_eq!(tall.origin, point(px(110.), px(20.)));
    }

    #[test]
    fn frames_are_no_larger_than_needed() {
        let asked = |w: f32, h: f32| frame_size(size(px(w), px(h)), 2.);
        assert_eq!(asked(396., 600.), size(832, 1216));
        // A small drag asks for the same.
        assert_eq!(asked(390., 590.), asked(396., 600.));
        assert_eq!(asked(3000., 3000.), MAX_FRAME);
        assert_eq!(asked(0., 0.), size(SIZE_STEP, SIZE_STEP));
    }
}
