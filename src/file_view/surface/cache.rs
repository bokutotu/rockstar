//! Per-line ShapedLine cache and gutter-number cache for smooth O(visible) scrolling.
use std::{collections::HashMap, ops::Range};

use gpui_kit::{
    Font, Hsla, Pixels, ShapedLine, SharedString, TextRun, Window, component::highlighter::HighlightTheme,
    px,
};

use super::highlight::{
    CodeLensItem, LineDecorations, LineDisplayMap, SourceHighlighter, build_line_runs,
};

const MAX_CACHED_LINES: usize = 512;
const MAX_CACHED_GUTTER_LABELS: usize = 512;

#[derive(Clone, PartialEq)]
struct CacheFontKey {
    font: Font,
    font_size: Pixels,
    tab_size: usize,
    foreground: Hsla,
    muted_foreground: Hsla,
    diagnostic_colors: (Hsla, Hsla, Hsla, Hsla),
}

pub(crate) struct ShapedLensRow {
    pub shaped: ShapedLine,
    pub actions: Vec<(Range<Pixels>, usize)>,
}

pub(crate) struct CachedLine {
    pub text_version: i32,
    pub style_epoch: u64,
    pub line_start: usize,
    pub line_len: usize,
    pub map: LineDisplayMap,
    pub shaped: ShapedLine,
    pub lens: Option<ShapedLensRow>,
    pub indent_cols: usize,
    last_used_frame: u64,
}

impl CachedLine {
    pub(crate) fn x_for_source_offset(&self, local_offset: usize) -> Pixels {
        let display = self.map.source_to_display(local_offset);
        self.shaped.x_for_index(display)
    }

    pub(crate) fn source_offset_for_x(&self, x: Pixels) -> usize {
        let display = self.shaped.closest_index_for_x(x);
        self.map.display_to_source(display).min(self.line_len)
    }
}

#[derive(Default)]
pub(crate) struct LineCache {
    entries: HashMap<usize, CachedLine>,
    gutter_labels: HashMap<(String, bool), ShapedLine>,
    font_key: Option<CacheFontKey>,
    frame: u64,
    pub(crate) max_seen_width: Pixels,
    pub(crate) cell_width: Pixels,
}

impl LineCache {
    pub(crate) fn begin_frame(
        &mut self,
        font: &Font,
        font_size: Pixels,
        tab_size: usize,
        foreground: Hsla,
        muted_foreground: Hsla,
        diagnostic_colors: (Hsla, Hsla, Hsla, Hsla),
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

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ensure_line(
        &mut self,
        line: usize,
        line_str: &str,
        line_start: usize,
        text_version: i32,
        style_epoch: u64,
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
            tab_size,
            highlighter,
            decorations,
            highlight_theme,
            font,
            foreground,
            muted_foreground,
            diagnostic_colors,
        );
        let shaped = window.text_system().shape_line(
            built.display_text,
            font_size,
            &built.runs,
            None,
        );
        let width = shaped.width;
        self.max_seen_width = self.max_seen_width.max(width);

        // Build optional CodeLens row via binary search.
        let mut annotation_checks = built.annotation_checks;
        let lens_idx = code_lenses.partition_point(|l| l.line < line);
        let lens = if code_lenses.get(lens_idx).is_some_and(|l| l.line == line) {
            let mut text = String::new();
            let mut actions = Vec::new();
            let mut x = px(0.);
            let lens_size = font_size * 0.85;
            let sep = "  ·  ";
            let sep_run = TextRun {
                len: sep.len(),
                font: font.clone(),
                color: muted_foreground,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let sep_width = window
                .text_system()
                .shape_line(SharedString::from(sep), lens_size, &[sep_run], None)
                .width;
            for item in &code_lenses[lens_idx..] {
                annotation_checks += 1;
                if item.line != line {
                    break;
                }
                if !text.is_empty() {
                    text.push_str(sep);
                    x += sep_width;
                }
                let run = TextRun {
                    len: item.label.len(),
                    font: font.clone(),
                    color: muted_foreground,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                let piece_width = window
                    .text_system()
                    .shape_line(item.label.clone(), lens_size, &[run], None)
                    .width;
                actions.push((x..x + piece_width, item.action));
                text.push_str(item.label.as_ref());
                x += piece_width;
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
                let shaped = window.text_system().shape_line(
                    SharedString::from(text),
                    lens_size,
                    &[run],
                    None,
                );
                Some(ShapedLensRow { shaped, actions })
            }
        } else {
            None
        };

        let indent_cols = compute_indent_cols(line_str, tab_size);

        self.entries.insert(
            line,
            CachedLine {
                text_version,
                style_epoch,
                line_start,
                line_len: line_str.len(),
                map: built.map,
                shaped,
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
        label: &str,
        active: bool,
        font: &Font,
        font_size: Pixels,
        color: Hsla,
        window: &mut Window,
    ) -> ShapedLine {
        let key = (label.to_owned(), active);
        if let Some(shaped) = self.gutter_labels.get(&key) {
            return shaped.clone();
        }
        if self.gutter_labels.len() >= MAX_CACHED_GUTTER_LABELS {
            self.gutter_labels.clear();
        }
        let run = TextRun {
            len: label.len(),
            font: font.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shaped = window.text_system().shape_line(
            SharedString::from(label.to_owned()),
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
