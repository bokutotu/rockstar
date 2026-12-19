//! Display-row projection for folds, above-line CodeLens rows and soft wraps.
use std::ops::Range;

use unicode_width::UnicodeWidthStr as _;

use crate::file_buffer::FileBuffer;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FoldSpan {
    pub start_line: usize,
    pub end_line: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HiddenRun {
    /// Hidden buffer lines [start, end).
    lines: Range<usize>,
    /// Total hidden lines strictly before this run.
    hidden_before: usize,
}

impl HiddenRun {
    fn base_start(&self) -> usize {
        self.lines.start - self.hidden_before
    }
}

/// Fenwick tree of continuation counts, indexed by buffer line. Measuring a
/// newly visible line must not require moving every row below it in the file.
#[derive(Default)]
struct WrapRows {
    columns: usize,
    total: usize,
    sums: Vec<usize>,
}

impl WrapRows {
    fn before(&self, mut line: usize) -> usize {
        if self.total == 0 {
            return 0;
        }
        let mut sum = 0;
        while line > 0 {
            sum += self.sums[line - 1];
            line &= line - 1;
        }
        sum
    }

    fn set(&mut self, line: usize, count: usize) -> bool {
        let old = self.before(line + 1) - self.before(line);
        if count == old {
            return false;
        }
        self.total = self.total - old + count;
        let mut i = line;
        while i < self.sums.len() {
            self.sums[i] = self.sums[i] - old + count;
            i |= i + 1;
        }
        true
    }
}

#[derive(Default)]
pub(crate) struct DisplayProjection {
    buffer_lines: usize,
    pub(crate) diff: Option<crate::diff::DiffRows>,
    hidden_runs: Vec<HiddenRun>,
    total_hidden: usize,
    /// Visible buffer lines that carry an above-line CodeLens row, sorted and unique.
    lens_lines: Vec<usize>,
    /// Fold-adjusted base rows for each entry in `lens_lines`, sorted and unique.
    lens_base_rows: Vec<usize>,
    /// Rows occupied by the CodeLens rows before soft wrapping.
    lens_display_rows: Vec<usize>,
    wraps: WrapRows,
}

impl DisplayProjection {
    pub(crate) fn rebuild(
        &mut self,
        buffer_lines: usize,
        folds: &[FoldSpan],
        mut lens_lines: Vec<usize>,
    ) {
        self.buffer_lines = buffer_lines;
        if self.diff.is_some() {
            // Folds and CodeLens rows cannot displace one side independently.
            return;
        }
        let previous_folds = std::mem::take(&mut self.hidden_runs);
        self.total_hidden = 0;

        if buffer_lines > 0 && !folds.is_empty() {
            let mut ranges: Vec<Range<usize>> = folds
                .iter()
                .filter_map(|fold| {
                    let start = (fold.start_line + 1).min(buffer_lines);
                    let end = fold.end_line.min(buffer_lines);
                    (start < end).then_some(start..end)
                })
                .collect();
            ranges.sort_unstable_by_key(|r| (r.start, r.end));
            for range in ranges {
                if let Some(last) = self.hidden_runs.last_mut()
                    && range.start <= last.lines.end
                {
                    let extra = range.end.saturating_sub(last.lines.end);
                    last.lines.end = last.lines.end.max(range.end);
                    self.total_hidden += extra;
                } else {
                    let hidden_before = self.total_hidden;
                    self.total_hidden += range.len();
                    self.hidden_runs.push(HiddenRun {
                        lines: range,
                        hidden_before,
                    });
                }
            }
        }

        if self.wraps.sums.len() != buffer_lines || self.hidden_runs != previous_folds {
            self.wraps = WrapRows::default();
        }
        lens_lines.retain(|&line| line < buffer_lines && !self.is_line_hidden(line));
        lens_lines.sort_unstable();
        lens_lines.dedup();
        self.lens_lines = lens_lines;
        self.lens_base_rows = self
            .lens_lines
            .iter()
            .filter_map(|&line| self.line_to_base_row(line))
            .collect();
        self.lens_display_rows = self
            .lens_base_rows
            .iter()
            .enumerate()
            .map(|(i, &base)| base + i)
            .collect();
    }

    /// Seed offscreen heights without shaping the entire document. Visible
    /// rows are corrected from actual glyph positions before the same paint.
    pub(crate) fn estimate_wraps(&mut self, buffer: &FileBuffer, columns: usize) {
        if self.diff.is_some() || self.wraps.columns == columns {
            return;
        }
        self.wraps.columns = columns;
        self.wraps.total = 0;
        self.wraps.sums.clear();
        self.wraps.sums.resize(self.buffer_lines, 0);
        // Build the tree in one pass. Short lines don't need a text scan.
        for line in 0..self.buffer_lines {
            let range = buffer.line_range(line);
            if range.len() > columns && !self.is_line_hidden(line) {
                let text = &buffer.text[range];
                let width = if text.is_ascii() {
                    text.len()
                } else {
                    text.width()
                };
                let wraps = width.saturating_sub(1) / columns;
                self.wraps.sums[line] += wraps;
                self.wraps.total += wraps;
            }
            let parent = line | (line + 1);
            if parent < self.buffer_lines {
                self.wraps.sums[parent] += self.wraps.sums[line];
            }
        }
    }

    pub(crate) fn set_wrap_count(&mut self, line: usize, count: usize) -> bool {
        self.diff.is_none() && !self.is_line_hidden(line) && self.wraps.set(line, count)
    }

    pub(crate) fn has_wraps(&self) -> bool {
        self.wraps.total != 0
    }

    pub(crate) fn buffer_line_count(&self) -> usize {
        self.buffer_lines
    }

    pub(crate) fn display_row_count(&self) -> usize {
        if let Some(diff) = &self.diff {
            // The buffer may have grown while a new comparison is pending.
            return diff.count.max(diff.row(self.buffer_lines.saturating_sub(1)) + 1);
        }
        self.buffer_lines.saturating_sub(self.total_hidden)
            + self.lens_display_rows.len()
            + self.wraps.total
    }

    pub(crate) fn is_line_hidden(&self, line: usize) -> bool {
        if self.hidden_runs.is_empty() {
            return false;
        }
        let idx = self
            .hidden_runs
            .partition_point(|run| run.lines.end <= line);
        self.hidden_runs
            .get(idx)
            .is_some_and(|run| run.lines.start <= line)
    }

    pub(crate) fn has_lens_row(&self, line: usize) -> bool {
        self.lens_lines.binary_search(&line).is_ok()
    }

    fn hidden_before(&self, idx: usize) -> usize {
        self.hidden_runs
            .get(idx)
            .map_or(self.total_hidden, |run| run.hidden_before)
    }

    fn line_to_base_row(&self, line: usize) -> Option<usize> {
        if line >= self.buffer_lines {
            return None;
        }
        if self.hidden_runs.is_empty() {
            return Some(line);
        }
        let idx = self
            .hidden_runs
            .partition_point(|run| run.lines.end <= line);
        if self
            .hidden_runs
            .get(idx)
            .is_some_and(|run| run.lines.start <= line)
        {
            return None;
        }
        Some(line - self.hidden_before(idx))
    }

    fn nearest_base_row(&self, line: usize) -> usize {
        if self.buffer_lines == 0 {
            return 0;
        }
        let line = line.min(self.buffer_lines - 1);
        if let Some(base) = self.line_to_base_row(line) {
            return base;
        }
        let idx = self
            .hidden_runs
            .partition_point(|run| run.lines.end <= line);
        let visible_before = self
            .hidden_runs
            .get(idx)
            .map_or(self.buffer_lines - self.total_hidden, HiddenRun::base_start);
        visible_before.saturating_sub(1)
    }

    fn with_lenses(&self, base_row: usize) -> usize {
        base_row + self.lens_base_rows.partition_point(|&r| r <= base_row)
    }

    fn without_lenses(&self, display_row: usize) -> usize {
        display_row - self.lens_display_rows.partition_point(|&r| r < display_row)
    }

    fn base_row_to_line(&self, base_row: usize) -> usize {
        let visible_count = self.buffer_lines.saturating_sub(self.total_hidden);
        if visible_count == 0 {
            return 0;
        }
        let base_row = base_row.min(visible_count - 1);
        if self.hidden_runs.is_empty() {
            return base_row;
        }
        let idx = self
            .hidden_runs
            .partition_point(|run| run.base_start() <= base_row);
        (base_row + self.hidden_before(idx)).min(self.buffer_lines - 1)
    }

    /// Display row of the source text for `line` (below its CodeLens row, if any).
    pub(crate) fn line_to_display_row(&self, line: usize) -> usize {
        if let Some(diff) = &self.diff {
            return diff.row(line);
        }
        let base = self.nearest_base_row(line);
        self.with_lenses(base) + self.wraps.before(self.base_row_to_line(base))
    }

    /// First display row belonging to `line` (its CodeLens row if present, else its text row).
    pub(crate) fn line_block_start(&self, line: usize) -> usize {
        self.line_to_display_row(line)
            .saturating_sub(usize::from(self.has_lens_row(line)))
    }

    /// Buffer line owning `display_row` (returns the target line for a CodeLens row too).
    pub(crate) fn display_row_to_line(&self, display_row: usize) -> usize {
        if self.buffer_lines == 0 {
            return 0;
        }
        let max_row = self.display_row_count().saturating_sub(1);
        let display_row = display_row.min(max_row);
        if let Some(diff) = &self.diff {
            return diff.line(display_row).min(self.buffer_lines - 1);
        }
        if !self.has_wraps() {
            return self.base_row_to_line(self.without_lenses(display_row));
        }
        // Find the last visible line whose block starts at or above this row.
        let mut low = 0;
        let mut high = display_row.min(self.buffer_lines - self.total_hidden - 1);
        while low < high {
            let mid = (low + high).div_ceil(2);
            if self.line_block_start(self.base_row_to_line(mid)) <= display_row {
                low = mid;
            } else {
                high = mid - 1;
            }
        }
        self.base_row_to_line(low)
    }

    /// Like a vertical arrow, step through text rows but not CodeLens labels.
    pub(crate) fn move_text_rows(&self, row: usize, down: bool, count: usize) -> usize {
        let lenses_before = self.lens_lines.partition_point(|&line| {
            self.line_block_start(line) < row
        });
        let text_row = row - lenses_before;
        let last = self.display_row_count() - self.lens_lines.len() - 1;
        let target = if down {
            text_row.saturating_add(count).min(last)
        } else {
            text_row.saturating_sub(count)
        };
        // In text-only coordinates each lens is at the start of its line.
        let lenses_before_target = self.lens_lines.partition_point(|&line| {
            self.nearest_base_row(line) + self.wraps.before(line) <= target
        });
        target + lenses_before_target
    }

    /// Collect all non-hidden buffer lines overlapping `display_rows`.
    pub(crate) fn visible_lines(&self, display_rows: Range<usize>) -> Vec<usize> {
        let total = self.display_row_count();
        if total == 0 || display_rows.start >= total || display_rows.is_empty() {
            return Vec::new();
        }
        let start_row = display_rows.start;
        let end_row = display_rows.end.min(total);
        let first_line = self.display_row_to_line(start_row);
        let last_line = self.display_row_to_line(end_row - 1);
        if let Some(diff) = &self.diff {
            return (first_line..=last_line)
                .filter(|&line| display_rows.contains(&diff.row(line)))
                .collect();
        }

        let mut lines = Vec::with_capacity(end_row - start_row + 1);
        let mut line = first_line;
        while line <= last_line {
            if !self.hidden_runs.is_empty() {
                let idx = self
                    .hidden_runs
                    .partition_point(|run| run.lines.end <= line);
                if let Some(run) = self.hidden_runs.get(idx)
                    && run.lines.start <= line
                {
                    line = run.lines.end;
                    continue;
                }
            }
            lines.push(line);
            line += 1;
        }
        lines
    }
}
