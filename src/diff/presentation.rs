//! Align the two editor surfaces without inserting padding into either buffer.
use super::model::DiffHunk;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DiffSide {
    Before,
    After,
    Worktree,
}

struct Span {
    lines: Range<usize>,
    rows: Range<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowKind {
    Context,
    Changed,
    Gap,
}

/// Only changed spans need storage. The difference between a span's two end
/// offsets is the cumulative number of spacer rows on that side.
pub(crate) struct DiffRows {
    pub side: DiffSide,
    spans: Vec<Span>,
    pub count: usize,
}

impl DiffRows {
    pub(super) fn pair(
        hunks: &[DiffHunk],
        old_lines: usize,
        new_lines: usize,
        editable: bool,
    ) -> [Self; 2] {
        let mut old = Vec::with_capacity(hunks.len());
        let mut new = Vec::with_capacity(hunks.len());
        let (mut old_pad, mut new_pad) = (0, 0);
        for hunk in hunks {
            let start = hunk.old_lines.start + old_pad;
            let end = start + hunk.old_lines.len().max(hunk.new_lines.len());
            old.push(Span {
                lines: hunk.old_lines.clone(),
                rows: start..end,
            });
            new.push(Span {
                lines: hunk.new_lines.clone(),
                rows: start..end,
            });
            old_pad = end - hunk.old_lines.end;
            new_pad = end - hunk.new_lines.end;
        }
        // FileBuffer also has a cursor position following a final newline.
        let count = (old_lines + old_pad).max(new_lines + new_pad);
        [
            Self {
                side: DiffSide::Before,
                spans: old,
                count,
            },
            Self {
                side: if editable {
                    DiffSide::Worktree
                } else {
                    DiffSide::After
                },
                spans: new,
                count,
            },
        ]
    }

    pub(crate) fn row(&self, line: usize) -> usize {
        let i = self.spans.partition_point(|span| span.lines.end <= line);
        line + self.padding(i)
    }

    /// A click within padding maps to the next source line, never a fake line.
    pub(crate) fn line(&self, row: usize) -> usize {
        let i = self.spans.partition_point(|span| span.rows.end <= row);
        let line = row - self.padding(i);
        self.spans
            .get(i)
            .map_or(line, |span| line.min(span.lines.end))
    }

    fn padding(&self, i: usize) -> usize {
        self.spans[..i]
            .last()
            .map_or(0, |s| s.rows.end - s.lines.end)
    }

    pub(crate) fn kind(&self, row: usize) -> RowKind {
        let i = self.spans.partition_point(|span| span.rows.end <= row);
        match self.spans.get(i) {
            Some(span) if row >= span.rows.start => {
                if row - span.rows.start < span.lines.len() {
                    RowKind::Changed
                } else {
                    RowKind::Gap
                }
            }
            _ => RowKind::Context,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alignment_keeps_gaps_out_of_source_coordinates() {
        let hunks = [
            DiffHunk {
                old_lines: 0..0,
                new_lines: 0..2,
            },
            DiffHunk {
                old_lines: 1..4,
                new_lines: 3..4,
            },
            DiffHunk {
                old_lines: 5..6,
                new_lines: 5..5,
            },
        ];
        let [left, right] = DiffRows::pair(&hunks, 7, 6, true);
        assert_eq!(left.count, right.count);
        assert_eq!(left.row(0), right.row(2));
        assert_eq!(left.row(4), right.row(4));
        assert_eq!(left.kind(1), RowKind::Gap);
        assert_eq!(right.kind(3), RowKind::Changed);
        assert_eq!(right.kind(4), RowKind::Gap);
        assert_eq!(right.line(4), 4);
        assert_eq!(right.kind(6), RowKind::Context);
        for (rows, len) in [(&left, 7), (&right, 6)] {
            for line in 0..len {
                assert_eq!(rows.line(rows.row(line)), line);
            }
        }
    }
}
