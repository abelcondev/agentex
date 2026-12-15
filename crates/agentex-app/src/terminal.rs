//! The Terminal tab of the side pane: the user's shell in a pty, in the
//! project's folder. alacritty_terminal parses the output into a grid; this
//! draws the grid a row at a time and turns keys into what a terminal sends.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use alacritty_terminal::event::{Event as TermEvent, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point as GridPoint, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{self, Term, TermMode};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
use gpui_kit::component::{
    ActiveTheme, Sizable,
    button::{Button, ButtonVariants},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use tokio::sync::mpsc;

use crate::style;

/// The terminal's key context: Esc and Tab go to the shell, not the app.
pub(crate) const TERMINAL_CONTEXT: &str = "Terminal";
const FONT_SIZE: Pixels = px(12.);
const LINE_HEIGHT: Pixels = px(17.);
/// Lines of history kept above the screen.
const SCROLLBACK: usize = 10_000;

/// The keys the app binds that a shell needs; inside the terminal they
/// reach its key handler instead.
pub(crate) fn bind_keys(cx: &mut App) {
    let ctx = Some(TERMINAL_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("escape", NoAction, ctx),
        KeyBinding::new("tab", NoAction, ctx),
        KeyBinding::new("shift-tab", NoAction, ctx),
    ]);
}

/// Forwards the terminal's events to the view.
#[derive(Clone)]
struct Listener(mpsc::UnboundedSender<TermEvent>);

impl EventListener for Listener {
    fn send_event(&self, event: TermEvent) {
        let _ = self.0.send(event);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Dims {
    cols: usize,
    lines: usize,
}

impl Dimensions for Dims {
    fn total_lines(&self) -> usize {
        self.lines
    }
    fn screen_lines(&self) -> usize {
        self.lines
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// A running shell.
struct Pty {
    term: Arc<FairMutex<Term<Listener>>>,
    sender: EventLoopSender,
    _events: Task<()>,
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.sender.send(Msg::Shutdown);
    }
}

pub(crate) struct TerminalView {
    cwd: PathBuf,
    pty: Option<Pty>,
    /// Why the shell could not start.
    error: Option<String>,
    exited: bool,
    focus: FocusHandle,
    dims: Dims,
    cell_width: Pixels,
    /// Where the grid was drawn last, for the mouse and the IME.
    bounds: Option<Bounds<Pixels>>,
    /// Text the input method is composing (a dead key's accent).
    marked: Option<String>,
    selecting: bool,
    /// Wheel movement not yet a whole line.
    scroll_rest: f32,
}

impl TerminalView {
    pub(crate) fn new(cwd: PathBuf, cx: &mut Context<Self>) -> Self {
        let mut view = Self {
            cwd,
            pty: None,
            error: None,
            exited: false,
            focus: cx.focus_handle(),
            dims: Dims {
                cols: 80,
                lines: 24,
            },
            cell_width: px(7.),
            bounds: None,
            marked: None,
            selecting: false,
            scroll_rest: 0.,
        };
        view.start(cx);
        view
    }

    pub(crate) fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// Starts the shell, replacing one that exited.
    fn start(&mut self, cx: &mut Context<Self>) {
        self.pty = None;
        self.exited = false;
        self.error = None;
        match self.spawn(cx) {
            Ok(pty) => self.pty = Some(pty),
            Err(e) => self.error = Some(format!("Could not start the shell: {e}")),
        }
        cx.notify();
    }

    fn spawn(&mut self, cx: &mut Context<Self>) -> std::io::Result<Pty> {
        let env = HashMap::from([
            ("TERM".to_string(), "xterm-256color".to_string()),
            ("COLORTERM".to_string(), "truecolor".to_string()),
            ("TERM_PROGRAM".to_string(), "agentex".to_string()),
        ]);
        let options = tty::Options {
            shell: None,
            working_directory: Some(self.cwd.clone()),
            drain_on_exit: true,
            env,
        };
        let pty = tty::new(&options, self.window_size(), 0)?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let listener = Listener(tx);
        let config = term::Config {
            scrolling_history: SCROLLBACK,
            ..Default::default()
        };
        let term = Arc::new(FairMutex::new(Term::new(
            config,
            &self.dims,
            listener.clone(),
        )));
        let event_loop = EventLoop::new(term.clone(), listener, pty, true, false)?;
        let sender = event_loop.channel();
        event_loop.spawn();
        let events = cx.spawn(async move |this, cx| {
            while let Some(first) = rx.recv().await {
                let mut batch = vec![first];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                }
                let alive = this.update(cx, |this, cx| {
                    for event in batch {
                        this.on_event(event, cx);
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        Ok(Pty {
            term,
            sender,
            _events: events,
        })
    }

    fn window_size(&self) -> WindowSize {
        WindowSize {
            num_lines: self.dims.lines as u16,
            num_cols: self.dims.cols as u16,
            cell_width: f32::from(self.cell_width) as u16,
            cell_height: f32::from(LINE_HEIGHT) as u16,
        }
    }

    fn on_event(&mut self, event: TermEvent, cx: &mut Context<Self>) {
        match event {
            TermEvent::PtyWrite(text) => self.write(text.into_bytes()),
            TermEvent::ClipboardStore(_, text) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text))
            }
            TermEvent::ClipboardLoad(_, format) => {
                if let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) {
                    self.write(format(&text).into_bytes());
                }
            }
            TermEvent::TextAreaSizeRequest(format) => {
                self.write(format(self.window_size()).into_bytes())
            }
            TermEvent::ColorRequest(index, format) => {
                let dark = cx.theme().is_dark();
                let color = self
                    .pty
                    .as_ref()
                    .and_then(|p| p.term.lock().colors()[index])
                    .unwrap_or_else(|| default_rgb(index, dark));
                self.write(format(color).into_bytes());
            }
            TermEvent::Exit | TermEvent::ChildExit(_) => self.exited = true,
            _ => {}
        }
    }

    fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        if let Some(pty) = &self.pty {
            let _ = pty.sender.send(Msg::Input(bytes.into()));
        }
    }

    /// Sends what the user typed, back at the bottom of the output.
    fn input(&mut self, bytes: Vec<u8>, cx: &mut Context<Self>) {
        if let Some(pty) = &self.pty {
            let mut term = pty.term.lock();
            term.scroll_display(Scroll::Bottom);
            term.selection = None;
        }
        self.write(bytes);
        cx.notify();
    }

    /// Fits the grid to the space it was given.
    fn fit(&mut self, bounds: Bounds<Pixels>, cell_width: Pixels, cx: &mut Context<Self>) {
        self.bounds = Some(bounds);
        self.cell_width = cell_width;
        let dims = Dims {
            cols: ((bounds.size.width / cell_width).floor() as usize).max(2),
            lines: ((bounds.size.height / LINE_HEIGHT).floor() as usize).max(1),
        };
        if dims == self.dims {
            return;
        }
        self.dims = dims;
        if let Some(pty) = &self.pty {
            pty.term.lock().resize(dims);
            let _ = pty.sender.send(Msg::Resize(self.window_size()));
        }
        cx.notify();
    }

    fn mode(&self) -> TermMode {
        self.pty
            .as_ref()
            .map(|p| *p.term.lock().mode())
            .unwrap_or_default()
    }

    fn key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        if ks.modifiers.platform {
            match ks.key.as_str() {
                "c" => self.copy(cx),
                "v" => self.paste(cx),
                "a" => self.select_all(cx),
                "k" => self.clear(cx),
                _ => match cmd_key(&ks.key) {
                    Some(bytes) => self.input(bytes.to_vec(), cx),
                    // ⌘N, ⌘J… are the app's.
                    None => return,
                },
            }
            cx.stop_propagation();
            return;
        }
        if let Some(bytes) = key_bytes(ks, self.mode().contains(TermMode::APP_CURSOR)) {
            self.input(bytes, cx);
            cx.stop_propagation();
        }
        // Anything else is text: the input handler gets it, so dead keys
        // and input methods compose.
        let _ = window;
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let text = self
            .pty
            .as_ref()
            .and_then(|p| p.term.lock().selection_to_string());
        if let Some(text) = text.filter(|t| !t.is_empty()) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|c| c.text()) else {
            return;
        };
        let bracketed = self.mode().contains(TermMode::BRACKETED_PASTE);
        self.input(paste_bytes(&text, bracketed), cx);
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        if let Some(pty) = &self.pty {
            let mut term = pty.term.lock();
            let start = GridPoint::new(term.topmost_line(), Column(0));
            let end = GridPoint::new(term.bottommost_line(), term.last_column());
            let mut selection = Selection::new(SelectionType::Simple, start, Side::Left);
            selection.update(end, Side::Right);
            term.selection = Some(selection);
        }
        cx.notify();
    }

    /// ⌘K: clears the screen and the history, as Terminal.app does.
    fn clear(&mut self, cx: &mut Context<Self>) {
        if let Some(pty) = &self.pty {
            let mut term = pty.term.lock();
            term.grid_mut().clear_history();
        }
        // Ctrl+L redraws the prompt at the top.
        self.input(vec![0x0c], cx);
    }

    /// The cell under `position`, in grid coordinates.
    fn grid_point(&self, position: Point<Pixels>) -> Option<(GridPoint, Side)> {
        let bounds = self.bounds?;
        let pty = self.pty.as_ref()?;
        let offset = pty.term.lock().grid().display_offset() as i32;
        let x = f32::from(position.x - bounds.origin.x).max(0.) / f32::from(self.cell_width);
        let y = f32::from(position.y - bounds.origin.y).max(0.) / f32::from(LINE_HEIGHT);
        let col = (x as usize).min(self.dims.cols - 1);
        let row = (y as usize).min(self.dims.lines - 1);
        let side = if x.fract() < 0.5 {
            Side::Left
        } else {
            Side::Right
        };
        Some((GridPoint::new(Line(row as i32 - offset), Column(col)), side))
    }

    fn mouse_down(&mut self, ev: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let Some((point, side)) = self.grid_point(ev.position) else {
            return;
        };
        let ty = match ev.click_count {
            2 => SelectionType::Semantic,
            n if n >= 3 => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        if let Some(pty) = &self.pty {
            pty.term.lock().selection = Some(Selection::new(ty, point, side));
        }
        self.selecting = true;
        cx.notify();
    }

    fn mouse_move(&mut self, ev: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.selecting || ev.pressed_button != Some(MouseButton::Left) {
            return;
        }
        if let (Some((point, side)), Some(pty)) = (self.grid_point(ev.position), &self.pty) {
            if let Some(selection) = pty.term.lock().selection.as_mut() {
                selection.update(point, side);
            }
            cx.notify();
        }
    }

    fn mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.selecting = false;
        if let Some(pty) = &self.pty {
            let mut term = pty.term.lock();
            if term.selection.as_ref().is_some_and(|s| s.is_empty()) {
                term.selection = None;
            }
        }
        cx.notify();
    }

    fn scroll(&mut self, ev: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = f32::from(ev.delta.pixel_delta(LINE_HEIGHT).y) / f32::from(LINE_HEIGHT);
        self.scroll_rest += delta;
        let lines = self.scroll_rest.trunc() as i32;
        if lines == 0 {
            return;
        }
        self.scroll_rest -= lines as f32;
        let mode = self.mode();
        if mode.contains(TermMode::ALT_SCREEN) && mode.contains(TermMode::ALTERNATE_SCROLL) {
            // Full-screen programs (less, vim) scroll with the arrow keys.
            let key: &[u8] = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => b"\x1bOA",
                (true, false) => b"\x1b[A",
                (false, true) => b"\x1bOB",
                (false, false) => b"\x1b[B",
            };
            self.write(key.repeat(lines.unsigned_abs() as usize));
        } else if let Some(pty) = &self.pty {
            pty.term.lock().scroll_display(Scroll::Delta(lines));
        }
        cx.notify();
    }

    /// The grid's rows as styled text, and where the cursor is.
    fn rows(&self, font: &Font, dark: bool, panel: Hsla) -> (Vec<StyledText>, Option<Cursor>) {
        let Some(pty) = &self.pty else {
            return (Vec::new(), None);
        };
        let term = pty.term.lock();
        let content = term.renderable_content();
        let offset = content.display_offset as i32;
        let lines = term.screen_lines();
        let mut rows: Vec<(String, Vec<TextRun>)> = vec![Default::default(); lines];
        let selection = content.selection;
        for indexed in content.display_iter {
            let cell = indexed.cell;
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            let row = indexed.point.line.0 + offset;
            let Some((text, runs)) = usize::try_from(row).ok().and_then(|r| rows.get_mut(r)) else {
                continue;
            };
            let mut fg = resolve(cell.fg, content.colors, dark, true)
                .unwrap_or_else(|| to_hsla(default_rgb(256, dark)));
            let mut bg = resolve(cell.bg, content.colors, dark, false);
            if cell.flags.contains(Flags::INVERSE) {
                let (f, b) = (bg.unwrap_or(panel), fg);
                fg = f;
                bg = Some(b);
            }
            if cell.flags.intersects(Flags::DIM) {
                fg.a *= 0.6;
            }
            if selection.is_some_and(|s| s.contains(indexed.point)) {
                bg = Some(hsla(0.58, 0.8, 0.55, 0.35));
            }
            let start = text.len();
            if cell.flags.contains(Flags::HIDDEN) {
                text.push(' ');
            } else {
                text.push(cell.c);
                for c in cell.zerowidth().into_iter().flatten() {
                    text.push(*c);
                }
            }
            let mut f = font.clone();
            if cell.flags.contains(Flags::BOLD) {
                f.weight = FontWeight::BOLD;
            }
            if cell.flags.contains(Flags::ITALIC) {
                f.style = FontStyle::Italic;
            }
            let underline =
                cell.flags
                    .intersects(Flags::ALL_UNDERLINES)
                    .then_some(UnderlineStyle {
                        thickness: px(1.),
                        color: Some(fg),
                        wavy: cell.flags.contains(Flags::UNDERCURL),
                    });
            let strikethrough =
                cell.flags
                    .contains(Flags::STRIKEOUT)
                    .then_some(StrikethroughStyle {
                        thickness: px(1.),
                        color: Some(fg),
                    });
            let run = TextRun {
                len: text.len() - start,
                font: f,
                color: fg,
                background_color: bg,
                underline,
                strikethrough,
            };
            match runs.last_mut() {
                Some(last)
                    if last.font == run.font
                        && last.color == run.color
                        && last.background_color == run.background_color
                        && last.underline == run.underline
                        && last.strikethrough == run.strikethrough =>
                {
                    last.len += run.len
                }
                _ => runs.push(run),
            }
        }
        let cursor = content.cursor;
        let cursor_row = cursor.point.line.0 + offset;
        let cursor = (cursor.shape != CursorShape::Hidden && cursor_row >= 0).then_some(Cursor {
            row: cursor_row as usize,
            col: cursor.point.column.0,
            shape: cursor.shape,
        });
        let rows = rows
            .into_iter()
            .map(|(text, runs)| StyledText::new(text).with_runs(runs))
            .collect();
        (rows, cursor)
    }
}

struct Cursor {
    row: usize,
    col: usize,
    shape: CursorShape,
}

impl Render for TerminalView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = style::palette(cx);
        let dark = cx.theme().is_dark();
        let font = gpui_kit::font(cx.theme().mono_font_family.clone());
        let text_system = window.text_system();
        let cell_width = text_system
            .em_advance(text_system.resolve_font(&font), FONT_SIZE)
            .unwrap_or(px(7.2));
        let focused = self.focus.is_focused(window);
        let (rows, cursor) = self.rows(&font, dark, p.panel);
        let entity = cx.entity();
        let focus = self.focus.clone();
        let fit_entity = entity.downgrade();
        let marked = self.marked.clone();

        let grid = div()
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(
                canvas(
                    move |bounds, _, cx| {
                        let fit_entity = fit_entity.clone();
                        cx.defer(move |cx| {
                            let _ = fit_entity.update(cx, |this, cx| {
                                if this.bounds != Some(bounds) || this.cell_width != cell_width {
                                    this.fit(bounds, cell_width, cx)
                                }
                            });
                        });
                        bounds
                    },
                    move |bounds, _, window, cx| {
                        window.handle_input(&focus, ElementInputHandler::new(bounds, entity), cx);
                    },
                )
                .absolute()
                .size_full(),
            )
            .children(rows.into_iter().map(|row| {
                div()
                    .h(LINE_HEIGHT)
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(row)
            }))
            .when_some(cursor, |grid, c| {
                let left = cell_width * c.col as f32;
                let top = LINE_HEIGHT * c.row as f32;
                let ink = p.ink;
                let mark = div().absolute().left(left).top(top);
                let mark = match (focused, c.shape) {
                    (false, _) | (true, CursorShape::HollowBlock) => mark
                        .w(cell_width)
                        .h(LINE_HEIGHT)
                        .border_1()
                        .border_color(ink.opacity(0.7)),
                    (true, CursorShape::Beam) => mark.w(px(2.)).h(LINE_HEIGHT).bg(ink),
                    (true, CursorShape::Underline) => mark
                        .top(top + LINE_HEIGHT - px(2.))
                        .w(cell_width)
                        .h(px(2.))
                        .bg(ink),
                    (true, _) => mark.w(cell_width).h(LINE_HEIGHT).bg(ink.opacity(0.5)),
                };
                grid.child(match marked {
                    Some(text) => div()
                        .absolute()
                        .left(left)
                        .top(top)
                        .h(LINE_HEIGHT)
                        .bg(p.panel)
                        .underline()
                        .child(text),
                    None => mark,
                })
            });

        v_flex()
            .id("terminal")
            .key_context(TERMINAL_CONTEXT)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_move(cx.listener(Self::mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::mouse_up))
            .on_scroll(cx.listener(Self::scroll))
            .size_full()
            .px_2()
            .py_1()
            .cursor_text()
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(FONT_SIZE)
            .line_height(LINE_HEIGHT)
            .text_color(p.ink)
            .when_some(self.error.clone(), |col, error| {
                col.child(div().p_2().text_color(p.danger).child(error))
            })
            .child(grid)
            .when(self.exited || self.error.is_some(), |col| {
                col.child(
                    gpui_kit::component::h_flex()
                        .flex_none()
                        .py_1()
                        .gap_2()
                        .text_xs()
                        .text_color(p.muted)
                        .child("The shell exited")
                        .child(
                            Button::new("restart-terminal")
                                .ghost()
                                .xsmall()
                                .label("Restart")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.start(cx);
                                    window.focus(&this.focus, cx);
                                })),
                        ),
                )
            })
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EntityInputHandler for TerminalView {
    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        None
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: 0..0,
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.as_ref().map(|m| 0..m.encode_utf16().count())
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.marked = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = None;
        if !text.is_empty() {
            self.input(text.as_bytes().to_vec(), cx);
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.marked = (!text.is_empty()).then(|| text.to_string());
        cx.notify();
    }

    /// Where the input method's candidate window goes: at the cursor.
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let pty = self.pty.as_ref()?;
        let term = pty.term.lock();
        let cursor = term.grid().cursor.point;
        let row = cursor.line.0 + term.grid().display_offset() as i32;
        Some(Bounds::new(
            point(
                element_bounds.origin.x + self.cell_width * cursor.column.0 as f32,
                element_bounds.origin.y + LINE_HEIGHT * row.max(0) as f32,
            ),
            size(self.cell_width, LINE_HEIGHT),
        ))
    }

    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        None
    }
}

/// ⌘ with a key, as macOS terminals map it for the shell's line editor.
fn cmd_key(key: &str) -> Option<&'static [u8]> {
    Some(match key {
        "left" => b"\x01",      // start of line
        "right" => b"\x05",     // end of line
        "backspace" => b"\x15", // delete to start of line
        _ => return None,
    })
}

/// The bytes a key sends, unless it is plain text (left to the input
/// handler). `app_cursor` is the mode full-screen programs set for arrows.
fn key_bytes(ks: &Keystroke, app_cursor: bool) -> Option<Vec<u8>> {
    let m = ks.modifiers;
    // xterm's modifier parameter: 1 + shift + 2·alt + 4·ctrl.
    let param = 1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.control as u8;
    let esc = |s: &str| Some(s.as_bytes().to_vec());
    let cursor = |c: char| {
        if param > 1 {
            esc(&format!("\x1b[1;{param}{c}"))
        } else if app_cursor {
            esc(&format!("\x1bO{c}"))
        } else {
            esc(&format!("\x1b[{c}"))
        }
    };
    let tilde = |n: u8| {
        if param > 1 {
            esc(&format!("\x1b[{n};{param}~"))
        } else {
            esc(&format!("\x1b[{n}~"))
        }
    };
    let alt_prefix = |bytes: &[u8]| {
        let mut out = if m.alt { vec![0x1b] } else { Vec::new() };
        out.extend_from_slice(bytes);
        Some(out)
    };
    match ks.key.as_str() {
        "enter" => return alt_prefix(b"\r"),
        "escape" => return esc("\x1b"),
        "tab" if m.shift => return esc("\x1b[Z"),
        "tab" => return esc("\t"),
        "backspace" if m.control => return alt_prefix(b"\x08"),
        "backspace" => return alt_prefix(b"\x7f"),
        // Option+←/→ move by word, as in Terminal.app.
        "left" if m.alt && !m.control && !m.shift => return esc("\x1bb"),
        "right" if m.alt && !m.control && !m.shift => return esc("\x1bf"),
        "up" => return cursor('A'),
        "down" => return cursor('B'),
        "right" => return cursor('C'),
        "left" => return cursor('D'),
        "home" => return cursor('H'),
        "end" => return cursor('F'),
        "insert" => return tilde(2),
        "delete" => return tilde(3),
        "pageup" => return tilde(5),
        "pagedown" => return tilde(6),
        "f1" => return cursor_f('P', param),
        "f2" => return cursor_f('Q', param),
        "f3" => return cursor_f('R', param),
        "f4" => return cursor_f('S', param),
        "f5" => return tilde(15),
        "f6" => return tilde(17),
        "f7" => return tilde(18),
        "f8" => return tilde(19),
        "f9" => return tilde(20),
        "f10" => return tilde(21),
        "f11" => return tilde(23),
        "f12" => return tilde(24),
        _ => {}
    }
    if m.control {
        let byte = match ks.key.as_str() {
            "space" | "@" | "2" => 0,
            "[" | "3" => 0x1b,
            "\\" | "4" => 0x1c,
            "]" | "5" => 0x1d,
            "^" | "6" => 0x1e,
            "_" | "-" | "7" => 0x1f,
            "?" | "8" => 0x7f,
            k if k.len() == 1 && k.as_bytes()[0].is_ascii_alphabetic() => {
                k.as_bytes()[0].to_ascii_lowercase() & 0x1f
            }
            _ => return None,
        };
        return alt_prefix(&[byte]);
    }
    None
}

fn cursor_f(c: char, param: u8) -> Option<Vec<u8>> {
    Some(if param > 1 {
        format!("\x1b[1;{param}{c}").into_bytes()
    } else {
        format!("\x1bO{c}").into_bytes()
    })
}

/// Pasted text as the shell expects it: Enter is `\r`, and programs that
/// asked for it get it bracketed, so it doesn't run line by line.
fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        let clean = text.replace('\x1b', "");
        format!("\x1b[200~{clean}\x1b[201~").into_bytes()
    } else {
        text.into_bytes()
    }
}

/// A cell's color; `None` is the default background (the panel's).
fn resolve(color: Color, colors: &term::color::Colors, dark: bool, fg: bool) -> Option<Hsla> {
    let index = match color {
        Color::Spec(rgb) => return Some(to_hsla(rgb)),
        Color::Indexed(i) => i as usize,
        Color::Named(NamedColor::Background) if !fg => return None,
        Color::Named(n) => n as usize,
    };
    Some(to_hsla(
        colors[index].unwrap_or_else(|| default_rgb(index, dark)),
    ))
}

fn to_hsla(c: Rgb) -> Hsla {
    rgb(((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32).into()
}

/// The 16 ANSI colors, readable on ZCode's dark and light panels.
const ANSI_DARK: [u32; 16] = [
    0x3b3b3b, 0xf07178, 0x8bd49c, 0xe6c07b, 0x6cb6ff, 0xc792ea, 0x5fd7d7, 0xd4d4d4, 0x6e6e6e,
    0xff8f94, 0xa8e6b6, 0xffd68f, 0x91caff, 0xdcb0ff, 0x8ef0f0, 0xffffff,
];
const ANSI_LIGHT: [u32; 16] = [
    0x1f1f1f, 0xc4302b, 0x2a7f3e, 0x936400, 0x1f5fbf, 0x8a3fbf, 0x13737f, 0x8c8c8c, 0x5c5c5c,
    0xd9443f, 0x3a9a50, 0xb07c00, 0x3d7bd9, 0xa35bd6, 0x1f8f9c, 0x6e6e6e,
];

/// xterm's 256 colors, then the named ones (foreground, cursor, dim…).
fn default_rgb(index: usize, dark: bool) -> Rgb {
    let hex = |h: u32| Rgb {
        r: (h >> 16) as u8,
        g: (h >> 8) as u8,
        b: h as u8,
    };
    let ansi = if dark { &ANSI_DARK } else { &ANSI_LIGHT };
    let (fg, bg) = if dark {
        (0xe8e8e8, 0x161616)
    } else {
        (0x0d0d0d, 0xffffff)
    };
    match index {
        0..16 => hex(ansi[index]),
        16..232 => {
            let i = index - 16;
            let level = |v: usize| if v == 0 { 0 } else { (55 + v * 40) as u8 };
            Rgb {
                r: level(i / 36),
                g: level(i / 6 % 6),
                b: level(i % 6),
            }
        }
        232..=255 => {
            let v = (8 + (index - 232) * 10) as u8;
            Rgb { r: v, g: v, b: v }
        }
        // Background
        257 => hex(bg),
        // The dim colors (259..267) are the normal ones, dimmed when drawn.
        259..267 => hex(ansi[index - 259]),
        // Foreground, cursor, bright and dim foreground.
        _ => hex(fg),
    }
}

/// The open terminals, one per project folder.
#[derive(Default)]
pub(crate) struct Terminals(HashMap<PathBuf, Entity<TerminalView>>);

impl Terminals {
    /// The terminal in `cwd`, started the first time it is asked for.
    pub(crate) fn get<T: 'static>(
        &mut self,
        cwd: &std::path::Path,
        cx: &mut Context<T>,
    ) -> Entity<TerminalView> {
        self.0
            .entry(cwd.to_path_buf())
            .or_insert_with(|| {
                let cwd = cwd.to_path_buf();
                cx.new(|cx| TerminalView::new(cwd, cx))
            })
            .clone()
    }

    /// Whether one of the shells has the keys (asked of the focus itself,
    /// so it holds for a shell no longer on the screen).
    pub(crate) fn any_focused(&self, window: &Window, cx: &App) -> bool {
        self.0
            .values()
            .any(|t| t.read(cx).focus_handle().is_focused(window))
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: gpui's `test` attribute would shadow the built-in one.
    use super::{
        Arc, Column, Dims, EventLoop, FairMutex, HashMap, Keystroke, Line, Listener, Modifiers,
        Term, WindowSize, default_rgb, key_bytes, mpsc, paste_bytes, term, tty,
    };

    fn ks(key: &str, f: impl FnOnce(&mut Modifiers)) -> Keystroke {
        let mut modifiers = Modifiers::default();
        f(&mut modifiers);
        Keystroke {
            modifiers,
            key: key.into(),
            key_char: None,
        }
    }

    fn bytes(key: &str, f: impl FnOnce(&mut Modifiers)) -> Option<Vec<u8>> {
        key_bytes(&ks(key, f), false)
    }

    #[test]
    fn control_keys_send_control_codes() {
        assert_eq!(bytes("c", |m| m.control = true), Some(vec![3]));
        assert_eq!(bytes("D", |m| m.control = true), Some(vec![4]));
        assert_eq!(bytes("space", |m| m.control = true), Some(vec![0]));
        assert_eq!(bytes("[", |m| m.control = true), Some(vec![0x1b]));
        assert_eq!(
            bytes("c", |m| {
                m.control = true;
                m.alt = true
            }),
            Some(vec![0x1b, 3])
        );
    }

    #[test]
    fn special_keys_send_escape_sequences() {
        assert_eq!(bytes("enter", |_| {}), Some(b"\r".to_vec()));
        assert_eq!(bytes("backspace", |_| {}), Some(vec![0x7f]));
        assert_eq!(bytes("escape", |_| {}), Some(vec![0x1b]));
        assert_eq!(bytes("tab", |m| m.shift = true), Some(b"\x1b[Z".to_vec()));
        assert_eq!(bytes("up", |_| {}), Some(b"\x1b[A".to_vec()));
        assert_eq!(key_bytes(&ks("up", |_| {}), true), Some(b"\x1bOA".to_vec()));
        assert_eq!(
            bytes("right", |m| m.shift = true),
            Some(b"\x1b[1;2C".to_vec())
        );
        assert_eq!(bytes("left", |m| m.alt = true), Some(b"\x1bb".to_vec()));
        assert_eq!(bytes("delete", |_| {}), Some(b"\x1b[3~".to_vec()));
        assert_eq!(bytes("f1", |_| {}), Some(b"\x1bOP".to_vec()));
        assert_eq!(bytes("f5", |_| {}), Some(b"\x1b[15~".to_vec()));
    }

    #[test]
    fn text_is_left_to_the_input_handler() {
        assert_eq!(bytes("a", |_| {}), None);
        assert_eq!(bytes("space", |_| {}), None);
        assert_eq!(bytes("e", |m| m.alt = true), None);
    }

    #[test]
    fn paste_uses_carriage_returns_and_brackets_when_asked() {
        assert_eq!(paste_bytes("a\nb\r\nc", false), b"a\rb\rc".to_vec());
        assert_eq!(
            paste_bytes("ls\n\x1b[201~", true),
            b"\x1b[200~ls\r[201~\x1b[201~".to_vec()
        );
    }

    #[test]
    fn colors_follow_xterm() {
        let c = default_rgb(196, true);
        assert_eq!((c.r, c.g, c.b), (255, 0, 0));
        let c = default_rgb(232, true);
        assert_eq!((c.r, c.g, c.b), (8, 8, 8));
        let c = default_rgb(1, true);
        assert_eq!((c.r, c.g, c.b), (0xf0, 0x71, 0x78));
    }

    #[test]
    fn a_real_shell_echoes_into_the_grid() {
        // The pty and parser, without the view: `echo` lands in the grid.
        let dims = Dims { cols: 40, lines: 5 };
        let (tx, _rx) = mpsc::unbounded_channel();
        let listener = Listener(tx);
        let term = Arc::new(FairMutex::new(Term::new(
            term::Config::default(),
            &dims,
            listener.clone(),
        )));
        let options = tty::Options {
            shell: Some(tty::Shell::new(
                "/bin/sh".into(),
                vec!["-c".into(), "printf 'hi-from-pty'".into()],
            )),
            working_directory: None,
            drain_on_exit: true,
            env: HashMap::new(),
        };
        let size = WindowSize {
            num_lines: 5,
            num_cols: 40,
            cell_width: 7,
            cell_height: 17,
        };
        let pty = tty::new(&options, size, 0).unwrap();
        let event_loop = EventLoop::new(term.clone(), listener, pty, true, false).unwrap();
        let _sender = event_loop.channel();
        let handle = event_loop.spawn();
        let _ = handle.join();
        let term = term.lock();
        let line: String = (0..11).map(|c| term.grid()[Line(0)][Column(c)].c).collect();
        assert_eq!(line, "hi-from-pty");
    }
}
