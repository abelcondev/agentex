use std::sync::Arc;

use agentex_core::AgentEvent;
use gpui_kit::component::{
    Root,
    theme::{Theme, ThemeMode},
};
use gpui_kit::{
    AppContext as _, Entity, Modifiers, MouseButton, Point, ScrollDelta, ScrollEvent, SvgRenderer,
    TestAppContext, VisualTestContext, point, px, size,
};

use super::{
    Diagram, MAX_INLINE_HEIGHT, MAX_RASTER_AREA, MAX_RASTER_SIDE, MAX_ZOOM, Viewer, draw,
    inline_zoom, is_closed, layout, open_viewer, raster_size,
};
use crate::draft::tests::{Fixture, test_home};
use crate::icons::AppAssets;
use crate::transcript::Item;

/// A made-up system with what real architecture diagrams use: subgraphs,
/// cylinders, line breaks, accents and arrows both ways.
const ARCHITECTURE: &str = r#"flowchart TB
    subgraph CLIENT["Aplicación de escritorio"]
        UI["Interfaz<br/>Edición y búsqueda"]
        SERVER["Servicio local<br/>Sincronización automática"]
        DB[("SQLite")]
        UI --> SERVER
        SERVER --> DB
    end
    subgraph CLOUD["Nube de ejemplo"]
        API["API pública<br/>Autenticación"]
        STORE[("Almacén<br/>de objetos")]
        API --> STORE
    end
    SERVER <-->|HTTPS + Sync| API"#;

fn fonts() -> SvgRenderer {
    SvgRenderer::new(Arc::new(AppAssets))
}

#[test]
fn a_block_is_closed_by_a_fence_as_long_as_its_own() {
    assert!(is_closed("```mermaid\ngraph TB\n```"));
    assert!(is_closed("~~~mermaid\ngraph TB\n~~~~  "));
    assert!(is_closed("```mermaid\n> graph TB\n> ```"));
    assert!(!is_closed("```mermaid"));
    assert!(!is_closed("```mermaid\ngraph TB\n  A --> B"));
    assert!(!is_closed("```mermaid\ngraph TB\n``"));
    assert!(!is_closed("````mermaid\ngraph TB\n```"));
}

#[test]
fn an_architecture_diagram_is_laid_out_in_both_themes() {
    let fonts = fonts();
    for dark in [true, false] {
        let svg = layout(ARCHITECTURE, dark, &fonts).unwrap();
        for label in ["Aplicación", "Edición", "Sincronización", "SQLite", "Sync"] {
            assert!(svg.contains(label), "{label} is missing (dark: {dark})");
        }
        // Text the renderer can draw, and no markup left in it.
        assert!(!svg.contains("foreignObject"));
        assert!(!svg.contains("&lt;br"));
        assert!(svg.contains("marker-start") && svg.contains("marker-end"));
        let drawing = draw(ARCHITECTURE, dark, &fonts).unwrap();
        assert!(drawing.size.height > 300. && drawing.size.width > 150.);
    }
    assert_ne!(
        layout(ARCHITECTURE, true, &fonts),
        layout(ARCHITECTURE, false, &fonts)
    );
}

#[test]
fn what_is_not_a_diagram_is_an_error() {
    let fonts = fonts();
    for source in ["", "hello there", "flowchart TB\n  A[Inicio --> B{"] {
        assert!(draw(source, true, &fonts).is_err(), "{source:?}");
    }
}

#[test]
fn rasters_stay_within_what_the_gpu_takes() {
    let of = |w, h, scale| {
        let s = raster_size(size(w, h), scale);
        (i32::from(s.width), i32::from(s.height))
    };
    assert_eq!(of(300., 200., 2.), (600, 400));
    let (w, h) = of(6000., 500., 8.);
    assert!(w <= MAX_RASTER_SIDE as i32 && h > 0);
    let (w, h) = of(4000., 4000., 8.);
    assert!(w as f32 * h as f32 <= MAX_RASTER_AREA * 1.01);
}

#[test]
fn a_diagram_only_shrinks_to_fit_the_chat() {
    assert_eq!(inline_zoom(size(300., 200.), 700.), 1.);
    assert_eq!(inline_zoom(size(1400., 200.), 700.), 0.5);
    assert_eq!(inline_zoom(size(300., MAX_INLINE_HEIGHT * 2.), 700.), 0.5);
}

/// A chat whose agent is answering.
struct Chat {
    t: Fixture,
    token: u64,
}

impl Chat {
    fn open(cx: &mut TestAppContext) -> (Self, &mut VisualTestContext) {
        test_home();
        let (t, cx) = Fixture::open(cx);
        let chat = t.saved_chat(cx);
        t.go(&chat, cx);
        cx.simulate_resize(size(px(900.), px(700.)));
        let token = t.app.update(cx, |app, cx| {
            let token = app.conv().token;
            app.dispatch(token, AgentEvent::TurnStarted, cx);
            token
        });
        (Self { t, token }, cx)
    }

    fn say(&self, text: &str, cx: &mut VisualTestContext) {
        self.t.app.update(cx, |app, cx| {
            app.dispatch(self.token, AgentEvent::TextDelta(text.into()), cx)
        });
        self.settle(cx);
    }

    /// Draws until what the last frame started in the background is shown.
    fn settle(&self, cx: &mut VisualTestContext) {
        for _ in 0..4 {
            cx.run_until_parked();
            self.t.draw(cx);
        }
    }

    fn diagrams(&self, cx: &mut VisualTestContext) -> Vec<Entity<Diagram>> {
        self.t.app.read_with(cx, |app, cx| {
            let Some(Item::Assistant { view, .. }) = app.conv().items.last() else {
                panic!("no answer")
            };
            Diagram::all(view, cx)
        })
    }
}

#[gpui_kit::test]
fn a_streamed_block_stays_code_until_it_is_closed(cx: &mut TestAppContext) {
    let (chat, cx) = Chat::open(cx);
    chat.say("Así queda:\n\n```mermaid\n", cx);
    for line in ARCHITECTURE.lines() {
        chat.say(&format!("{line}\n"), cx);
        assert!(chat.diagrams(cx).is_empty(), "drawn before its end: {line}");
    }
    chat.say("```", cx);
    let [diagram] = &chat.diagrams(cx)[..] else {
        panic!("one diagram")
    };
    diagram.read_with(cx, |d, cx| {
        assert_eq!(d.source, ARCHITECTURE);
        assert!(d.drawing().is_some(), "{:?}", d.error());
        assert!(d.raster.read(cx).image.is_some(), "it is on screen");
    });

    // More text neither redraws it nor loses what the reader chose.
    let drawing = diagram.update(cx, |d, _| {
        d.show_code = true;
        d.drawing().cloned().unwrap()
    });
    chat.say(
        "\n\nY otro:\n\n```mermaid\nflowchart LR\n  A[Inicio --> B{\n```\n",
        cx,
    );
    let diagrams = chat.diagrams(cx);
    assert_eq!(diagrams.len(), 2);
    diagrams[0].read_with(cx, |d, _| {
        assert!(d.show_code);
        assert!(Arc::ptr_eq(d.drawing().unwrap(), &drawing));
    });
    // The second can't be drawn: its code is there, as written.
    diagrams[1].read_with(cx, |d, _| {
        assert!(d.error().is_some());
        assert_eq!(d.source, "flowchart LR\n  A[Inicio --> B{");
    });
}

#[gpui_kit::test]
fn other_code_blocks_are_left_alone(cx: &mut TestAppContext) {
    let (chat, cx) = Chat::open(cx);
    chat.say("```rust\nfn main() {}\n```\n\n```\nflowchart TB\n```\n", cx);
    assert!(chat.diagrams(cx).is_empty());
}

#[gpui_kit::test]
fn a_theme_switch_redraws_and_keeps_the_old_one_meanwhile(cx: &mut TestAppContext) {
    let (chat, cx) = Chat::open(cx);
    chat.say("```mermaid\nflowchart TB\n  A --> B\n```\n", cx);
    let diagram = chat.diagrams(cx).remove(0);
    let before = diagram.read_with(cx, |d, _| d.drawn.as_ref().unwrap().0);
    cx.update(|_, cx| {
        let mode = if before {
            ThemeMode::Light
        } else {
            ThemeMode::Dark
        };
        Theme::change(mode, None, cx);
    });
    chat.t.draw(cx);
    diagram.read_with(cx, |d, _| assert!(d.drawing().is_some()));
    chat.settle(cx);
    diagram.read_with(cx, |d, _| {
        assert_eq!(d.drawn.as_ref().unwrap().0, !before);
        assert!(d.drawing().is_some());
    });
}

#[gpui_kit::test]
fn diagrams_go_with_their_view(cx: &mut TestAppContext) {
    let (chat, cx) = Chat::open(cx);
    chat.say("```mermaid\nflowchart TB\n  A --> B\n```\n", cx);
    let diagram = chat.diagrams(cx).remove(0).downgrade();
    chat.t.app.update(cx, |app, cx| {
        let conv = app.conv_mut();
        conv.items.clear();
        conv.transcript.invalidate_all();
        app.sync_active_transcript();
        cx.notify();
    });
    chat.settle(cx);
    assert!(diagram.upgrade().is_none());
}

#[gpui_kit::test]
fn the_enlarged_view_zooms_around_the_pointer_and_stays_on_the_diagram(cx: &mut TestAppContext) {
    let (chat, cx) = Chat::open(cx);
    chat.say(&format!("```mermaid\n{ARCHITECTURE}\n```\n"), cx);
    let diagram = chat.diagrams(cx).remove(0);
    let (viewer, cx) = cx.add_window_view(|_, cx| Viewer::new(diagram, cx));
    cx.simulate_resize(size(px(800.), px(600.)));
    chat.settle(cx);

    viewer.update(cx, |v, cx| {
        let natural = v.natural(cx).unwrap();
        let view = v.bounds;
        assert!(view.size.height > px(300.), "it was laid out: {view:?}");
        // It opens showing the whole diagram.
        let fit = v.fit(natural);
        assert!(natural.height * fit <= f32::from(view.size.height) + 0.5);
        assert!(natural.width * fit <= f32::from(view.size.width) + 0.5);

        // What is under the pointer stays there.
        let at = view.center() + point(px(20.), px(60.));
        let under = |v: &Viewer, zoom: f32| f32::from(at.y - view.center().y - v.pan.y) / zoom;
        let before = under(v, fit);
        v.zoom_to(3., at, cx);
        assert!((under(v, 3.) - before).abs() < 0.5);
        assert_eq!(v.zoom, Some(3.));

        // Neither zoom nor movement runs away.
        v.zoom_to(100., at, cx);
        assert_eq!(v.zoom, Some(MAX_ZOOM));
        v.move_by(point(px(0.), px(1e6)), cx);
        let reach = (natural.height * MAX_ZOOM - f32::from(view.size.height)) / 2.;
        assert!((f32::from(v.pan.y) - reach).abs() < 0.5);

        v.fit_view(cx);
        assert_eq!((v.zoom, v.pan), (None, Point::default()));
    });
    chat.settle(cx);
    viewer.read_with(cx, |v, cx| assert!(v.raster.read(cx).image.is_some()));
}

#[gpui_kit::test]
fn the_enlarged_view_takes_the_wheel_the_mouse_and_keys(cx: &mut TestAppContext) {
    let (chat, cx) = Chat::open(cx);
    chat.say(&format!("```mermaid\n{ARCHITECTURE}\n```\n"), cx);
    let diagram = chat.diagrams(cx).remove(0);
    // As it opens in the app: a dialog in a window with the component root.
    let page = cx.new(|_| gpui_kit::Empty);
    let (_root, cx) = cx.add_window_view(|window, cx| Root::new(page, window, cx));
    cx.simulate_resize(size(px(900.), px(700.)));
    let viewer = cx.update(|window, cx| open_viewer(&diagram, window, cx));
    chat.settle(cx);
    let at = viewer.read_with(cx, |v, _| v.bounds.center());
    let zoom = |cx: &mut VisualTestContext| viewer.read_with(cx, |v, _| v.zoom);
    let pan = |cx: &mut VisualTestContext| viewer.read_with(cx, |v, _| v.pan);
    let wheel = |y: f32, modifiers: Modifiers, cx: &mut VisualTestContext| {
        cx.simulate_event(ScrollEvent {
            position: at,
            delta: ScrollDelta::Pixels(point(px(0.), px(y))),
            modifiers,
            ..Default::default()
        });
        cx.run_until_parked();
    };

    // ⌘ and the wheel zoom; the wheel alone moves.
    wheel(400., Modifiers::command(), cx);
    let near = zoom(cx).expect("zoomed in");
    assert!(near > 1.);
    wheel(-50., Modifiers::default(), cx);
    assert_eq!((zoom(cx), pan(cx).y), (Some(near), px(-50.)));

    // Dragging moves it with the pointer, until the button is let go.
    cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(
        at + point(px(0.), px(30.)),
        MouseButton::Left,
        Modifiers::default(),
    );
    assert_eq!(pan(cx).y, px(-20.));
    cx.simulate_mouse_up(
        at + point(px(0.), px(30.)),
        MouseButton::Left,
        Modifiers::default(),
    );
    cx.simulate_mouse_move(at, None, Modifiers::default());
    assert_eq!(pan(cx).y, px(-20.));

    // It has the keys from the start.
    cx.simulate_keystrokes("-");
    assert!(zoom(cx).unwrap() < near);
    cx.simulate_keystrokes("0");
    assert_eq!((zoom(cx), pan(cx)), (None, Point::default()));
}

#[gpui_kit::test]
fn the_header_switches_between_diagram_and_code(cx: &mut TestAppContext) {
    let (chat, cx) = Chat::open(cx);
    chat.say("```mermaid\nflowchart LR\n  A --> B\n```\n", cx);
    let diagram = chat.diagrams(cx).remove(0);
    for (tab, code) in [("mermaid-code", true), ("mermaid-diagram", false)] {
        let at = cx.debug_bounds(tab).expect(tab).center();
        cx.simulate_click(at, Modifiers::default());
        chat.settle(cx);
        assert_eq!(diagram.read_with(cx, |d, _| d.show_code), code);
    }
}
