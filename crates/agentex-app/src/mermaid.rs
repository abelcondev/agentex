//! Mermaid diagrams in the chat: a closed ```` ```mermaid ```` block shows as
//! the diagram it describes, with its code one click away.
//!
//! Everything happens on this machine: merman lays the diagram out as SVG and
//! GPUI's own SVG renderer draws it. Nothing of the chat leaves the app. A
//! block that is still being streamed, or that merman can't draw, shows its
//! code.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::component::{
    WindowExt as _,
    text::{MarkdownNode, MarkdownParseContext, markdown_ast},
};
use merman::{
    MermaidEngine, OperationControl, RenderOutput, RenderRequest, Renderer,
    SourcePresentationConfig, SvgEnvironment, SvgRequest,
    svg::{RenderResourcePolicy, SvgOutputProfile, SvgPipeline, TextMeasurementPolicy},
    theme::{ThemeCompiler, ThemeSelection},
};

use super::*;
use crate::icons::Lucide;

/// The name of the markdown nodes this module parses and renders.
const NODE: &str = "mermaid";
/// How tall a diagram gets in the chat before it is scaled down to fit; the
/// enlarged view is for reading those.
const MAX_INLINE_HEIGHT: f32 = 560.;
/// Layout is milliseconds for a real diagram; a pathological one is given up.
const RENDER_TIMEOUT: Duration = Duration::from_secs(5);
/// Laying out nested blocks recurses, and GPUI's background threads have the
/// small stacks of a system pool.
const RENDER_STACK: usize = 8 * 1024 * 1024;
/// GPUI's own limit for a rasterized side, in device pixels.
const MAX_RASTER_SIDE: f32 = 8192.;
/// About 96 MB of pixels: a 3000×2000 diagram at 100% on a Retina screen.
const MAX_RASTER_AREA: f32 = 24_000_000.;
const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 4.;
/// How far "fit" enlarges a diagram smaller than the enlarged view.
const MAX_FIT: f32 = 2.;
const ZOOM_STEP: f32 = 1.25;

/// `view` with its Mermaid blocks drawn as diagrams.
pub(crate) fn text_view(view: &Entity<TextViewState>) -> TextView {
    let owner = view.downgrade();
    TextView::new(view)
        .markdown_block_parser(parse)
        .markdown_block_renderer(NODE, move |node, _, cx| render_block(&owner, node, cx))
}

fn parse(node: &markdown_ast::Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
    let markdown_ast::Node::Code(code) = node else {
        return None;
    };
    if !code.lang.as_deref()?.eq_ignore_ascii_case("mermaid") {
        return None;
    }
    let source = cx.node_source(node)?;
    is_closed(source).then(|| {
        MarkdownNode::new(NODE, ())
            .text(code.value.clone())
            .markdown(source.to_string())
    })
}

/// Whether a fenced block has its closing fence. One without it is still
/// being written, and stays the code block it is.
fn is_closed(block: &str) -> bool {
    // Inside a quote, the lines after the first carry its markers.
    let bare = |line: &str| {
        line.trim_start_matches([' ', '\t', '>'])
            .trim_end()
            .to_string()
    };
    let mut lines = block.lines();
    let Some(open) = lines.next().map(bare) else {
        return false;
    };
    let Some(last) = lines.next_back().map(bare) else {
        return false;
    };
    let Some(mark) = open.chars().next().filter(|c| matches!(c, '`' | '~')) else {
        return false;
    };
    let fence = open.chars().take_while(|c| *c == mark).count();
    last.chars().count() >= fence && last.chars().all(|c| c == mark)
}

/// A laid-out diagram, ready to draw at any size.
struct Drawing {
    svg: ParsedSvg,
    /// Its size at 100%, in logical pixels.
    size: Size<f32>,
}

/// Lays out `source` and prepares it for drawing. Blocking: run it off the
/// main thread. The error is merman's.
fn draw(source: &str, dark: bool, fonts: &SvgRenderer) -> Result<Drawing, String> {
    let svg = layout(source, dark, fonts)?;
    let size = svg_size(&svg).ok_or("the diagram is empty")?;
    let svg = fonts.parse_svg(svg.as_bytes()).map_err(|e| e.to_string())?;
    Ok(Drawing { svg, size })
}

/// `source` as an SVG in the design's colors.
fn layout(source: &str, dark: bool, fonts: &SvgRenderer) -> Result<String, String> {
    let theme = ThemeCompiler::new()
        .compile_json(theme(dark).to_string().as_bytes(), None)
        .map_err(|e| e.to_string())?;
    // Boxes are sized with the font and shaper that draw their text.
    let (measurer, widths) = (fonts.clone(), Mutex::new(HashMap::new()));
    let measure = move |text: &str, style: &merman::svg::TextStyle| {
        let weight = style.font_weight.as_deref().unwrap_or("400");
        let key = (text.to_string(), weight.to_string());
        let mut widths = widths.lock().ok()?;
        // Per pixel of font size, so every size shares the measurement.
        let width = match widths.get(&key) {
            Some(width) => *width,
            None => {
                let font = SvgTextFont {
                    family: style::FONT_SANS,
                    size: 100.,
                    weight,
                    style: "normal",
                };
                let width = f64::from(measurer.measure_text_width(text, &font).ok()?) / 100.;
                widths.insert(key, width);
                width
            }
        };
        Some(width * style.font_size)
    };
    let environment = SvgEnvironment::deterministic()
        .with_text_measurement_policy(TextMeasurementPolicy::line_width_fn(measure))
        .with_resource_policy(RenderResourcePolicy::interactive());
    let request = SvgRequest::default()
        .with_environment(environment)
        .with_native_theme(ThemeSelection::compiled(theme))
        .with_output_profile(SvgOutputProfile::MermaidV12Parity)
        // Labels as SVG text: GPUI's renderer has no HTML.
        .with_pipeline(SvgPipeline::resvg_safe());
    let control = OperationControl::new().with_deadline(RENDER_TIMEOUT);
    let config = SourcePresentationConfig::from_value(serde_json::json!({
        "flowchart": { "wrappingWidth": 260 },
    }));
    let output = Renderer::new()
        .with_presentation_engine(MermaidEngine::new().with_site_config(config))
        .render(RenderRequest::svg(source, control, request))
        .map_err(|e| e.to_string())?;
    match output {
        RenderOutput::Svg(Some(svg)) => Ok(svg.svg().to_string()),
        _ => Err("not a Mermaid diagram".into()),
    }
}

/// The size in the root's `viewBox`.
fn svg_size(svg: &str) -> Option<Size<f32>> {
    let root = &svg[svg.find("<svg")?..];
    let root = &root[..root.find('>')?];
    let view_box = root.split_once("viewBox=\"")?.1.split_once('"')?.0;
    let mut numbers = view_box
        .split([' ', ','])
        .filter(|n| !n.is_empty())
        .map(|n| n.parse::<f32>().ok());
    let (width, height) = (numbers.nth(2)??, numbers.next()??);
    (width >= 1. && height >= 1. && width.is_finite() && height.is_finite())
        .then(|| size(width, height))
}

/// The palette as a merman theme: neutral boxes and lines, hues only where a
/// chart needs to tell series apart. Colors set in a diagram's own source win.
fn theme(dark: bool) -> serde_json::Value {
    let p = style::palette_for(dark);
    // Themes take opaque colors: what `over` at `alpha` looks like here.
    let mix = |over: Hsla, alpha: f32| {
        let (over, under) = (Rgba::from(over), Rgba::from(p.sunken));
        let channel = |o: f32, u: f32| ((u + (o - u) * alpha) * 255.).round() as u8;
        format!(
            "#{:02x}{:02x}{:02x}",
            channel(over.r, under.r),
            channel(over.g, under.g),
            channel(over.b, under.b)
        )
    };
    let series = [
        p.syn_function,
        p.syn_string,
        p.syn_keyword,
        p.syn_type,
        p.danger,
        p.muted,
    ];
    let appearance = if dark { "dark" } else { "light" };
    serde_json::json!({
        "schema_version": 2,
        "default_appearance": appearance,
        "typography": {
            "sans": [style::FONT_SANS, "sans-serif"],
            "mono": [style::FONT_SANS, "sans-serif"],
            "base_size_px": 14,
            "title_weight": 600,
            "label_weight": 400,
        },
        "form": {
            "radius": 6,
            "container_radius": 10,
            "stroke_width": 1,
            "connector_width": 1.25,
            "edge_style": "curved",
            "elevation": "flat",
        },
        "appearances": { appearance: {
            "seed": {
                "canvas": "transparent",
                "surface": mix(if dark { p.bubble } else { p.raised }, 1.),
                "ink": mix(p.ink, 1.),
                "accent": mix(p.muted, 1.),
                "callout": mix(p.ink, 0.12),
            },
            "roles": {
                "surface.container": mix(p.ink, 0.035),
                "stroke.border": mix(p.ink, 0.3),
                "stroke.connector": mix(p.muted, 1.),
                "text.muted": mix(p.muted, 1.),
                "text.callout": mix(p.ink, 1.),
            },
            "data": {
                "ink": series.map(|c| mix(c, 1.)),
                "fill": series.map(|c| mix(c, 0.28)),
                "fill_ink": mix(p.ink, 1.),
            },
        }},
    })
}

/// The diagrams of each text view, by where their block starts in its text.
/// They outlive the rows the chat's list drops while scrolled away, so coming
/// back shows them at once, and go with their view.
#[derive(Default)]
struct Diagrams(HashMap<EntityId, HashMap<usize, Entity<Diagram>>>);

impl Global for Diagrams {}

struct Diagram {
    source: SharedString,
    show_code: bool,
    /// The last result, and whether it was drawn for the dark theme. Kept
    /// while another theme's is on its way.
    drawn: Option<(bool, Result<Arc<Drawing>, SharedString>)>,
    drawing: Option<Task<()>>,
    raster: Entity<Raster>,
}

impl Diagram {
    fn new(source: SharedString, cx: &mut Context<Self>) -> Self {
        Self {
            source,
            show_code: false,
            drawn: None,
            drawing: None,
            raster: cx.new(Raster::new),
        }
    }

    /// The diagram of the block at `start` in `owner`'s text.
    fn at(
        owner: &WeakEntity<TextViewState>,
        start: usize,
        source: &str,
        cx: &mut App,
    ) -> Entity<Self> {
        let id = owner.entity_id();
        let known = cx.try_global::<Diagrams>().and_then(|d| d.0.get(&id));
        let first = known.is_none();
        if let Some(diagram) = known.and_then(|blocks| blocks.get(&start))
            && diagram.read(cx).source == source
        {
            return diagram.clone();
        }
        let diagram = cx.new(|cx| Self::new(source.to_string().into(), cx));
        if first && let Some(owner) = owner.upgrade() {
            cx.observe_release(&owner, move |_, cx| {
                cx.default_global::<Diagrams>().0.remove(&id);
            })
            .detach();
        }
        cx.default_global::<Diagrams>()
            .0
            .entry(id)
            .or_default()
            .insert(start, diagram.clone());
        diagram
    }

    /// Lays the diagram out in the current theme, unless it is already.
    fn ensure_drawn(&mut self, cx: &mut Context<Self>) {
        let dark = cx.theme().is_dark();
        if self.drawing.is_some() || self.drawn.as_ref().is_some_and(|(d, _)| *d == dark) {
            return;
        }
        let (source, fonts) = (self.source.clone(), cx.svg_renderer());
        let work = cx.background_spawn(async move {
            std::thread::Builder::new()
                .name("mermaid".into())
                .stack_size(RENDER_STACK)
                .spawn(move || draw(&source, dark, &fonts))
                .map_err(|e| e.to_string())?
                .join()
                .unwrap_or_else(|_| Err("the renderer crashed".into()))
        });
        self.drawing = Some(cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                this.drawing = None;
                this.drawn = Some((dark, result.map(Arc::new).map_err(SharedString::from)));
                cx.refresh_windows();
            })
            .ok();
        }));
    }

    fn drawing(&self) -> Option<&Arc<Drawing>> {
        self.drawn.as_ref()?.1.as_ref().ok()
    }

    fn error(&self) -> Option<&SharedString> {
        self.drawn.as_ref()?.1.as_ref().err()
    }
}

/// A drawing's pixels at the size it was last shown at. A new size is drawn
/// in the background while the previous pixels stand in, scaled.
struct Raster {
    image: Option<Arc<RenderImage>>,
    /// The drawing and size `image` is of.
    of: Option<(Arc<Drawing>, Size<DevicePixels>)>,
    task: Option<Task<()>>,
}

impl Raster {
    fn new(cx: &mut Context<Self>) -> Self {
        // GPUI keeps an image's texture until told otherwise.
        cx.on_release(|this, cx| {
            if let Some(image) = this.image.take() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        Self {
            image: None,
            of: None,
            task: None,
        }
    }

    /// The pixels to show `drawing` with `scale` device pixels per unit.
    fn request(
        &mut self,
        drawing: &Arc<Drawing>,
        scale: f32,
        cx: &mut Context<Self>,
    ) -> Option<Arc<RenderImage>> {
        let target = raster_size(drawing.size, scale);
        let current = self
            .of
            .as_ref()
            .is_some_and(|(of, size)| Arc::ptr_eq(of, drawing) && *size == target);
        // One at a time: a drag of the window's edge asks for many sizes, and
        // the next frame asks again for the one that counts.
        if !current && self.task.is_none() {
            let (fonts, drawing) = (cx.svg_renderer(), drawing.clone());
            let work = cx.background_spawn(async move {
                let image = fonts.render_parsed(&drawing.svg, SvgSize::Size(target));
                (drawing, image.ok())
            });
            self.task = Some(cx.spawn(async move |this, cx| {
                let (drawing, image) = work.await;
                this.update(cx, |this, cx| {
                    this.task = None;
                    this.of = Some((drawing, target));
                    if let Some(old) = std::mem::replace(&mut this.image, image) {
                        cx.drop_image(old, None);
                    }
                    cx.refresh_windows();
                })
                .ok();
            }));
        }
        self.image.clone()
    }
}

/// `natural` at `scale`, within what is reasonable to rasterize.
fn raster_size(natural: Size<f32>, scale: f32) -> Size<DevicePixels> {
    let scale = scale
        .min(MAX_RASTER_SIDE / natural.width.max(natural.height))
        .min((MAX_RASTER_AREA / (natural.width * natural.height)).sqrt());
    let side = |length: f32| DevicePixels(((length * scale).round() as i32).max(1));
    size(side(natural.width), side(natural.height))
}

/// Where `drawing` goes at `zoom`, centered on `center`.
fn picture_bounds(drawing: &Drawing, center: Point<Pixels>, zoom: f32) -> Bounds<Pixels> {
    Bounds::centered_at(
        center,
        size(
            px(drawing.size.width * zoom),
            px(drawing.size.height * zoom),
        ),
    )
}

fn render_block(
    owner: &WeakEntity<TextViewState>,
    node: &MarkdownNode,
    cx: &mut App,
) -> AnyElement {
    let start = node.source_range().map_or(0, |r| r.start);
    let entity = Diagram::at(owner, start, node.as_text(), cx);
    entity.update(cx, |d, cx| d.ensure_drawn(cx));
    let p = style::palette(cx);
    let diagram = entity.read(cx);
    let drawing = diagram.drawing().cloned();
    let failed = diagram.error().cloned();
    let shown = drawing.filter(|_| !diagram.show_code);
    let source = diagram.source.clone();
    let has_drawing = diagram.drawing().is_some();

    let tab = |id: &'static str, label: &'static str, code: bool, on: bool| {
        let entity = entity.clone();
        div()
            .id(id)
            .debug_selector(|| format!("mermaid-{id}"))
            .px_2()
            .py(px(2.))
            .rounded(style::RADIUS_XS)
            .type_style(style::LABEL)
            .text_color(if on { p.ink } else { p.muted })
            .when(on, |d| d.bg(p.selected))
            .when(!on, |d| d.cursor_pointer().hover(|s| s.text_color(p.ink)))
            .child(label)
            .on_click(move |_, window, cx| {
                entity.update(cx, |d, _| d.show_code = code);
                window.refresh();
            })
    };
    let header = h_flex()
        .w_full()
        .h(px(36.))
        .px_2()
        .gap_1()
        .items_center()
        .when(has_drawing, |row| {
            row.child(tab("diagram", "Diagram", false, shown.is_some()))
                .child(tab("code", "Code", true, shown.is_none()))
        })
        .when_some(failed, |row, error| {
            row.child(
                div()
                    .id("error")
                    .px_2()
                    .min_w_0()
                    .truncate()
                    .type_style(style::CAPTION)
                    .text_color(p.muted)
                    .child(format!("Can't draw this diagram: {}", first_line(&error)))
                    .tooltip(move |window, cx| Tooltip::new(error.clone()).build(window, cx)),
            )
        })
        .child(div().flex_1())
        .child(
            sidebar::icon_button("copy", IconName::Copy, "Copy code")
                .size(style::ROW_BUTTON)
                .rounded(style::RADIUS_SM)
                .on_click({
                    let source = source.clone();
                    move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(source.to_string()))
                    }
                }),
        )
        .when(has_drawing, |row| {
            let entity = entity.clone();
            row.child(
                sidebar::icon_button("enlarge", Lucide::Maximize2, "Enlarge")
                    .size(style::ROW_BUTTON)
                    .rounded(style::RADIUS_SM)
                    .on_click(move |_, window, cx| {
                        open_viewer(&entity, window, cx);
                    }),
            )
        });

    let id = ElementId::from((
        ElementId::from(("mermaid", owner.entity_id())),
        start.to_string(),
    ));
    let body = match shown {
        Some(drawing) => {
            let raster = diagram.raster.clone();
            div()
                .id("picture")
                .w_full()
                .px_3()
                .pb_3()
                .cursor_pointer()
                .child(Picture { drawing, raster })
                .on_click({
                    let entity = entity.clone();
                    move |_, window, cx| {
                        open_viewer(&entity, window, cx);
                    }
                })
                .into_any_element()
        }
        None => code_view(&source, &p).into_any_element(),
    };
    v_flex()
        .id(id)
        .w_full()
        .min_w_0()
        .bg(p.sunken)
        .border_1()
        .border_color(p.hairline)
        .rounded(style::RADIUS_MD)
        .overflow_hidden()
        .child(header)
        .child(body)
        .into_any_element()
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

/// The block as any other code block, inside the frame this module draws.
fn code_view(source: &str, p: &Palette) -> TextView {
    let mut flush = StyleRefinement::default()
        .pt(px(4.))
        .border_0()
        .bg(gpui_kit::transparent_black());
    flush.text.font_family = Some(crate::fonts::mono().into());
    TextView::markdown("source", side::fenced(Path::new("code.mermaid"), source))
        .style(style::text_view_style(p).code_block(flush))
        // Replaces the language label: the block's header has its controls.
        .code_block_actions(|_, _, _| Empty)
        .selectable(true)
}

/// A diagram in the chat: its own size, or as much of it as fits the column.
struct Picture {
    drawing: Arc<Drawing>,
    raster: Entity<Raster>,
}

/// How much a diagram of `natural` size is scaled in a column of `width`.
fn inline_zoom(natural: Size<f32>, width: f32) -> f32 {
    (width / natural.width)
        .min(MAX_INLINE_HEIGHT / natural.height)
        .min(1.)
}

impl Element for Picture {
    type RequestLayoutState = ();
    type PrepaintState = Option<Arc<RenderImage>>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        _: &mut App,
    ) -> (LayoutId, ()) {
        let natural = self.drawing.size;
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        let layout = window.request_measured_layout(style, move |known, available, _, _| {
            let width = known.width.unwrap_or(match available.width {
                AvailableSpace::Definite(width) => width,
                _ => px(natural.width),
            });
            let zoom = inline_zoom(natural, f32::from(width));
            size(width, px(natural.height * zoom))
        });
        (layout, ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let zoom = inline_zoom(self.drawing.size, f32::from(bounds.size.width));
        let scale = zoom * window.scale_factor();
        self.raster
            .update(cx, |r, cx| r.request(&self.drawing, scale, cx))
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        image: &mut Self::PrepaintState,
        window: &mut Window,
        _: &mut App,
    ) {
        if let Some(image) = image.take() {
            let zoom = inline_zoom(self.drawing.size, f32::from(bounds.size.width));
            let at = picture_bounds(&self.drawing, bounds.center(), zoom);
            window
                .paint_image(at, at, Corners::default(), image, 0, false)
                .ok();
        }
    }
}

/// Opens `diagram` over the window, to zoom into and move around.
fn open_viewer(diagram: &Entity<Diagram>, window: &mut Window, cx: &mut App) -> Entity<Viewer> {
    let viewer = cx.new(|cx| Viewer::new(diagram.clone(), cx));
    let focus = viewer.read(cx).focus.clone();
    let shown = viewer.clone();
    window.open_dialog(cx, move |dialog, window, _| {
        let viewport = window.viewport_size();
        dialog
            .centered()
            .width((viewport.width - px(64.)).max(px(320.)))
            .close_button(false)
            .overlay(true)
            .overlay_closable(true)
            .keyboard(true)
            .p_3()
            .child(
                div()
                    .w_full()
                    .h((viewport.height - px(96.)).max(px(240.)))
                    .child(shown.clone()),
            )
    });
    // The dialog takes the focus as it opens; the zoom keys need it here.
    window.on_next_frame(move |window, cx| focus.focus(window, cx));
    viewer
}

/// The enlarged view of a diagram.
struct Viewer {
    diagram: Entity<Diagram>,
    raster: Entity<Raster>,
    focus: FocusHandle,
    /// `None` fits the diagram to the view, whatever its size.
    zoom: Option<f32>,
    /// The diagram's center from the view's.
    pan: Point<Pixels>,
    /// Where the canvas was last drawn.
    bounds: Bounds<Pixels>,
    /// The pointer, while it drags the diagram.
    drag: Option<Point<Pixels>>,
}

impl Viewer {
    fn new(diagram: Entity<Diagram>, cx: &mut Context<Self>) -> Self {
        Self {
            diagram,
            raster: cx.new(Raster::new),
            focus: cx.focus_handle(),
            zoom: None,
            pan: Point::default(),
            bounds: Bounds::default(),
            drag: None,
        }
    }

    fn natural(&self, cx: &App) -> Option<Size<f32>> {
        self.diagram.read(cx).drawing().map(|d| d.size)
    }

    /// The zoom that shows all of a diagram of `natural` size.
    fn fit(&self, natural: Size<f32>) -> f32 {
        let view = self.bounds.size;
        (f32::from(view.width) / natural.width)
            .min(f32::from(view.height) / natural.height)
            .clamp(0.01, MAX_FIT)
    }

    /// Zooms to `zoom` keeping what is under `at` where it is.
    fn zoom_to(&mut self, zoom: f32, at: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(natural) = self.natural(cx) else {
            return;
        };
        let fit = self.fit(natural);
        let from = self.zoom.unwrap_or(fit);
        let to = zoom.clamp(MIN_ZOOM.min(fit), MAX_ZOOM);
        let at = at - self.bounds.center();
        self.pan = at - (at - self.pan) * (to / from);
        self.zoom = Some(to);
        self.move_by(Point::default(), cx);
    }

    /// Zooms by `factor` around the middle of the view.
    fn zoom_by(&mut self, factor: f32, cx: &mut Context<Self>) {
        if let Some(natural) = self.natural(cx) {
            let zoom = self.zoom.unwrap_or_else(|| self.fit(natural));
            self.zoom_to(zoom * factor, self.bounds.center(), cx);
        }
    }

    fn fit_view(&mut self, cx: &mut Context<Self>) {
        self.zoom = None;
        self.pan = Point::default();
        cx.notify();
    }

    /// Moves the diagram, never past its own edges.
    fn move_by(&mut self, delta: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(natural) = self.natural(cx) else {
            return;
        };
        let zoom = self.zoom.unwrap_or_else(|| self.fit(natural));
        let within = |pan: Pixels, length: f32, view: Pixels| {
            let slack = ((px(length * zoom) - view) / 2.).max(px(0.));
            pan.clamp(-slack, slack)
        };
        let pan = self.pan + delta;
        self.pan = point(
            within(pan.x, natural.width, self.bounds.size.width),
            within(pan.y, natural.height, self.bounds.size.height),
        );
        cx.notify();
    }

    fn on_scroll(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(px(20.));
        if event.modifiers.platform || event.modifiers.control {
            if let Some(natural) = self.natural(cx) {
                let zoom = self.zoom.unwrap_or_else(|| self.fit(natural));
                let factor = (f32::from(delta.y) / 200.).exp();
                self.zoom_to(zoom * factor, event.position, cx);
            }
        } else {
            self.move_by(delta, cx);
        }
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "+" | "=" => self.zoom_by(ZOOM_STEP, cx),
            "-" => self.zoom_by(1. / ZOOM_STEP, cx),
            "0" => self.fit_view(cx),
            _ => return,
        }
        cx.stop_propagation();
    }
}

impl Render for Viewer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The theme can change while it is open.
        self.diagram.update(cx, |d, cx| d.ensure_drawn(cx));
        let p = style::palette(cx);
        let drawing = self.diagram.read(cx).drawing().cloned();
        let zoom = drawing
            .as_ref()
            .map(|d| self.zoom.unwrap_or_else(|| self.fit(d.size)));
        let (pan, raster, viewer) = (self.pan, self.raster.clone(), cx.entity());
        let fixed = self.zoom;
        let picture = drawing.map(|drawing| {
            canvas(
                move |bounds, window, cx| {
                    let zoom = viewer.update(cx, |this, _| {
                        if this.bounds != bounds {
                            this.bounds = bounds;
                            // The zoom shown above was for the old size.
                            window.on_next_frame(|window, _| window.refresh());
                        }
                        fixed.unwrap_or_else(|| this.fit(drawing.size))
                    });
                    let scale = zoom * window.scale_factor();
                    let image = raster.update(cx, |r, cx| r.request(&drawing, scale, cx));
                    (picture_bounds(&drawing, bounds.center() + pan, zoom), image)
                },
                |bounds, (at, image), window, _| {
                    if let Some(image) = image {
                        window
                            .paint_image(bounds, at, Corners::default(), image, 0, false)
                            .ok();
                    }
                },
            )
            .size_full()
        });

        v_flex()
            .key_context("MermaidViewer")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event, _, cx| this.on_key(event, cx)))
            .size_full()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .type_style(style::TITLE)
                            .text_color(p.ink)
                            .child("Diagram"),
                    )
                    .child(
                        sidebar::icon_button("zoom-out", Lucide::Minus, "Zoom out (−)")
                            .tab_stop(false)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.zoom_by(1. / ZOOM_STEP, cx);
                            })),
                    )
                    .child(
                        div()
                            .id("zoom")
                            .w(px(48.))
                            .text_center()
                            .type_style(style::LABEL)
                            .text_color(p.muted)
                            .children(zoom.map(|z| format!("{:.0}%", z * 100.))),
                    )
                    .child(
                        sidebar::icon_button("zoom-in", Lucide::Plus, "Zoom in (+)")
                            .tab_stop(false)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.zoom_by(ZOOM_STEP, cx);
                            })),
                    )
                    .child(
                        sidebar::icon_button("zoom-fit", Lucide::Scan, "Fit to view (0)")
                            .tab_stop(false)
                            .on_click(cx.listener(|this, _, _, cx| this.fit_view(cx))),
                    )
                    .child(
                        sidebar::icon_button("viewer-close", IconName::Close, "Close (Esc)")
                            .tab_stop(false)
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
            )
            .child(
                div()
                    .id("canvas")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .bg(p.sunken)
                    .border_1()
                    .border_color(p.hairline)
                    .rounded(style::RADIUS_MD)
                    .cursor(if self.drag.is_some() {
                        CursorStyle::ClosedHand
                    } else {
                        CursorStyle::OpenHand
                    })
                    .on_scroll(cx.listener(|this, event, _, cx| this.on_scroll(event, cx)))
                    .on_pinch(cx.listener(|this, event: &PinchEvent, _, cx| {
                        if let Some(natural) = this.natural(cx) {
                            let zoom = this.zoom.unwrap_or_else(|| this.fit(natural));
                            this.zoom_to(zoom * (1. + event.delta), event.position, cx);
                        }
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                            this.drag = Some(event.position);
                            cx.notify();
                        }),
                    )
                    .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                        if event.pressed_button != Some(MouseButton::Left) {
                            this.drag = None;
                        }
                        if let Some(from) = this.drag.replace(event.position) {
                            this.move_by(event.position - from, cx);
                        } else {
                            this.drag = None;
                        }
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.drag = None;
                            cx.notify();
                        }),
                    )
                    .children(picture),
            )
    }
}

#[cfg(test)]
impl Diagram {
    /// The diagrams `view` has shown, in the order of its text.
    fn all(view: &Entity<TextViewState>, cx: &App) -> Vec<Entity<Self>> {
        let blocks = cx
            .try_global::<Diagrams>()
            .and_then(|d| d.0.get(&view.entity_id()));
        let mut blocks: Vec<_> = blocks.into_iter().flatten().collect();
        blocks.sort_by_key(|(start, _)| **start);
        blocks.into_iter().map(|(_, d)| d.clone()).collect()
    }
}

#[cfg(test)]
mod tests;
