mod normalize;

use std::{
    collections::{HashMap, VecDeque, hash_map::DefaultHasher},
    hash::{Hash, Hasher},
    sync::{Arc, LazyLock, Mutex},
};

use gpui_kit::{
    AnyElement, App, Entity, Image, ImageFormat, InteractiveElement as _, IntoElement, ObjectFit,
    ParentElement as _, Role, StatefulInteractiveElement as _, Styled as _, StyledImage as _,
    WeakEntity, Window,
    base::{
        InlineElement, InlineRenderContext, MarkdownNode, MarkdownParseContext, MarkdownPlugin,
        TestSupportExt as _, TextViewState, markdown_ast::Node,
    },
    div, img, px, rgb,
};
use latex_rust::{Color, Dim, MathFont, MathStyle, SvgOptions};

static MATH_FONT: LazyLock<Result<MathFont, String>> =
    LazyLock::new(|| MathFont::stix_two_math().map_err(|error| error.to_string()));

#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub enum MathMode {
    Inline,
    Block,
}

#[derive(Clone)]
enum MathImage {
    Svg {
        image: Arc<Image>,
        width: f32,
        height: f32,
        baseline: f32,
    },
    /// Valid math whose rendered box has zero width or zero height (e.g. `{}`,
    /// `\quad`, `\strut`, `\label{...}`, `\nonumber`). Rendered as a spacer instead
    /// of failing with an image-dimension error.
    Empty {
        width: f32,
        height: f32,
        baseline: f32,
    },
}

#[derive(Clone)]
enum RenderState {
    Pending,
    Ready(MathImage),
    Failed(String),
}

#[derive(Default)]
struct RenderCache {
    entries: HashMap<String, RenderState>,
    queue: VecDeque<String>,
    active: bool,
}

#[derive(Clone)]
pub struct MathPlugin {
    mode: MathMode,
    cache: Arc<Mutex<RenderCache>>,
    document: WeakEntity<TextViewState>,
}

impl MathPlugin {
    pub fn inline(document: &Entity<TextViewState>) -> Self {
        Self::new(MathMode::Inline, document)
    }

    pub fn block(document: &Entity<TextViewState>) -> Self {
        Self::new(MathMode::Block, document)
    }

    fn new(mode: MathMode, document: &Entity<TextViewState>) -> Self {
        Self {
            mode,
            cache: Arc::default(),
            document: document.downgrade(),
        }
    }

    fn request_render(&self, source: &str, cx: &mut App) -> RenderState {
        {
            let mut cache = self.cache.lock().unwrap();
            if let Some(state) = cache.entries.get(source) {
                return state.clone();
            }
            cache
                .entries
                .insert(source.to_string(), RenderState::Pending);
            cache.queue.push_back(source.to_string());
            if cache.active {
                return RenderState::Pending;
            }
            cache.active = true;
        }

        let cache = Arc::downgrade(&self.cache);
        let document = self.document.clone();
        let mode = self.mode;
        // Start outside layout, with one background conversion at a time per plugin.
        cx.defer(move |cx| {
            cx.spawn(async move |cx| {
                loop {
                    if document.upgrade().is_none() {
                        return;
                    }
                    let source = {
                        let Some(cache) = cache.upgrade() else { return };
                        let mut cache = cache.lock().unwrap();
                        let Some(source) = cache.queue.pop_front() else {
                            cache.active = false;
                            return;
                        };
                        source
                    };
                    let (source, result) = cx
                        .background_executor()
                        .spawn(async move {
                            let result = render_math(&source, mode);
                            (source, result)
                        })
                        .await;
                    let state = match result {
                        Ok(image) => RenderState::Ready(image),
                        Err(error) => RenderState::Failed(format!("latex-rust: {error}")),
                    };
                    let Some(cache) = cache.upgrade() else { return };
                    cache.lock().unwrap().entries.insert(source, state);
                    if document
                        .update(cx, |document, cx| document.invalidate_inline_layout(cx))
                        .is_err()
                    {
                        return;
                    }
                }
            })
            .detach();
        });
        RenderState::Pending
    }
}

impl MarkdownPlugin for MathPlugin {
    fn name(&self) -> &str {
        match self.mode {
            MathMode::Inline => "rockstar-inline-math",
            MathMode::Block => "rockstar-block-math",
        }
    }

    fn is_block(&self) -> bool {
        matches!(self.mode, MathMode::Block)
    }

    fn parse(&self, node: &Node, cx: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let source = match (self.mode, node) {
            (MathMode::Inline, Node::InlineMath(math)) => &math.value,
            (MathMode::Block, Node::Math(math)) => &math.value,
            (MathMode::Block, Node::Code(code))
                if matches!(code.lang.as_deref(), Some("math" | "latex")) =>
            {
                &code.value
            }
            _ => return None,
        };
        let original = cx.node_source(node).unwrap_or(source).to_string();
        Some(
            MarkdownNode::new(self.name(), source.clone())
                .text(original.clone())
                .markdown(original),
        )
    }

    fn render(&self, node: &MarkdownNode, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let source = node.data::<String>().expect("math source");
        let elem_hash = math_element_hash(self.mode, source, node.source_range());
        match self.request_render(source, cx) {
            RenderState::Ready(MathImage::Svg {
                image,
                width,
                height,
                ..
            }) => {
                let original = node.as_text().to_string();
                let label = format!("block:{source}");
                div()
                    .id(("math-block", elem_hash))
                    .role(Role::Math)
                    .test_support()
                    .aria_label(label)
                    .w_full()
                    .flex()
                    .justify_center()
                    .py_3()
                    .child(
                        img(image)
                            .w_full()
                            .max_w(px(width))
                            .aspect_ratio(width / height)
                            .object_fit(ObjectFit::Contain)
                            .with_fallback(move || {
                                fallback(
                                    elem_hash,
                                    &original,
                                    Some("image decoding failed"),
                                )
                            }),
                    )
                    .into_any_element()
            }
            RenderState::Ready(MathImage::Empty { width, height, .. }) => {
                let label = format!("block:{source}");
                div()
                    .id(("math-block", elem_hash))
                    .role(Role::Math)
                    .test_support()
                    .aria_label(label)
                    .w_full()
                    .flex()
                    .justify_center()
                    .py_1()
                    .child(div().w(px(width.max(1.0))).h(px(height.max(1.0))))
                    .into_any_element()
            }
            RenderState::Pending => fallback(elem_hash, node.as_text(), None),
            RenderState::Failed(error) => fallback(elem_hash, node.as_text(), Some(&error)),
        }
    }

    fn render_inline(
        &self,
        node: &MarkdownNode,
        context: &InlineRenderContext,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<InlineElement> {
        let source = node.data::<String>()?;
        let elem_hash = math_element_hash(self.mode, source, node.source_range());
        match self.request_render(source, cx) {
            RenderState::Ready(MathImage::Svg {
                image,
                width,
                height,
                baseline,
            }) => {
                let scale = f32::from(context.font_size()) / 16.0;
                let original = node.as_text().to_string();
                let label = format!("inline:{source}");
                Some(
                    InlineElement::new(
                        div()
                            .id(("math-inline", elem_hash))
                            .role(Role::Math)
                            .test_support()
                            .aria_label(label)
                            .w(px(width * scale))
                            .h(px(height * scale))
                            .child(
                                img(image)
                                    .w(px(width * scale))
                                    .h(px(height * scale))
                                    .object_fit(ObjectFit::Contain)
                                    .with_fallback(move || {
                                        fallback(
                                            elem_hash,
                                            &original,
                                            Some("image decoding failed"),
                                        )
                                    }),
                            ),
                    )
                    .with_baseline(px(baseline * scale)),
                )
            }
            RenderState::Ready(MathImage::Empty {
                width,
                height,
                baseline,
            }) => {
                let scale = f32::from(context.font_size()) / 16.0;
                let label = format!("inline:{source}");
                Some(
                    InlineElement::new(
                        div()
                            .id(("math-inline", elem_hash))
                            .role(Role::Math)
                            .test_support()
                            .aria_label(label)
                            .w(px((width * scale).max(1.0)))
                            .h(px((height * scale).max(1.0))),
                    )
                    .with_baseline(px(baseline * scale)),
                )
            }
            RenderState::Pending => None,
            RenderState::Failed(error) => Some(InlineElement::new(fallback(
                elem_hash,
                node.as_text(),
                Some(&error),
            ))),
        }
    }
}

fn math_element_hash(
    mode: MathMode,
    source: &str,
    range: Option<std::ops::Range<usize>>,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    mode.hash(&mut hasher);
    source.hash(&mut hasher);
    range.hash(&mut hasher);
    hasher.finish()
}

/// Render a math expression into an SVG string and normalized AST gold representation.
/// Exposed for integration/E2E verification of silent-misrendering invariants.
pub fn render_math_svg_with_ast(
    source: &str,
    mode: MathMode,
) -> Result<(String, Option<String>), String> {
    let normalized = normalize::normalize_latex(source);
    if normalized.is_empty() {
        return Ok((String::new(), None));
    }
    let font = MATH_FONT.as_ref().map_err(Clone::clone)?;
    let options = SvgOptions {
        color: Color::rgb(0x18, 0x18, 0x1b),
        display: matches!(mode, MathMode::Block),
        ..Default::default()
    };
    let style = match mode {
        MathMode::Inline => MathStyle::Text,
        MathMode::Block => MathStyle::Display,
    };
    let ast = latex_rust::parse(&normalized).map_err(|error| error.to_string())?;
    let gold = ast.gold();
    let layout = latex_rust::layout_with_em_size_pt(&ast, font, style, &options.font_size_pt)
        .map_err(|error| error.to_string())?;
    let em_px = &options.font_size_pt * &Dim::ratio(4, 3);
    let width = f32::from_bits((&layout.width * &em_px).to_ieee32_bits());
    let height = f32::from_bits(((&layout.height + &layout.depth) * &em_px).to_ieee32_bits());
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return Ok((gold, None));
    }
    let svg = latex_rust::render_svg(&layout, font, &options).map_err(|error| error.to_string())?;
    let svg = ensure_gpui_rasterizable_svg(svg, width, height);
    Ok((gold, Some(svg)))
}

fn render_math(source: &str, mode: MathMode) -> Result<MathImage, String> {
    let normalized = normalize::normalize_latex(source);
    if normalized.is_empty() {
        return Ok(MathImage::Empty {
            width: 0.0,
            height: 0.0,
            baseline: 0.0,
        });
    }
    let font = MATH_FONT.as_ref().map_err(Clone::clone)?;
    let options = SvgOptions {
        color: Color::rgb(0x18, 0x18, 0x1b),
        display: matches!(mode, MathMode::Block),
        ..Default::default()
    };
    let style = match mode {
        MathMode::Inline => MathStyle::Text,
        MathMode::Block => MathStyle::Display,
    };
    let ast = latex_rust::parse(&normalized).map_err(|error| error.to_string())?;
    let layout = latex_rust::layout_with_em_size_pt(&ast, font, style, &options.font_size_pt)
        .map_err(|error| error.to_string())?;
    // SVG uses points; GPUI uses logical pixels at 96 dpi (12 pt = 16 px).
    let em_px = &options.font_size_pt * &Dim::ratio(4, 3);
    let width = f32::from_bits((&layout.width * &em_px).to_ieee32_bits());
    let height = f32::from_bits(((&layout.height + &layout.depth) * &em_px).to_ieee32_bits());
    let baseline = f32::from_bits((&layout.height * &em_px).to_ieee32_bits());
    if !width.is_finite() || !height.is_finite() || !baseline.is_finite() {
        return Err("invalid image dimensions".into());
    }
    if width <= 0.0 || height <= 0.0 {
        let clamped_h = height.max(0.0);
        return Ok(MathImage::Empty {
            width: width.max(0.0),
            height: clamped_h,
            baseline: baseline.clamp(0.0, clamped_h),
        });
    }
    let svg = latex_rust::render_svg(&layout, font, &options).map_err(|error| error.to_string())?;
    let (svg, padded_height) = pad_svg_for_gpui_limits(svg, width, height);
    Ok(MathImage::Svg {
        image: Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes())),
        width,
        height: padded_height,
        baseline: baseline.clamp(0.0, padded_height),
    })
}

fn ensure_gpui_rasterizable_svg(svg: String, width_px: f32, height_px: f32) -> String {
    pad_svg_for_gpui_limits(svg, width_px, height_px).0
}

/// GPUI's `SvgRenderer` scales by `SMOOTH_SVG_SCALE_FACTOR = 2.0` and caps the
/// pixmap at `MAX_SIZE = 8192px`. For extremely wide single-line formulas,
/// scaling down `width` can shrink `height` below 1px, causing `usvg::Error::InvalidSize`.
/// Ensure `height` stays large enough to remain >= 2px after downscaling.
fn pad_svg_for_gpui_limits(svg: String, width_px: f32, height_px: f32) -> (String, f32) {
    let min_height_px = (width_px / 4096.0).max(1.0);
    if height_px >= min_height_px {
        return (svg, height_px);
    }
    let new_h_px = min_height_px.ceil();
    let new_h_pt = new_h_px * 0.75;
    let w_pt = width_px * 0.75;
    if let Some(tag_start) = svg.find("<svg ")
        && let Some(tag_end_rel) = svg[tag_start..].find('>')
    {
        let tag_end = tag_start + tag_end_rel + 1;
        let replacement = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w_pt:.4}pt" height="{new_h_pt:.4}pt" viewBox="0 0 {w_pt:.4} {new_h_pt:.4}">"#
        );
        let mut patched = String::with_capacity(svg.len() + 32);
        patched.push_str(&svg[..tag_start]);
        patched.push_str(&replacement);
        patched.push_str(&svg[tag_end..]);
        return (patched, new_h_px);
    }
    (svg, height_px)
}

fn fallback(elem_hash: u64, source: &str, error: Option<&str>) -> AnyElement {
    let element = div()
        .id(("math-fallback", elem_hash))
        .font_family("DejaVu Sans Mono")
        .text_size(px(14.0))
        .child(source.to_string());
    if let Some(error) = error {
        element
            .role(Role::Alert)
            .test_support()
            .aria_label(format!("math-error:{error}:{source}"))
            .child(div().text_color(rgb(0xb42318)).child(error.to_string()))
            .into_any_element()
    } else {
        element.into_any_element()
    }
}
