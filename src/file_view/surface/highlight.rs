//! Incremental tree-sitter highlighting and per-line style/annotation composition.
use std::{
    ops::Range,
    time::{Duration, Instant},
};

use gpui_kit::{
    Font, HighlightStyle, Hsla, SharedString, TextRun, TextStyle, UnderlineStyle,
    component::{
        Rope,
        highlighter::{DiagnosticSeverity, HighlightTheme, SyntaxHighlighter},
        input::HighlightStyleResolver,
    },
    px,
};

const SYNC_PARSE_MAX_BYTES: usize = 128 * 1024;
const SYNC_PARSE_TIMEOUT: Duration = Duration::from_millis(2);
const MAX_HIGHLIGHT_LINE_BYTES: usize = 10_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InlineHint {
    pub offset: usize,
    pub label: SharedString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodeLensItem {
    pub line: usize,
    pub offset: usize,
    pub label: SharedString,
    pub action: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiagnosticSpan {
    pub range: Range<usize>,
    pub severity: DiagnosticSeverity,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SemanticSpan {
    pub range: Range<usize>,
    pub name: SharedString,
}

/// Maps source byte offsets within a single line to display byte offsets after
/// tab expansion and inline hint insertion.
#[derive(Clone, Debug)]
pub(crate) enum LineDisplayMap {
    /// Fast path: no tabs and no inline hints on this line.
    Identity(usize),
    /// Segments ordered by source offset.
    Mapped {
        source_len: usize,
        display_len: usize,
        /// `(source_range, display_range)`:
        /// - Normal text: same byte length
        /// - Tab: `source_range` length 1, `display_range` length 1..=tab_size spaces
        /// - Inline hint: `source_range` empty `at..at`, `display_range` non-empty
        segments: Vec<(Range<usize>, Range<usize>)>,
    },
}

impl LineDisplayMap {
    pub(crate) fn source_to_display(&self, local: usize) -> usize {
        match self {
            Self::Identity(len) => local.min(*len),
            Self::Mapped {
                source_len,
                display_len,
                segments,
            } => {
                let local = local.min(*source_len);
                for (src, dst) in segments {
                    if src.is_empty() {
                        if local == src.start {
                            return dst.start;
                        }
                        continue;
                    }
                    if local < src.end {
                        if src.len() == dst.len() {
                            return dst.start + (local - src.start);
                        }
                        return dst.start;
                    }
                }
                *display_len
            }
        }
    }

    /// Map a display byte offset back to the nearest source byte offset in the line.
    pub(crate) fn display_to_source(&self, display: usize) -> usize {
        match self {
            Self::Identity(len) => display.min(*len),
            Self::Mapped {
                source_len,
                segments,
                ..
            } => {
                for (src, dst) in segments {
                    if display < dst.end {
                        if src.is_empty() {
                            return src.start;
                        }
                        if src.len() == dst.len() {
                            return src.start + (display - dst.start);
                        }
                        // Tab: snap to start or end depending on half.
                        let mid = dst.start + dst.len() / 2;
                        return if display <= mid { src.start } else { src.end };
                    }
                }
                *source_len
            }
        }
    }
}

pub(crate) struct SourceHighlighter {
    language: &'static str,
    highlighter: Option<SyntaxHighlighter>,
    parsed_version: Option<i32>,
    pub(crate) epoch: u64,
    pending_generation: u64,
}

impl SourceHighlighter {
    pub(crate) fn new(language: &'static str) -> Self {
        Self {
            language,
            highlighter: None,
            parsed_version: None,
            epoch: 0,
            pending_generation: 0,
        }
    }

    pub(crate) fn language(&self) -> &'static str {
        self.language
    }

    pub(crate) fn next_generation(&mut self) -> u64 {
        self.pending_generation += 1;
        self.pending_generation
    }

    pub(crate) fn generation(&self) -> u64 {
        self.pending_generation
    }

    pub(crate) fn clear(&mut self, version: i32) {
        self.pending_generation += 1;
        if self.highlighter.is_some() || self.parsed_version != Some(version) {
            self.highlighter = None;
            self.parsed_version = Some(version);
            self.epoch += 1;
        }
    }

    /// Try to parse synchronously for small files within a tiny budget.
    /// Returns `true` if parsing finished synchronously.
    pub(crate) fn try_sync_parse(&mut self, text: &str, version: i32) -> bool {
        if self.language == "plain" || self.language == "text" {
            self.parsed_version = Some(version);
            return true;
        }
        if text.len() > SYNC_PARSE_MAX_BYTES {
            return false;
        }
        let rope = Rope::from_str(text);
        let mut hl = self
            .highlighter
            .take()
            .unwrap_or_else(|| SyntaxHighlighter::new(self.language));
        let start = Instant::now();
        let ok = hl.update(None, &rope, Some(SYNC_PARSE_TIMEOUT));
        if ok && start.elapsed() <= SYNC_PARSE_TIMEOUT * 2 {
            self.highlighter = Some(hl);
            self.parsed_version = Some(version);
            self.epoch += 1;
            true
        } else {
            // Drop timed-out highlighter so the background parse starts cleanly
            // without hitting gpui-component's same-Rope equality shortcut.
            self.highlighter = None;
            self.parsed_version = None;
            false
        }
    }

    /// Install a highlighter parsed on a background thread if still current.
    pub(crate) fn apply_parsed(
        &mut self,
        generation: u64,
        version: i32,
        live_version: i32,
        highlighter: SyntaxHighlighter,
    ) -> bool {
        if generation != self.pending_generation || version != live_version {
            return false;
        }
        self.highlighter = Some(highlighter);
        self.parsed_version = Some(version);
        self.epoch += 1;
        true
    }

    pub(crate) fn styles_for_range(
        &self,
        range: Range<usize>,
        current_version: i32,
        theme: &HighlightTheme,
    ) -> Vec<(Range<usize>, HighlightStyle)> {
        if range.is_empty() || range.len() > MAX_HIGHLIGHT_LINE_BYTES {
            return Vec::new();
        }
        if self.parsed_version != Some(current_version) {
            return Vec::new();
        }
        let Some(hl) = &self.highlighter else {
            return Vec::new();
        };
        if range.end > hl.text().len() {
            return Vec::new();
        }
        hl.styles(&range, theme)
    }
}

pub(crate) fn parse_in_background(language: &'static str, text: String) -> SyntaxHighlighter {
    let mut hl = SyntaxHighlighter::new(language);
    let rope = Rope::from_str(&text);
    hl.update(None, &rope, None);
    hl
}

pub(crate) struct LineDecorations<'a> {
    pub semantic_tokens: &'a [SemanticSpan],
    pub diagnostics: &'a [DiagnosticSpan],
    pub inline_hints: &'a [InlineHint],
}

pub(crate) struct LineBuildOutput {
    pub display_text: SharedString,
    pub runs: Vec<TextRun>,
    pub map: LineDisplayMap,
    pub annotation_checks: usize,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_line_runs(
    line_str: &str,
    line_start: usize,
    text_version: i32,
    tab_size: usize,
    highlighter: &SourceHighlighter,
    decorations: &LineDecorations<'_>,
    highlight_theme: &HighlightTheme,
    font: &Font,
    foreground: Hsla,
    muted_foreground: Hsla,
    diagnostic_colors: (Hsla, Hsla, Hsla, Hsla),
) -> LineBuildOutput {
    let line_end = line_start + line_str.len();
    let mut annotation_checks = 0usize;

    // Binary-search inline hints falling within this line.
    let hint_start = decorations
        .inline_hints
        .partition_point(|h| h.offset < line_start);
    let mut line_hints: Vec<(usize, &SharedString)> = Vec::new();
    for hint in &decorations.inline_hints[hint_start..] {
        annotation_checks += 1;
        if hint.offset > line_end {
            break;
        }
        let local = hint.offset - line_start;
        if line_str.is_char_boundary(local) {
            line_hints.push((local, &hint.label));
        }
    }

    // Build source-space highlight spans: tree-sitter -> semantic tokens -> diagnostics.
    let mut styles =
        highlighter.styles_for_range(line_start..line_end, text_version, highlight_theme);
    if styles.is_empty() && !line_str.is_empty() {
        styles.push((line_start..line_end, HighlightStyle::default()));
    }

    // Binary-search semantic tokens intersecting this line.
    let sem_start = decorations
        .semantic_tokens
        .partition_point(|s| s.range.end <= line_start);
    let mut sem_styles: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    for span in &decorations.semantic_tokens[sem_start..] {
        annotation_checks += 1;
        if span.range.start >= line_end {
            break;
        }
        let s = span.range.start.max(line_start);
        let e = span.range.end.min(line_end);
        if s < e
            && let Some(style) = highlight_theme.style(span.name.as_ref())
        {
            sem_styles.push((s..e, style));
        }
    }
    if !sem_styles.is_empty() {
        styles = gpui_kit::combine_highlights(sem_styles, styles).collect();
    }

    // Binary-search diagnostics intersecting this line.
    let diag_start = decorations
        .diagnostics
        .partition_point(|d| d.range.end <= line_start);
    let mut diag_styles: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
    for diag in &decorations.diagnostics[diag_start..] {
        annotation_checks += 1;
        if diag.range.start >= line_end {
            break;
        }
        let s = diag.range.start.max(line_start);
        let e = diag.range.end.min(line_end);
        if s < e {
            let color = match diag.severity {
                DiagnosticSeverity::Error => diagnostic_colors.0,
                DiagnosticSeverity::Warning => diagnostic_colors.1,
                DiagnosticSeverity::Info => diagnostic_colors.2,
                DiagnosticSeverity::Hint => diagnostic_colors.3,
            };
            diag_styles.push((
                s..e,
                HighlightStyle {
                    underline: Some(UnderlineStyle {
                        color: Some(color),
                        thickness: px(1.),
                        wavy: true,
                    }),
                    ..Default::default()
                },
            ));
        }
    }
    if !diag_styles.is_empty() {
        styles = gpui_kit::combine_highlights(diag_styles, styles).collect();
    }

    let base_text_style = TextStyle {
        font_family: font.family.clone(),
        font_features: font.features.clone(),
        font_fallbacks: font.fallbacks.clone(),
        font_weight: font.weight,
        font_style: font.style,
        color: foreground,
        ..Default::default()
    };

    // Convert source styles into contiguous local (0..line_str.len()) runs.
    let mut local_runs: Vec<(Range<usize>, TextRun)> = Vec::with_capacity(styles.len().max(1));
    let mut cursor = 0usize;
    for (range, hl) in styles {
        let s = snap_char_boundary_left(line_str, range.start.saturating_sub(line_start));
        let e = snap_char_boundary_right(line_str, range.end.saturating_sub(line_start));
        let s = s.max(cursor);
        if s > cursor {
            local_runs.push((
                cursor..s,
                base_text_style.clone().to_run(s - cursor),
            ));
        }
        if e > s {
            let run = base_text_style.clone().highlight(hl).to_run(e - s);
            local_runs.push((s..e, run));
            cursor = e;
        }
    }
    if cursor < line_str.len() {
        local_runs.push((
            cursor..line_str.len(),
            base_text_style.clone().to_run(line_str.len() - cursor),
        ));
    }

    let has_tabs = line_str.as_bytes().contains(&b'\t');
    if !has_tabs && line_hints.is_empty() {
        let runs = local_runs.into_iter().map(|(_, r)| r).collect();
        return LineBuildOutput {
            display_text: SharedString::from(line_str.to_owned()),
            runs,
            map: LineDisplayMap::Identity(line_str.len()),
            annotation_checks,
        };
    }

    // Build expanded display text (tabs -> spaces to tab stop, plus inline hints).
    let tab_size = tab_size.max(1);
    let mut display = String::with_capacity(line_str.len() + line_hints.len() * 12 + 16);
    let mut runs: Vec<TextRun> = Vec::with_capacity(local_runs.len() + line_hints.len() + 4);
    let mut segments: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    let mut col = 0usize;
    let mut hint_idx = 0usize;

    let emit_hints = |at: usize,
                      hint_idx: &mut usize,
                      display: &mut String,
                      runs: &mut Vec<TextRun>,
                      segments: &mut Vec<(Range<usize>, Range<usize>)>,
                      col: &mut usize| {
        while *hint_idx < line_hints.len() && line_hints[*hint_idx].0 == at {
            let label = line_hints[*hint_idx].1;
            if !label.is_empty() {
                let d_start = display.len();
                display.push_str(label.as_ref());
                let d_end = display.len();
                *col += label.chars().count();
                segments.push((at..at, d_start..d_end));
                runs.push(TextRun {
                    len: d_end - d_start,
                    font: font.clone(),
                    color: muted_foreground,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                });
            }
            *hint_idx += 1;
        }
    };

    for (range, run_template) in local_runs {
        let mut pos = range.start;
        while pos < range.end {
            emit_hints(
                pos,
                &mut hint_idx,
                &mut display,
                &mut runs,
                &mut segments,
                &mut col,
            );
            let next_hint = line_hints
                .get(hint_idx)
                .map_or(range.end, |(at, _)| (*at).min(range.end));
            let slice = &line_str[pos..next_hint];
            if let Some(rel_tab) = slice.find('\t') {
                if rel_tab > 0 {
                    let chunk = &slice[..rel_tab];
                    let d_start = display.len();
                    display.push_str(chunk);
                    let d_end = display.len();
                    col += chunk.chars().count();
                    segments.push((pos..pos + rel_tab, d_start..d_end));
                    push_or_merge_run(&mut runs, TextRun { len: d_end - d_start, ..run_template.clone() });
                    pos += rel_tab;
                }
                // Emit tab as spaces to next tab stop.
                let spaces = tab_size - (col % tab_size);
                let d_start = display.len();
                for _ in 0..spaces {
                    display.push(' ');
                }
                let d_end = display.len();
                col += spaces;
                segments.push((pos..pos + 1, d_start..d_end));
                push_or_merge_run(&mut runs, TextRun { len: d_end - d_start, ..run_template.clone() });
                pos += 1;
            } else if !slice.is_empty() {
                let d_start = display.len();
                display.push_str(slice);
                let d_end = display.len();
                col += slice.chars().count();
                segments.push((pos..next_hint, d_start..d_end));
                push_or_merge_run(&mut runs, TextRun { len: d_end - d_start, ..run_template.clone() });
                pos = next_hint;
            }
        }
    }
    emit_hints(
        line_str.len(),
        &mut hint_idx,
        &mut display,
        &mut runs,
        &mut segments,
        &mut col,
    );

    let display_len = display.len();
    LineBuildOutput {
        display_text: SharedString::from(display),
        runs,
        map: LineDisplayMap::Mapped {
            source_len: line_str.len(),
            display_len,
            segments,
        },
        annotation_checks,
    }
}

fn push_or_merge_run(runs: &mut Vec<TextRun>, run: TextRun) {
    if run.len == 0 {
        return;
    }
    if let Some(last) = runs.last_mut()
        && last.font == run.font
        && last.color == run.color
        && last.background_color == run.background_color
        && last.underline == run.underline
        && last.strikethrough == run.strikethrough
    {
        last.len += run.len;
    } else {
        runs.push(run);
    }
}

fn snap_char_boundary_left(s: &str, mut index: usize) -> usize {
    index = index.min(s.len());
    while index > 0 && !s.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn snap_char_boundary_right(s: &str, mut index: usize) -> usize {
    index = index.min(s.len());
    while index < s.len() && !s.is_char_boundary(index) {
        index += 1;
    }
    index
}
