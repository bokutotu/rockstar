//! Single-pass GPUI Element rendering text, overlays, cursor, gutter, and scrollbars in lockstep.
use std::{ops::Range, sync::LazyLock};

use gpui_kit::{
    App, Bounds, ContentMask, CursorStyle, Element, ElementId, ElementInputHandler, Entity, Font,
    FontFallbacks, GlobalElementId, Hitbox, HitboxBehavior, Hsla, IntoElement, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollEvent,
    ShapedLine, SharedString, Style, TextAlign, TextRun, UnderlineStyle, Window,
    component::ActiveTheme as _, fill, outline, point, px, relative, size,
};

use super::{
    GUTTER_CHANGE_BAR_GAP, GUTTER_CHANGE_BAR_WIDTH, GUTTER_CHANGE_STRIP_WIDTH, GUTTER_PADDING_X,
    SCROLLBAR_MIN_THUMB, SCROLLBAR_THICKNESS, SCROLLBAR_THUMB_THICKNESS, TEXT_PADDING_LEFT,
    TEXT_PADDING_RIGHT, TEXT_PADDING_Y, cache::GutterTone, highlight::LineDecorations,
};
use crate::{
    file_view::{FileView, git_gutter::LineGitChange, vim::next},
    mode::Mode,
};

const EDITOR_LINE_HEIGHT_FACTOR: f32 = 1.5;

static FONT_FALLBACKS: LazyLock<FontFallbacks> = LazyLock::new(|| {
    FontFallbacks::from_fonts(vec![
        "Noto Sans CJK JP".into(),
        "Noto Color Emoji".into(),
    ])
});

#[derive(Clone, Copy)]
struct PaintPalette {
    editor_bg: Hsla,
    gutter_bg: Hsla,
    active_line_bg: Option<Hsla>,
    guide_color: Hsla,
    foreground: Hsla,
    caret_color: Hsla,
    scrollbar_color: Hsla,
    branch_change_color: Hsla,
    uncommitted_change_color: Hsla,
}

pub(crate) struct SourceSurfaceElement {
    view: Entity<FileView>,
}

impl SourceSurfaceElement {
    pub(crate) fn new(view: Entity<FileView>) -> Self {
        Self { view }
    }
}

impl IntoElement for SourceSurfaceElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

pub(crate) struct PreparedRow {
    y: Pixels,
    lens_y: Option<Pixels>,
    body_shaped: ShapedLine,
    lens_shaped: Option<ShapedLine>,
    gutter_shaped: ShapedLine,
    git_change: LineGitChange,
}

pub(crate) struct SurfacePrepaint {
    surface_hitbox: Hitbox,
    lens_hitboxes: Vec<(Bounds<Pixels>, usize)>,
    palette: PaintPalette,
    font: Font,
    font_size: Pixels,
    line_height: Pixels,
    text_origin_x: Pixels,
    gutter_bounds: Bounds<Pixels>,
    text_bounds: Bounds<Pixels>,
    rows: Vec<PreparedRow>,
    diff: Option<super::diff::DiffOverlay>,
    selection_quads: Vec<(Bounds<Pixels>, Hsla)>,
    indent_guides: Vec<Bounds<Pixels>>,
    current_row_y: Option<Pixels>,
    cursor_rect: Option<Bounds<Pixels>>,
    cursor_is_block: bool,
    cursor_active: bool,
    cursor_glyph: Option<ShapedLine>,
    preedit_origin: Option<Point<Pixels>>,
    preedit_shaped: Option<ShapedLine>,
    v_track: Option<Bounds<Pixels>>,
    v_thumb: Option<Bounds<Pixels>>,
    h_track: Option<Bounds<Pixels>>,
    h_thumb: Option<Bounds<Pixels>>,
}

impl Element for SourceSurfaceElement {
    type RequestLayoutState = ();
    type PrepaintState = SurfacePrepaint;

    fn id(&self) -> Option<ElementId> {
        Some("file-surface".into())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui_kit::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        style.flex_grow = 1.0;
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui_kit::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let (
            font,
            font_size,
            line_height,
            foreground,
            muted_foreground,
            diagnostic_colors,
            highlight_theme,
            selection_color,
            search_color,
            doc_highlight_color,
            palette,
        ) = {
            let theme = cx.theme();
            let font = Font {
                family: theme.mono_font_family.clone(),
                fallbacks: Some(FONT_FALLBACKS.clone()),
                ..Default::default()
            };
            let font_size = theme.mono_font_size;
            let line_height = px((f32::from(font_size) * EDITOR_LINE_HEIGHT_FACTOR)
                .round()
                .max(1.));
            let foreground = theme.foreground;
            let editor_bg = theme
                .highlight_theme
                .style
                .editor_background
                .unwrap_or(theme.background);
            let gutter_bg = theme
                .highlight_theme
                .style
                .editor_gutter_background
                .unwrap_or(editor_bg);
            let active_line_bg = theme.highlight_theme.style.editor_active_line;
            let muted_foreground = theme.muted_foreground;
            let diagnostic_colors = (
                theme.highlight_theme.style.status.error(cx),
                theme.highlight_theme.style.status.warning(cx),
                theme.highlight_theme.style.status.info(cx),
                theme.highlight_theme.style.status.hint(cx),
            );
            let highlight_theme = theme.highlight_theme.clone();
            let selection_color = theme.selection;
            let search_color = theme.selection.opacity(0.65);
            let doc_highlight_color = theme.accent.opacity(0.45);
            let palette = PaintPalette {
                editor_bg,
                gutter_bg,
                active_line_bg,
                guide_color: theme.border.opacity(0.6),
                foreground,
                caret_color: theme.caret,
                scrollbar_color: muted_foreground.opacity(0.35),
                branch_change_color: theme.info,
                uncommitted_change_color: theme.warning,
            };
            (
                font,
                font_size,
                line_height,
                foreground,
                muted_foreground,
                diagnostic_colors,
                highlight_theme,
                selection_color,
                search_color,
                doc_highlight_color,
                palette,
            )
        };
        let editor_bg = palette.editor_bg;

        let surface_hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);

        self.view.update(cx, |view, cx| {
            let buffer_entity = view.buffer.clone();
            let buffer = buffer_entity.read(cx);
            let total_lines = buffer.line_count().max(1);
            let text_version = buffer.version;
            let cursor = view.vim.cursor.min(buffer.text.len());
            let cursor_line = buffer.line_of(cursor);
            let mode = view.vim.mode;
            let tab_size = view.indent.max(1);
            let focused = view.focus.is_focused(window);
            let active_focus = focused && window.is_window_active();

            view.surface.line_height = line_height;
            view.surface.cache.begin_frame(
                &font,
                font_size,
                tab_size,
                foreground,
                muted_foreground,
                diagnostic_colors,
                (palette.branch_change_color, palette.uncommitted_change_color),
                window,
            );
            view.surface.cell_width = view.surface.cache.cell_width;

            if view.surface.projection.buffer_line_count() != total_lines {
                view.surface.rebuild_projection(total_lines);
            }

            let gutter_width = view.surface.compute_gutter_width(total_lines);
            view.surface.gutter_width = gutter_width;

            let inner_top = bounds.top() + TEXT_PADDING_Y;
            let inner_height = (bounds.size.height - TEXT_PADDING_Y * 2.).max(px(1.));
            let gutter_bounds = Bounds::new(
                point(bounds.left(), inner_top),
                size(gutter_width.min(bounds.size.width), inner_height),
            );
            let text_left = bounds.left() + gutter_width;
            let text_width = (bounds.size.width - gutter_width).max(px(1.));
            let text_bounds = Bounds::new(
                point(text_left, inner_top),
                size(text_width, inner_height),
            );

            view.surface.surface_bounds = bounds;
            view.surface.gutter_bounds = gutter_bounds;
            view.surface.text_bounds = text_bounds;

            // Step 1: Resolve pending cursor reveal BEFORE computing visible rows,
            // so jumps like `G` or `5000G` paint both body and gutter in sync on frame 1.
            let scroll_before_reveal = view.surface.scroll;
            if view.surface.reveal_cursor {
                view.surface.reveal_cursor = false;
                let cursor_display_row = view.surface.projection.line_to_display_row(cursor_line);
                let row_top = line_height * cursor_display_row as f32;
                let row_bottom = row_top + line_height;
                let margin = (line_height * 3.).min(text_bounds.size.height * 0.4);
                let view_top = -view.surface.scroll.y;
                let view_bottom = view_top + text_bounds.size.height;
                if row_top < view_top + margin {
                    view.surface.scroll.y = -(row_top - margin).max(px(0.));
                } else if row_bottom > view_bottom - margin {
                    view.surface.scroll.y =
                        -(row_bottom + margin - text_bounds.size.height).max(px(0.));
                }

                // Shape the cursor line now if needed so horizontal reveal is also exact on frame 1.
                let line_start = buffer.line_start(cursor_line);
                let line_str = buffer.line_str(cursor_line);
                let style_epoch = (view.surface.style_epoch, view.surface.highlighter.epoch);
                let decorations = LineDecorations {
                    semantic_tokens: &view.surface.semantic_tokens,
                    diagnostics: &view.surface.diagnostics,
                    inline_hints: &view.surface.inline_hints,
                };
                view.surface.cache.ensure_line(
                    cursor_line,
                    line_str,
                    line_start,
                    text_version,
                    style_epoch,
                    tab_size,
                    &view.surface.highlighter,
                    &decorations,
                    &view.surface.code_lenses,
                    &highlight_theme,
                    &font,
                    font_size,
                    foreground,
                    muted_foreground,
                    diagnostic_colors,
                    window,
                );
                if let Some(cached) = view.surface.cache.get(cursor_line) {
                    let cursor_x = cached.x_for_source_offset(cursor.saturating_sub(line_start));
                    let usable_w =
                        (text_bounds.size.width - TEXT_PADDING_LEFT - TEXT_PADDING_RIGHT)
                            .max(px(1.));
                    let view_left = -view.surface.scroll.x;
                    if cursor_x < view_left {
                        view.surface.scroll.x = -cursor_x;
                    } else if cursor_x + view.surface.cell_width > view_left + usable_w {
                        view.surface.scroll.x =
                            -(cursor_x + view.surface.cell_width - usable_w).max(px(0.));
                    }
                }
            }

            view.surface.clamp_scroll(text_bounds.size);

            // Step 2: Determine visible display-row window from the final scroll offset.
            let total_display_rows = view.surface.projection.display_row_count().max(1);
            let line_h_f = f32::from(line_height).max(1.);
            let viewport_top = (-view.surface.scroll.y).max(px(0.));
            let viewport_bottom = viewport_top + text_bounds.size.height;
            let first_display = ((f32::from(viewport_top) / line_h_f).floor() as usize)
                .min(total_display_rows - 1);
            let last_display_excl = (((f32::from(viewport_bottom) / line_h_f).ceil() as usize)
                + 1)
            .min(total_display_rows);

            let visible_lines = view
                .surface
                .projection
                .visible_lines(first_display..last_display_excl);

            if let (Some(&first_l), Some(&last_l)) = (visible_lines.first(), visible_lines.last()) {
                view.surface.visible_row_range = first_l..(last_l + 1);
            } else {
                view.surface.visible_row_range = 0..1;
            }

            // Step 3: Shape ONLY cache-missed visible lines and collect row geometry.
            let style_epoch = (view.surface.style_epoch, view.surface.highlighter.epoch);
            let mut shaped_count = 0usize;
            let mut cache_hits = 0usize;
            let mut annotation_checks = 0usize;

            let mut rows = Vec::with_capacity(visible_lines.len());
            #[cfg(test)]
            let mut body_rows_telemetry = Vec::with_capacity(visible_lines.len());
            #[cfg(test)]
            let mut gutter_rows_telemetry = Vec::with_capacity(visible_lines.len());
            let mut max_gutter_label_width = px(0.);
            let mut selection_quads: Vec<(Bounds<Pixels>, Hsla)> = Vec::new();
            let mut indent_guides: Vec<Bounds<Pixels>> = Vec::new();
            let mut lens_hitboxes: Vec<(Bounds<Pixels>, usize)> = Vec::new();
            let mut current_row_y = None;

            let origin_y = text_bounds.top() + view.surface.scroll.y;
            let text_origin_x = text_bounds.left() + TEXT_PADDING_LEFT + view.surface.scroll.x;
            let indent_px = view.surface.cell_width * tab_size as f32;

            for &line in &visible_lines {
                let line_start = buffer.line_start(line);
                let line_str = buffer.line_str(line);
                let line_end = line_start + line_str.len();
                let decorations = LineDecorations {
                    semantic_tokens: &view.surface.semantic_tokens,
                    diagnostics: &view.surface.diagnostics,
                    inline_hints: &view.surface.inline_hints,
                };
                let (hit, checks) = view.surface.cache.ensure_line(
                    line,
                    line_str,
                    line_start,
                    text_version,
                    style_epoch,
                    tab_size,
                    &view.surface.highlighter,
                    &decorations,
                    &view.surface.code_lenses,
                    &highlight_theme,
                    &font,
                    font_size,
                    foreground,
                    muted_foreground,
                    diagnostic_colors,
                    window,
                );
                annotation_checks += checks;
                if hit {
                    cache_hits += 1;
                } else {
                    shaped_count += 1;
                }

                let display_row = view.surface.projection.line_to_display_row(line);
                let has_lens = view.surface.projection.has_lens_row(line);
                let lens_row = has_lens.then(|| display_row.saturating_sub(1));
                let y = origin_y + line_height * display_row as f32;
                let lens_y = lens_row.map(|r| origin_y + line_height * r as f32);

                let is_current = line == cursor_line;
                if is_current && view.diff_side().is_none() {
                    current_row_y = Some(y);
                }

                let gutter_number = if is_current {
                    line + 1
                } else {
                    line.abs_diff(cursor_line)
                };
                let git_change = view
                    .surface
                    .git_changes
                    .get(line)
                    .copied()
                    .unwrap_or_default();
                let (gutter_tone, gutter_color) = if git_change.uncommitted {
                    (GutterTone::Uncommitted, palette.uncommitted_change_color)
                } else if git_change.branch {
                    (GutterTone::Branch, palette.branch_change_color)
                } else if is_current {
                    (GutterTone::Active, foreground)
                } else {
                    (GutterTone::Muted, muted_foreground)
                };
                let gutter_shaped = if view.diff_side().is_some() {
                    ShapedLine::default()
                } else {
                    view.surface.cache.gutter_label(
                        gutter_number,
                        gutter_tone,
                        &font,
                        font_size,
                        gutter_color,
                        window,
                    )
                };
                max_gutter_label_width = max_gutter_label_width.max(gutter_shaped.width);

                if let Some(cached) = view.surface.cache.get(line) {
                    // Indent guides
                    if indent_px > px(0.) && cached.indent_cols >= tab_size {
                        let levels = cached.indent_cols / tab_size;
                        for level in 1..=levels {
                            let gx = text_origin_x + indent_px * (level - 1) as f32;
                            indent_guides.push(Bounds::new(
                                point(gx, y),
                                size(px(1.), line_height),
                            ));
                        }
                    }

                    // CodeLens hitboxes
                    if let (Some(ly), Some(lens)) = (lens_y, &cached.lens) {
                        for (x_range, action_id) in &lens.actions {
                            let hb = Bounds::new(
                                point(text_origin_x + x_range.start, ly),
                                size(x_range.end - x_range.start, line_height),
                            );
                            if hb.bottom() >= text_bounds.top() && hb.top() <= text_bounds.bottom()
                            {
                                lens_hitboxes.push((hb, *action_id));
                            }
                        }
                    }

                    // Range highlights: search, document highlights, selections
                    push_range_quads(
                        &view.surface.search_ranges,
                        line_start,
                        line_end,
                        text_origin_x,
                        y,
                        line_height,
                        view.surface.cell_width,
                        cached,
                        search_color,
                        &mut selection_quads,
                    );
                    push_range_quads(
                        &view.surface.document_highlights,
                        line_start,
                        line_end,
                        text_origin_x,
                        y,
                        line_height,
                        view.surface.cell_width,
                        cached,
                        doc_highlight_color,
                        &mut selection_quads,
                    );
                    push_range_quads(
                        &view.surface.selections,
                        line_start,
                        line_end,
                        text_origin_x,
                        y,
                        line_height,
                        view.surface.cell_width,
                        cached,
                        selection_color,
                        &mut selection_quads,
                    );
                }

                let (body_shaped, lens_shaped) = if let Some(cached) = view.surface.cache.get(line)
                {
                    (
                        cached.shaped.clone(),
                        cached.lens.as_ref().map(|l| l.shaped.clone()),
                    )
                } else {
                    (ShapedLine::default(), None)
                };

                #[cfg(test)]
                {
                    body_rows_telemetry.push((line, f32::from(y)));
                    gutter_rows_telemetry.push((line, gutter_number.to_string(), f32::from(y)));
                }

                rows.push(PreparedRow {
                    y,
                    lens_y,
                    body_shaped,
                    lens_shaped,
                    gutter_shaped,
                    git_change,
                });
            }

            // Re-clamp horizontal scroll now that visible lines have updated max_seen_width.
            view.surface.clamp_scroll(text_bounds.size);

            // Step 4: Cursor geometry and IME preedit.
            let cursor_display_row = view.surface.projection.line_to_display_row(cursor_line);
            let cursor_y = origin_y + line_height * cursor_display_row as f32;
            let cursor_line_start = buffer.line_start(cursor_line);
            let cursor_line_end = buffer.line_end(cursor_line);
            let cursor_local = cursor.saturating_sub(cursor_line_start);
            let next_offset = next(&buffer.text, cursor).min(cursor_line_end);
            let (cursor_x, char_width) = if let Some(cached) = view.surface.cache.get(cursor_line) {
                let x = cached.x_for_source_offset(cursor_local);
                let next_local = next_offset.saturating_sub(cursor_line_start);
                let w = if next_local > cursor_local {
                    (cached.x_for_source_offset(next_local) - x).max(view.surface.cell_width)
                } else {
                    view.surface.cell_width
                };
                (text_origin_x + x, w)
            } else {
                (text_origin_x, view.surface.cell_width)
            };

            let cursor_is_block = !mode.is_insert()
                || matches!(mode, Mode::Replace | Mode::VirtualReplace);
            let cursor_rect = if cursor_is_block {
                let rect = Bounds::new(point(cursor_x, cursor_y), size(char_width, line_height));
                view.surface.cursor_bounds = Some(rect);
                Some(rect)
            } else if active_focus {
                let rect = Bounds::new(point(cursor_x, cursor_y), size(px(1.5), line_height));
                view.surface.cursor_bounds = Some(rect);
                Some(rect)
            } else {
                view.surface.cursor_bounds =
                    Some(Bounds::new(point(cursor_x, cursor_y), size(px(1.5), line_height)));
                None
            };
            let cursor_glyph = if cursor_is_block && active_focus {
                let glyph = &buffer.text[cursor..next_offset];
                if !glyph.is_empty() && glyph != "\t" {
                    let glyph_text: SharedString = glyph.to_owned().into();
                    let run = TextRun {
                        len: glyph_text.len(),
                        font: font.clone(),
                        color: editor_bg,
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };
                    Some(window.text_system().shape_line(
                        glyph_text,
                        font_size,
                        &[run],
                        None,
                    ))
                } else {
                    None
                }
            } else {
                None
            };

            let (preedit_origin, preedit_shaped) = if !view.surface.preedit.is_empty() && active_focus {
                let preedit_text: SharedString = view.surface.preedit.clone().into();
                let run = TextRun {
                    len: preedit_text.len(),
                    font: font.clone(),
                    color: foreground,
                    background_color: None,
                    underline: Some(UnderlineStyle {
                        thickness: px(1.),
                        color: Some(foreground),
                        wavy: false,
                    }),
                    strikethrough: None,
                };
                let shaped = window
                    .text_system()
                    .shape_line(preedit_text, font_size, &[run], None);
                (Some(point(cursor_x, cursor_y)), Some(shaped))
            } else {
                (None, None)
            };

            // Step 5: Scrollbar geometry (vertical & horizontal).
            let max_y = view.surface.max_scroll_y(text_bounds.size.height);
            let (v_track, v_thumb) = if max_y > px(0.) {
                let track = Bounds::new(
                    point(bounds.right() - SCROLLBAR_THICKNESS, bounds.top()),
                    size(SCROLLBAR_THICKNESS, bounds.size.height),
                );
                let content_h = text_bounds.size.height + max_y;
                let ratio = (f32::from(text_bounds.size.height) / f32::from(content_h)).clamp(0., 1.);
                let thumb_h = (track.size.height * ratio)
                    .max(SCROLLBAR_MIN_THUMB)
                    .min(track.size.height);
                let travel = (track.size.height - thumb_h).max(px(0.));
                let progress = (f32::from(-view.surface.scroll.y) / f32::from(max_y)).clamp(0., 1.);
                let thumb = Bounds::new(
                    point(
                        track.left() + (SCROLLBAR_THICKNESS - SCROLLBAR_THUMB_THICKNESS) * 0.5,
                        track.top() + travel * progress,
                    ),
                    size(SCROLLBAR_THUMB_THICKNESS, thumb_h),
                );
                (Some(track), Some(thumb))
            } else {
                (None, None)
            };

            let max_x = view.surface.max_scroll_x(text_bounds.size.width);
            let (h_track, h_thumb) = if max_x > px(0.) {
                let right_reserve = if v_track.is_some() {
                    SCROLLBAR_THICKNESS
                } else {
                    px(0.)
                };
                let track_w = (text_bounds.size.width - right_reserve).max(px(1.));
                let track = Bounds::new(
                    point(text_bounds.left(), bounds.bottom() - SCROLLBAR_THICKNESS),
                    size(track_w, SCROLLBAR_THICKNESS),
                );
                let content_w = text_bounds.size.width + max_x;
                let ratio = (f32::from(text_bounds.size.width) / f32::from(content_w)).clamp(0., 1.);
                let thumb_w = (track.size.width * ratio)
                    .max(SCROLLBAR_MIN_THUMB)
                    .min(track.size.width);
                let travel = (track.size.width - thumb_w).max(px(0.));
                let progress = (f32::from(-view.surface.scroll.x) / f32::from(max_x)).clamp(0., 1.);
                let thumb = Bounds::new(
                    point(
                        track.left() + travel * progress,
                        track.top() + (SCROLLBAR_THICKNESS - SCROLLBAR_THUMB_THICKNESS) * 0.5,
                    ),
                    size(thumb_w, SCROLLBAR_THUMB_THICKNESS),
                );
                (Some(track), Some(thumb))
            } else {
                (None, None)
            };

            view.surface.v_track_bounds = v_track;
            view.surface.v_thumb_bounds = v_thumb;
            view.surface.h_track_bounds = h_track;
            view.surface.h_thumb_bounds = h_thumb;
            view.surface.content_size = size(
                text_bounds.size.width + max_x,
                text_bounds.size.height + max_y,
            );

            // Record telemetry for tests / diagnostics.
            view.surface.metrics.visible_lines = visible_lines;
            #[cfg(test)]
            {
                view.surface.metrics.body_rows = body_rows_telemetry;
                view.surface.metrics.gutter_rows = gutter_rows_telemetry;
            }
            view.surface.metrics.gutter_bounds = gutter_bounds;
            view.surface.metrics.gutter_clip = gutter_bounds;
            view.surface.metrics.text_bounds = text_bounds;
            view.surface.metrics.text_clip = text_bounds;
            view.surface.metrics.gutter_width = gutter_width;
            view.surface.metrics.max_gutter_label_width = max_gutter_label_width;
            view.surface.metrics.shaped_lines = shaped_count;
            view.surface.metrics.cache_hits = cache_hits;
            view.surface.metrics.annotation_checks = annotation_checks;

            let diff = view.diff_side().map(|_| {
                if scroll_before_reveal != view.surface.scroll {
                    cx.notify(); // Mirror cursor-driven scrolling to the other side.
                }
                super::diff::DiffOverlay::prepare(
                    &self.view, view, first_display..last_display_excl, window, cx,
                )
            });
            SurfacePrepaint {
                diff,
                surface_hitbox,
                lens_hitboxes,
                palette,
                font,
                font_size,
                line_height,
                text_origin_x,
                gutter_bounds,
                text_bounds,
                rows,
                selection_quads,
                indent_guides,
                current_row_y,
                cursor_rect: cursor_rect.filter(|_| focused || view.diff_side().is_none()),
                cursor_is_block,
                cursor_active: active_focus,
                cursor_glyph,
                preedit_origin,
                preedit_shaped,
                v_track,
                v_thumb,
                h_track,
                h_thumb,
            }
        })
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui_kit::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let PaintPalette {
            editor_bg,
            gutter_bg,
            active_line_bg,
            guide_color,
            foreground: fg,
            caret_color,
            scrollbar_color,
            branch_change_color,
            uncommitted_change_color,
        } = prepaint.palette;

        let focus = self.view.read(cx).focus.clone();

        window.handle_input(
            &focus,
            ElementInputHandler::new(prepaint.text_bounds, self.view.clone()),
            cx,
        );

        // Background for the entire editor surface.
        window.paint_quad(fill(bounds, editor_bg));
        window.paint_quad(fill(
            Bounds::new(
                bounds.origin,
                size(prepaint.gutter_bounds.size.width, bounds.size.height),
            ),
            gutter_bg,
        ));
        if let Some(diff) = &mut prepaint.diff {
            diff.paint(prepaint.gutter_bounds, window, cx);
        }

        // 1. Paint text area with strict content mask clipping.
        let text_origin_x = prepaint.text_origin_x;
        window.with_content_mask(
            Some(ContentMask {
                bounds: prepaint.text_bounds,
            }),
            |window| {
                // Active line highlight.
                if let (Some(y), Some(bg)) = (prepaint.current_row_y, active_line_bg) {
                    window.paint_quad(fill(
                        Bounds::new(
                            point(prepaint.text_bounds.left(), y),
                            size(prepaint.text_bounds.size.width, prepaint.line_height),
                        ),
                        bg,
                    ));
                }

                // Search, document highlights, and selections.
                for (rect, color) in &prepaint.selection_quads {
                    window.paint_quad(fill(*rect, *color));
                }

                // Indent guides.
                for rect in &prepaint.indent_guides {
                    window.paint_quad(fill(*rect, guide_color));
                }

                // Cached source lines & above-line CodeLens rows.
                for row in &prepaint.rows {
                    if let (Some(ly), Some(lens)) = (row.lens_y, &row.lens_shaped) {
                        let _ = lens.paint(
                            point(text_origin_x, ly),
                            prepaint.line_height,
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        );
                    }
                    let _ = row.body_shaped.paint(
                        point(text_origin_x, row.y),
                        prepaint.line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                }

                // IME preedit overlay.
                if let (Some(origin), Some(shaped)) =
                    (prepaint.preedit_origin, &prepaint.preedit_shaped)
                {
                    window.paint_quad(fill(
                        Bounds::new(origin, size(shaped.width.max(px(4.)), prepaint.line_height)),
                        editor_bg,
                    ));
                    let _ = shaped.paint(
                        origin,
                        prepaint.line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                }

                // Cursor (solid block with inverted glyph when actively focused,
                // hollow outline when unfocused; bar in Insert when actively focused).
                if let Some(rect) = prepaint.cursor_rect {
                    if prepaint.cursor_is_block {
                        if prepaint.cursor_active {
                            window.paint_quad(fill(rect, fg));
                            if let Some(glyph) = &prepaint.cursor_glyph {
                                let _ = glyph.paint(
                                    rect.origin,
                                    prepaint.line_height,
                                    TextAlign::Left,
                                    None,
                                    window,
                                    cx,
                                );
                            }
                        } else {
                            window.paint_quad(outline(rect, fg, Default::default()));
                        }
                    } else {
                        window.paint_quad(fill(rect, caret_color));
                    }
                }
            },
        );

        // 2. Paint gutter area with strict content mask clipping in the SAME pass.
        window.with_content_mask(
            Some(ContentMask {
                bounds: prepaint.gutter_bounds,
            }),
            |window| {
                if prepaint.diff.is_some() {
                    return;
                }
                if let (Some(y), Some(bg)) = (prepaint.current_row_y, active_line_bg) {
                    window.paint_quad(fill(
                        Bounds::new(
                            point(prepaint.gutter_bounds.left(), y),
                            size(prepaint.gutter_bounds.size.width, prepaint.line_height),
                        ),
                        bg,
                    ));
                }

                let digits_right = prepaint.gutter_bounds.right()
                    - GUTTER_CHANGE_STRIP_WIDTH
                    - GUTTER_PADDING_X;
                let uncommitted_x = prepaint.gutter_bounds.right() - GUTTER_CHANGE_BAR_WIDTH;
                let branch_x = uncommitted_x - GUTTER_CHANGE_BAR_GAP - GUTTER_CHANGE_BAR_WIDTH;
                let delete_tick_h = px(2.);

                for row in &prepaint.rows {
                    let x = digits_right - row.gutter_shaped.width;
                    let _ = row.gutter_shaped.paint(
                        point(x, row.y),
                        prepaint.line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    );
                    let change = row.git_change;
                    if change.branch {
                        window.paint_quad(fill(
                            Bounds::new(
                                point(branch_x, row.y),
                                size(GUTTER_CHANGE_BAR_WIDTH, prepaint.line_height),
                            ),
                            branch_change_color,
                        ));
                    } else {
                        if change.branch_deleted_above {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(branch_x, row.y),
                                    size(GUTTER_CHANGE_BAR_WIDTH, delete_tick_h),
                                ),
                                branch_change_color,
                            ));
                        }
                        if change.branch_deleted_below {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(branch_x, row.y + prepaint.line_height - delete_tick_h),
                                    size(GUTTER_CHANGE_BAR_WIDTH, delete_tick_h),
                                ),
                                branch_change_color,
                            ));
                        }
                    }
                    if change.uncommitted {
                        window.paint_quad(fill(
                            Bounds::new(
                                point(uncommitted_x, row.y),
                                size(GUTTER_CHANGE_BAR_WIDTH, prepaint.line_height),
                            ),
                            uncommitted_change_color,
                        ));
                    } else {
                        if change.uncommitted_deleted_above {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(uncommitted_x, row.y),
                                    size(GUTTER_CHANGE_BAR_WIDTH, delete_tick_h),
                                ),
                                uncommitted_change_color,
                            ));
                        }
                        if change.uncommitted_deleted_below {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(
                                        uncommitted_x,
                                        row.y + prepaint.line_height - delete_tick_h,
                                    ),
                                    size(GUTTER_CHANGE_BAR_WIDTH, delete_tick_h),
                                ),
                                uncommitted_change_color,
                            ));
                        }
                    }
                }
            },
        );

        // 3. Scrollbars.
        if let Some(thumb) = prepaint.v_thumb {
            window.paint_quad(fill(thumb, scrollbar_color));
        }
        if let Some(thumb) = prepaint.h_thumb {
            window.paint_quad(fill(thumb, scrollbar_color));
        }

        // Cursor styles.
        let cursor = if prepaint.diff.is_some() && prepaint.gutter_bounds.contains(&window.mouse_position()) {
            CursorStyle::PointingHand
        } else {
            CursorStyle::IBeam
        };
        window.set_cursor_style(cursor, &prepaint.surface_hitbox);
        for (hb, _) in &prepaint.lens_hitboxes {
            if hb.contains(&window.mouse_position()) {
                window.set_cursor_style(CursorStyle::PointingHand, &prepaint.surface_hitbox);
                break;
            }
        }

        // Increment paint count (no cx.notify() here -> zero double-frame rendering!).
        self.view.update(cx, |view, _| {
            view.surface.metrics.total_paints += 1;
        });

        // 4. Register mouse / scroll event listeners.
        let hitbox = prepaint.surface_hitbox.clone();
        let lens_hitboxes = prepaint.lens_hitboxes.clone();
        let view = self.view.clone();
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if phase.bubble() && hitbox.is_hovered(window) {
                view.update(cx, |view, cx| {
                    view.handle_surface_scroll(event, window, cx);
                });
            }
        });

        let hitbox = prepaint.surface_hitbox.clone();
        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase.bubble() && event.button == MouseButton::Left && hitbox.is_hovered(window) {
                view.update(cx, |view, cx| {
                    view.handle_surface_mouse_down(event, &lens_hitboxes, window, cx);
                });
            }
        });

        let hitbox = prepaint.surface_hitbox.clone();
        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase.bubble() {
                view.update(cx, |view, cx| {
                    view.handle_surface_mouse_move(event, hitbox.is_hovered(window), window, cx);
                });
            }
        });

        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase.bubble() && event.button == MouseButton::Left {
                view.update(cx, |view, cx| {
                    view.handle_surface_mouse_up(window, cx);
                });
            }
        });

        let _ = (&prepaint.font, prepaint.font_size, prepaint.v_track, prepaint.h_track);
    }
}

#[allow(clippy::too_many_arguments)]
fn push_range_quads(
    ranges: &[Range<usize>],
    line_start: usize,
    line_end: usize,
    text_origin_x: Pixels,
    y: Pixels,
    line_height: Pixels,
    cell_width: Pixels,
    cached: &super::cache::CachedLine,
    color: Hsla,
    out: &mut Vec<(Bounds<Pixels>, Hsla)>,
) {
    if ranges.is_empty() {
        return;
    }
    let idx = ranges.partition_point(|r| r.end <= line_start);
    for range in &ranges[idx..] {
        if range.start > line_end {
            break;
        }
        let s = range.start.max(line_start);
        let e = range.end.min(line_end);
        let covers_newline = range.end > line_end;
        if s < e || covers_newline {
            let x1 = text_origin_x + cached.x_for_source_offset(s - line_start);
            let mut x2 = text_origin_x + cached.x_for_source_offset(e - line_start);
            if covers_newline {
                x2 += cell_width;
            }
            if x2 > x1 {
                out.push((Bounds::new(point(x1, y), size(x2 - x1, line_height)), color));
            }
        }
    }
}
