//! Per-line layout and gutter-number caches for smooth O(visible) scrolling.
use std::{collections::HashMap, ops::Range, sync::Arc};

use gpui_kit::{
    Font, Hsla, Pixels, ShapedLine, SharedString, TextRun, Window, WrappedLine,
    component::highlighter::HighlightTheme, px,
};

use super::highlight::{
    CodeLensItem, LineDecorations, LineDisplayMap, SourceHighlighter, build_line_runs,
};

const MAX_CACHED_LINES: usize = 512;
const MAX_CACHED_GUTTER_LABELS: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum GutterTone {
    Muted,
    Active,
    Branch,
    Uncommitted,
}

#[derive(Clone, PartialEq)]
struct CacheFontKey {
    font: Font,
    font_size: Pixels,
    tab_size: usize,
    foreground: Hsla,
    muted_foreground: Hsla,
    diagnostic_colors: (Hsla, Hsla, Hsla, Hsla),
    gutter_change_colors: (Hsla, Hsla),
}

pub(crate) struct ShapedLensRow {
    pub shaped: ShapedLine,
    pub actions: Vec<(Range<Pixels>, usize)>,
}

pub(crate) struct CachedLine {
    pub text_version: i32,
    pub style_epoch: (u64, u64),
    pub line_start: usize,
    pub line_len: usize,
    pub display_text: SharedString,
    pub runs: Vec<TextRun>,
    pub map: LineDisplayMap,
    pub shaped: Arc<WrappedLine>,
    pub lens_key: Vec<(SharedString, usize)>,
    pub lens: Option<ShapedLensRow>,
    pub indent_cols: usize,
    last_used_frame: u64,
}

impl CachedLine {
    /// One color per display byte, independent of how annotations split the text runs.
    #[cfg(test)]
    pub(crate) fn foregrounds(&self) -> Vec<Hsla> {
        let colors: Vec<_> = self
            .runs
            .iter()
            .flat_map(|run| std::iter::repeat_n(run.color, run.len))
            .collect();
        assert_eq!(colors.len(), self.display_text.len());
        colors
    }

    pub(crate) fn wrap_count(&self) -> usize {
        self.shaped.wrap_boundaries.len()
    }

    /// Display byte and unwrapped x at the start of a visual row. The sentinel
    /// after the last row lets ranges end exactly at a soft break.
    pub(crate) fn row_start(&self, row: usize) -> (usize, Pixels) {
        if row == 0 {
            return (0, px(0.));
        }
        let layout = &self.shaped.unwrapped_layout;
        let Some(b) = self.shaped.wrap_boundaries.get(row - 1) else {
            return (layout.len, layout.width);
        };
        let glyph = &layout.runs[b.run_ix].glyphs[b.glyph_ix];
        (glyph.index, glyph.position.x)
    }

    pub(crate) fn row_width(&self, row: usize) -> Pixels {
        self.row_start(row + 1).1 - self.row_start(row).1
    }

    /// The character at a wrap boundary belongs to the following row.
    pub(crate) fn position(&self, local: usize) -> (usize, Pixels) {
        let display = self.map.source_to_display(local);
        let layout = &self.shaped.unwrapped_layout;
        let row = self
            .shaped
            .wrap_boundaries
            .partition_point(|b| layout.runs[b.run_ix].glyphs[b.glyph_ix].index <= display);
        (row, layout.x_for_index(display) - self.row_start(row).1)
    }

    pub(crate) fn source_offset_at(&self, row: usize, x: Pixels) -> usize {
        let row = row.min(self.wrap_count());
        let (start, left) = self.row_start(row);
        let (end, _) = self.row_start(row + 1);
        let display = self.shaped.unwrapped_layout.closest_index_for_x(left + x);
        // Clicking the unused space after a wrapped word must not jump down a row.
        let display = if display >= end && row < self.wrap_count() {
            crate::file_view::vim::prev(&self.display_text, end)
        } else {
            display.min(end)
        };
        self.map
            .display_to_source(display.max(start))
            .min(self.line_len)
    }
}

#[derive(Default)]
pub(crate) struct LineCache {
    entries: HashMap<usize, CachedLine>,
    gutter_labels: HashMap<(usize, GutterTone), ShapedLine>,
    font_key: Option<CacheFontKey>,
    pub(crate) wrap_width: Option<Pixels>,
    frame: u64,
    pub(crate) max_seen_width: Pixels,
    pub(crate) cell_width: Pixels,
}

impl LineCache {
    /// Rekey cached lines across an edit so untouched lines keep their
    /// `ShapedLine`s when lines are inserted or deleted above them.
    pub(crate) fn on_text_change(&mut self, change: &crate::file_buffer::TextChange) {
        if self.entries.is_empty() {
            return;
        }
        let first_line = change
            .old_line_starts
            .partition_point(|&s| s <= change.first)
            .saturating_sub(1);
        let old_last_line = change
            .old_line_starts
            .partition_point(|&s| s <= change.old_end)
            .saturating_sub(1);
        let old_count = change.old_line_starts.len();
        let new_count = change.new_line_starts.len();
        if old_count == new_count {
            for line in first_line..=old_last_line {
                self.entries.remove(&line);
            }
            return;
        }
        let delta = new_count as isize - old_count as isize;
        let old_entries = std::mem::take(&mut self.entries);
        self.entries.reserve(old_entries.len());
        for (line, entry) in old_entries {
            if line < first_line {
                self.entries.insert(line, entry);
            } else if line > old_last_line {
                let shifted = (line as isize + delta) as usize;
                self.entries.insert(shifted, entry);
            }
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn begin_frame(
        &mut self,
        font: &Font,
        font_size: Pixels,
        tab_size: usize,
        foreground: Hsla,
        muted_foreground: Hsla,
        diagnostic_colors: (Hsla, Hsla, Hsla, Hsla),
        gutter_change_colors: (Hsla, Hsla),
        window: &mut Window,
    ) {
        self.frame += 1;
        let key = CacheFontKey {
            font: font.clone(),
            font_size,
            tab_size,
            foreground,
            muted_foreground,
            diagnostic_colors,
            gutter_change_colors,
        };
        if self.font_key.as_ref() != Some(&key) {
            self.entries.clear();
            self.gutter_labels.clear();
            self.max_seen_width = px(0.);
            let run = TextRun {
                len: 1,
                font: font.clone(),
                color: foreground,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            self.cell_width = window
                .text_system()
                .shape_line("0".into(), font_size, &[run], None)
                .width
                .max(font_size * 0.6);
            self.font_key = Some(key);
        }
    }

    pub(crate) fn get(&self, line: usize) -> Option<&CachedLine> {
        self.entries.get(&line)
    }

    pub(crate) fn measured(&self, line: usize) -> Option<&CachedLine> {
        self.get(line)
            .filter(|entry| entry.last_used_frame == self.frame)
    }

    pub(super) fn layout_for(&self, line: usize, version: i32) -> Option<&CachedLine> {
        self.get(line).filter(|entry| {
            entry.text_version == version && entry.shaped.wrap_width == self.wrap_width
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ensure_line(
        &mut self,
        line: usize,
        line_str: &str,
        line_start: usize,
        text_version: i32,
        style_epoch: (u64, u64),
        tab_size: usize,
        highlighter: &SourceHighlighter,
        decorations: &LineDecorations<'_>,
        code_lenses: &[CodeLensItem],
        highlight_theme: &HighlightTheme,
        font: &Font,
        font_size: Pixels,
        foreground: Hsla,
        muted_foreground: Hsla,
        diagnostic_colors: (Hsla, Hsla, Hsla, Hsla),
        window: &mut Window,
    ) -> (bool, usize) {
        if let Some(entry) = self.entries.get_mut(&line)
            && entry.shaped.wrap_width == self.wrap_width
            && entry.text_version == text_version
            && entry.style_epoch == style_epoch
            && entry.line_start == line_start
            && entry.line_len == line_str.len()
        {
            entry.last_used_frame = self.frame;
            return (true, 0);
        }

        let built = build_line_runs(
            line_str,
            line_start,
            text_version,
            tab_size,
            highlighter,
            decorations,
            highlight_theme,
            font,
            foreground,
            muted_foreground,
            diagnostic_colors,
        );

        let mut annotation_checks = built.annotation_checks;
        let lens_idx = code_lenses.partition_point(|l| l.line < line);
        let mut lens_key: Vec<(SharedString, usize)> = Vec::new();
        for item in &code_lenses[lens_idx..] {
            annotation_checks += 1;
            if item.line != line {
                break;
            }
            lens_key.push((item.label.clone(), item.action));
        }

        // Reuse the existing layout whenever the line-local display text
        // and runs are identical (e.g. after editing another line or a syntax
        // reparse that did not change this line's highlights).
        if let Some(entry) = self.entries.get_mut(&line)
            && entry.shaped.wrap_width == self.wrap_width
            && entry.display_text == built.display_text
            && entry.runs == built.runs
            && entry.lens_key == lens_key
        {
            entry.text_version = text_version;
            entry.style_epoch = style_epoch;
            entry.line_start = line_start;
            entry.line_len = line_str.len();
            entry.map = built.map;
            entry.indent_cols = compute_indent_cols(line_str, tab_size);
            entry.last_used_frame = self.frame;
            self.max_seen_width = self.max_seen_width.max(entry.shaped.width());
            return (true, annotation_checks);
        }

        let shaped = window
            .text_system()
            .shape_text(
                built.display_text.clone(),
                font_size,
                &built.runs,
                self.wrap_width,
                None,
            )
            .expect("shape source line")
            .pop()
            .expect("one layout per source line");
        self.max_seen_width = self.max_seen_width.max(shaped.width());

        // Shape the whole CodeLens row once and derive clickable x-ranges via x_for_index.
        let lens = if lens_key.is_empty() {
            None
        } else {
            let lens_size = font_size * 0.85;
            let sep = "  ·  ";
            let mut text = String::new();
            let mut byte_ranges: Vec<(Range<usize>, usize)> = Vec::with_capacity(lens_key.len());
            for (label, action) in &lens_key {
                if !text.is_empty() {
                    text.push_str(sep);
                }
                let start = text.len();
                text.push_str(label.as_ref());
                byte_ranges.push((start..text.len(), *action));
            }
            if text.is_empty() {
                None
            } else {
                let run = TextRun {
                    len: text.len(),
                    font: font.clone(),
                    color: muted_foreground,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let lens_shaped = window.text_system().shape_line(
                    SharedString::from(text),
                    lens_size,
                    &[run],
                    None,
                );
                let actions = byte_ranges
                    .into_iter()
                    .map(|(r, action)| {
                        (
                            lens_shaped.x_for_index(r.start)..lens_shaped.x_for_index(r.end),
                            action,
                        )
                    })
                    .collect();
                Some(ShapedLensRow {
                    shaped: lens_shaped,
                    actions,
                })
            }
        };

        let indent_cols = compute_indent_cols(line_str, tab_size);

        self.entries.insert(
            line,
            CachedLine {
                text_version,
                style_epoch,
                line_start,
                line_len: line_str.len(),
                display_text: built.display_text,
                runs: built.runs,
                map: built.map,
                shaped: Arc::new(shaped),
                lens_key,
                lens,
                indent_cols,
                last_used_frame: self.frame,
            },
        );
        self.evict_if_needed();
        (false, annotation_checks)
    }

    pub(crate) fn gutter_label(
        &mut self,
        number: usize,
        tone: GutterTone,
        font: &Font,
        font_size: Pixels,
        color: Hsla,
        window: &mut Window,
    ) -> ShapedLine {
        let key = (number, tone);
        if let Some(shaped) = self.gutter_labels.get(&key) {
            return shaped.clone();
        }
        if self.gutter_labels.len() >= MAX_CACHED_GUTTER_LABELS {
            self.gutter_labels.clear();
        }
        let label = number.to_string();
        let run = TextRun {
            len: label.len(),
            font: font.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shaped = window.text_system().shape_line(
            SharedString::from(label),
            font_size,
            &[run],
            None,
        );
        self.gutter_labels.insert(key, shaped.clone());
        shaped
    }

    fn evict_if_needed(&mut self) {
        if self.entries.len() <= MAX_CACHED_LINES {
            return;
        }
        let mut ages: Vec<(usize, u64)> = self
            .entries
            .iter()
            // The geometry pass still needs all layouts measured in this frame.
            .filter(|(_, entry)| entry.last_used_frame != self.frame)
            .map(|(&line, entry)| (line, entry.last_used_frame))
            .collect();
        ages.sort_unstable_by_key(|&(_, frame)| frame);
        let remove_count = self.entries.len() - (MAX_CACHED_LINES * 3 / 4);
        for (line, _) in ages.into_iter().take(remove_count) {
            self.entries.remove(&line);
        }
    }
}

fn compute_indent_cols(line: &str, tab_size: usize) -> usize {
    let tab_size = tab_size.max(1);
    let mut cols = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => cols += 1,
            b'\t' => cols += tab_size - (cols % tab_size),
            _ => break,
        }
    }
    cols
}
