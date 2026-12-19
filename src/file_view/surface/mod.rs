//! Custom high-performance single-pass code editor surface for FileView.
pub(crate) mod cache;
mod diff;
pub(crate) mod element;
pub(crate) mod highlight;
mod ime;
mod mouse;
pub(crate) mod projection;

use std::ops::Range;

use gpui_kit::{Bounds, Pixels, Point, Size, Task, point, px, size};

use self::{
    cache::LineCache,
    highlight::{CodeLensItem, DiagnosticSpan, InlineHint, SemanticSpan, SourceHighlighter},
    projection::{DisplayProjection, FoldSpan},
};
use super::vim::{at_column, boundary, display_column};
use crate::file_buffer::FileBuffer;

pub(crate) const TEXT_PADDING_Y: Pixels = px(4.);
pub(crate) const TEXT_PADDING_LEFT: Pixels = px(8.);
pub(crate) const TEXT_PADDING_RIGHT: Pixels = px(16.);
pub(crate) const GUTTER_PADDING_X: Pixels = px(8.);
pub(crate) const GUTTER_CHANGE_BAR_WIDTH: Pixels = px(3.);
pub(crate) const GUTTER_CHANGE_BAR_GAP: Pixels = px(1.);
pub(crate) const GUTTER_CHANGE_STRIP_WIDTH: Pixels = px(8.);
pub(crate) const SCROLLBAR_THICKNESS: Pixels = px(10.);
pub(crate) const SCROLLBAR_THUMB_THICKNESS: Pixels = px(6.);
pub(crate) const SCROLLBAR_MIN_THUMB: Pixels = px(24.);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScrollbarDragAxis {
    Vertical,
    Horizontal,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ScrollbarDrag {
    pub axis: ScrollbarDragAxis,
    pub grab_offset: Pixels,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct SurfaceMetrics {
    pub visible_lines: Vec<usize>,
    #[cfg(test)]
    pub gutter_rows: Vec<(usize, String, f32)>,
    #[cfg(test)]
    pub body_rows: Vec<(usize, f32)>,
    pub gutter_bounds: Bounds<Pixels>,
    pub gutter_clip: Bounds<Pixels>,
    pub text_bounds: Bounds<Pixels>,
    pub text_clip: Bounds<Pixels>,
    pub gutter_width: Pixels,
    pub max_gutter_label_width: Pixels,
    pub shaped_lines: usize,
    pub cache_hits: usize,
    pub annotation_checks: usize,
    pub total_paints: usize,
}

pub(crate) struct SurfaceState {
    pub scroll: Point<Pixels>,
    pub reveal_cursor: bool,
    pub line_height: Pixels,
    pub cell_width: Pixels,
    pub gutter_width: Pixels,
    pub surface_bounds: Bounds<Pixels>,
    pub gutter_bounds: Bounds<Pixels>,
    pub text_bounds: Bounds<Pixels>,
    pub content_size: Size<Pixels>,
    pub visible_row_range: Range<usize>,
    pub cursor_bounds: Option<Bounds<Pixels>>,
    pub projection: DisplayProjection,
    pub highlighter: SourceHighlighter,
    pub highlight_task: Option<Task<()>>,
    pub cache: LineCache,
    /// Bumped whenever highlight, semantic tokens, diagnostics, hints, or lenses change.
    pub style_epoch: u64,
    /// Sorted byte ranges for Visual / mouse selections.
    pub selections: Vec<Range<usize>>,
    /// Sorted byte ranges for search match highlights.
    pub search_ranges: Vec<Range<usize>>,
    /// Sorted byte ranges for LSP documentHighlight.
    pub document_highlights: Vec<Range<usize>>,
    /// Sorted LSP semantic tokens.
    pub semantic_tokens: Vec<SemanticSpan>,
    /// Sorted LSP diagnostics.
    pub diagnostics: Vec<DiagnosticSpan>,
    /// Sorted LSP inline hints.
    pub inline_hints: Vec<InlineHint>,
    /// Sorted LSP CodeLens items.
    pub code_lenses: Vec<CodeLensItem>,
    /// Per-line Git change decorations (branch committed + uncommitted).
    pub git_changes: Vec<crate::file_view::git_gutter::LineGitChange>,
    /// Active closed folds (shared with DisplayProjection).
    pub folds: Vec<FoldSpan>,
    /// IME composition state.
    pub preedit: String,
    pub preedit_selection: Range<usize>,
    /// Pointer drag state.
    pub mouse_selecting: bool,
    pub mouse_anchor: usize,
    pub scrollbar_drag: Option<ScrollbarDrag>,
    pub v_track_bounds: Option<Bounds<Pixels>>,
    pub v_thumb_bounds: Option<Bounds<Pixels>>,
    pub h_track_bounds: Option<Bounds<Pixels>>,
    pub h_thumb_bounds: Option<Bounds<Pixels>>,
    /// Diagnostic / LSP hover tracking.
    pub hover_position: Option<Point<Pixels>>,
    pub hover_offset: Option<usize>,
    pub hover_task: Option<Task<()>>,
    /// Last-frame telemetry used for tests and diagnostics.
    pub metrics: SurfaceMetrics,
}

impl SurfaceState {
    pub(crate) fn new(language: &'static str, line_count: usize) -> Self {
        let mut projection = DisplayProjection::default();
        projection.rebuild(line_count, &[], Vec::new());
        Self {
            scroll: point(px(0.), px(0.)),
            reveal_cursor: false,
            line_height: px(16.5),
            cell_width: px(7.),
            gutter_width: px(40.),
            surface_bounds: Bounds::default(),
            gutter_bounds: Bounds::default(),
            text_bounds: Bounds::default(),
            content_size: size(px(0.), px(0.)),
            visible_row_range: 0..1,
            cursor_bounds: None,
            projection,
            highlighter: SourceHighlighter::new(language),
            highlight_task: None,
            cache: LineCache::default(),
            style_epoch: 1,
            selections: Vec::new(),
            search_ranges: Vec::new(),
            document_highlights: Vec::new(),
            semantic_tokens: Vec::new(),
            diagnostics: Vec::new(),
            inline_hints: Vec::new(),
            code_lenses: Vec::new(),
            git_changes: Vec::new(),
            folds: Vec::new(),
            preedit: String::new(),
            preedit_selection: 0..0,
            mouse_selecting: false,
            mouse_anchor: 0,
            scrollbar_drag: None,
            v_track_bounds: None,
            v_thumb_bounds: None,
            h_track_bounds: None,
            h_thumb_bounds: None,
            hover_position: None,
            hover_offset: None,
            hover_task: None,
            metrics: SurfaceMetrics::default(),
        }
    }

    pub(crate) fn is_composing(&self) -> bool {
        !self.preedit.is_empty()
    }

    pub(crate) fn bump_style_epoch(&mut self) {
        self.style_epoch = self.style_epoch.wrapping_add(1);
    }

    pub(crate) fn request_reveal_cursor(&mut self) {
        self.reveal_cursor = true;
    }

    pub(crate) fn rebuild_projection(&mut self, buffer_lines: usize) {
        let lens_lines: Vec<usize> = self.code_lenses.iter().map(|l| l.line).collect();
        self.projection
            .rebuild(buffer_lines, &self.folds, lens_lines);
    }

    pub(crate) fn set_folds(&mut self, buffer_lines: usize, folds: Vec<FoldSpan>) {
        if self.folds == folds && self.projection.buffer_line_count() == buffer_lines {
            return;
        }
        self.folds = folds;
        self.rebuild_projection(buffer_lines);
    }

    pub(crate) fn set_lsp_highlights(
        &mut self,
        mut diagnostics: Vec<DiagnosticSpan>,
        mut semantic_tokens: Vec<SemanticSpan>,
    ) {
        diagnostics.sort_unstable_by_key(|d| (d.range.start, d.range.end));
        semantic_tokens.sort_unstable_by_key(|s| (s.range.start, s.range.end));
        if self.diagnostics != diagnostics || self.semantic_tokens != semantic_tokens {
            self.diagnostics = diagnostics;
            self.semantic_tokens = semantic_tokens;
            self.bump_style_epoch();
        }
    }

    pub(crate) fn set_lsp_annotations(
        &mut self,
        buffer_lines: usize,
        cursor_line: usize,
        mut inline_hints: Vec<InlineHint>,
        mut code_lenses: Vec<CodeLensItem>,
    ) {
        inline_hints.sort_unstable_by_key(|h| h.offset);
        code_lenses.sort_unstable_by_key(|l| (l.line, l.offset));
        if self.inline_hints == inline_hints && self.code_lenses == code_lenses {
            return;
        }
        self.inline_hints = inline_hints;
        if self.code_lenses != code_lenses {
            // Keep the cursor line stationary, or the first visible line if the
            // user has scrolled away from the cursor while holding the key.
            let anchor = if self.visible_row_range.contains(&cursor_line) {
                cursor_line
            } else {
                self.visible_row_range.start
            };
            let before = self.projection.line_to_display_row(anchor);
            self.code_lenses = code_lenses;
            self.rebuild_projection(buffer_lines);
            let after = self.projection.line_to_display_row(anchor);
            self.scroll.y += self.line_height * (before as f32 - after as f32);
        }
        self.bump_style_epoch();
    }

    pub(crate) fn viewport_rows(&self) -> usize {
        ((self.text_bounds.size.height / self.line_height) as usize).max(1)
    }

    pub(crate) fn display_position(
        &self,
        buffer: &FileBuffer,
        offset: usize,
        tab: usize,
    ) -> (usize, Pixels) {
        let line = buffer.line_of(offset);
        let first = self.projection.line_to_display_row(line);
        if let Some(cached) = self.cache.layout_for(line, buffer.version) {
            let (row, x) = cached.position(offset - buffer.line_start(line));
            return (first + row, x);
        }
        let column = display_column(&buffer.text, offset, tab);
        (first, self.cell_width * column as f32)
    }

    pub(crate) fn offset_at_row(
        &self,
        buffer: &FileBuffer,
        row: usize,
        x: Pixels,
        tab: usize,
    ) -> usize {
        let line = self.projection.display_row_to_line(row);
        let start = buffer.line_start(line);
        let subrow = row.saturating_sub(self.projection.line_to_display_row(line));
        if let Some(cached) = self.cache.layout_for(line, buffer.version) {
            let local = cached.source_offset_at(subrow, x);
            return boundary(&buffer.text, (start + local).min(buffer.line_end(line)));
        }
        // A page jump can land on a line that has not been shaped yet.
        let columns = self
            .cache
            .wrap_width
            .map_or(0, |w| (w / self.cell_width) as usize);
        let column = (x / self.cell_width).round() as usize;
        let target = (subrow * columns).saturating_add(column);
        at_column(&buffer.text, start, target, tab)
    }

    pub(crate) fn max_scroll_y(&self, viewport_height: Pixels) -> Pixels {
        let total_rows = self.projection.display_row_count().max(1);
        let empty_bottom = (viewport_height * 0.5).max(self.line_height * 3.);
        let content_height = self.line_height * total_rows as f32 + empty_bottom;
        (content_height - viewport_height).max(px(0.))
    }

    pub(crate) fn max_scroll_x(&self, viewport_width: Pixels) -> Pixels {
        if self.projection.diff.is_none() {
            return px(0.);
        }
        let content_width =
            self.cache.max_seen_width + TEXT_PADDING_LEFT + TEXT_PADDING_RIGHT;
        (content_width - viewport_width).max(px(0.))
    }

    pub(crate) fn clamp_scroll(&mut self, text_viewport: Size<Pixels>) {
        let max_y = self.max_scroll_y(text_viewport.height);
        let max_x = self.max_scroll_x(text_viewport.width);
        self.scroll.y = self.scroll.y.clamp(-max_y, px(0.));
        self.scroll.x = self.scroll.x.clamp(-max_x, px(0.));
    }

    pub(crate) fn compute_gutter_width(&self, total_lines: usize) -> Pixels {
        let digits = (total_lines.max(1).ilog10() as usize + 1).max(3);
        let width = self.cell_width * digits as f32
            + GUTTER_PADDING_X * 2.
            + GUTTER_CHANGE_STRIP_WIDTH;
        px(f32::from(width).ceil())
    }
}
