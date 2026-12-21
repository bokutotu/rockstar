//! Fast, two-pass CommonMark + GFM + Math Markdown parser producing `markdown::mdast::Node`.
//!
//! Replaces `markdown::to_mdast` (`micromark` state-machine port) with a linear-time,
//! zero-backtracking byte scanner that:
//! - computes `(line, column)` lazily via binary search on a line-start offset table,
//! - skips plain prose/CJK runs via a 256-byte special-character lookup table,
//! - handles `$$`, `\[...\]`, `\(...\)`, single-line display `$$...$$`, opening/closing
//!   content on `$$` lines, `\text{...}` nested `$`, Japanese currency protection,
//!   and GFM table `|` inside math spans natively.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use markdown::{
    ParseOptions,
    mdast::{self, AlignKind, Node, ReferenceKind},
    unist::{Point, Position},
};

/// Public entry point mirroring `markdown::to_mdast` semantics while using the fast parser.
pub fn parse_mdast(source: &str, options: &ParseOptions) -> Node {
    let lines = LineIndex::new(source);
    let mut ctx = ParseCtx {
        source,
        lines: &lines,
        options,
        definitions: HashMap::new(),
        footnotes: HashSet::new(),
    };

    let full_slice = SliceMap::contiguous(source, 0..source.len());
    // Pass 0: collect link & footnote definitions so forward references resolve.
    ctx.collect_definitions(&full_slice);

    let children = ctx.parse_blocks(&full_slice, true);
    let pos = ctx.pos(0, source.len());
    Node::Root(mdast::Root {
        children,
        position: Some(pos),
    })
}

// ---------------------------------------------------------------------------
// Line index (lazy offset -> Point conversion in O(log L))
// ---------------------------------------------------------------------------

struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    fn new(source: &str) -> Self {
        let bytes = source.as_bytes();
        let mut starts = Vec::with_capacity((bytes.len() / 48).max(8));
        starts.push(0);
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'\n' => {
                    i += 1;
                    starts.push(i);
                }
                b'\r' => {
                    i += 1;
                    if i < bytes.len() && bytes[i] == b'\n' {
                        i += 1;
                    }
                    starts.push(i);
                }
                _ => i += 1,
            }
        }
        Self { starts }
    }

    #[inline]
    fn point(&self, source: &str, offset: usize) -> Point {
        let offset = offset.min(source.len());
        let line_idx = match self.starts.binary_search(&offset) {
            Ok(idx) => idx,
            Err(idx) => idx.saturating_sub(1),
        };
        let line_start = self.starts[line_idx];
        // Column is 1-based UTF-8 scalar count (matches unist / mdast).
        let col = source[line_start..offset].chars().count() + 1;
        Point {
            line: line_idx + 1,
            column: col,
            offset,
        }
    }
}

// ---------------------------------------------------------------------------
// SliceMap: zero-copy for top-level blocks, exact byte-offset mapping for
// blockquotes / list items with stripped line prefixes.
// ---------------------------------------------------------------------------

enum SliceMap<'a> {
    Contiguous {
        text: &'a str,
        base: usize,
    },
    Mapped {
        text: String,
        /// Sorted non-overlapping `(local_start, local_end, orig_start)` segments.
        segments: Vec<(usize, usize, usize)>,
        orig_start: usize,
        orig_end: usize,
    },
}

impl<'a> SliceMap<'a> {
    fn contiguous(source: &'a str, range: Range<usize>) -> Self {
        Self::Contiguous {
            text: &source[range.clone()],
            base: range.start,
        }
    }

    fn from_lines(source: &str, line_ranges: &[Range<usize>]) -> Self {
        if line_ranges.is_empty() {
            return Self::Contiguous { text: "", base: 0 };
        }
        // Fast path: if all ranges are strictly contiguous in `source`, stay zero-copy.
        let mut contiguous = true;
        for pair in line_ranges.windows(2) {
            if pair[0].end != pair[1].start {
                contiguous = false;
                break;
            }
        }
        if contiguous {
            let start = line_ranges.first().unwrap().start;
            let end = line_ranges.last().unwrap().end;
            // Borrow cannot tie to `'a` since `source` has shorter/same lifetime;
            // construct Mapped only when needed or use sub-slice helper.
            let mut text = String::with_capacity(end - start);
            text.push_str(&source[start..end]);
            return Self::Mapped {
                text,
                segments: vec![(0, end - start, start)],
                orig_start: start,
                orig_end: end,
            };
        }

        let total: usize = line_ranges.iter().map(|r| r.len()).sum();
        let mut text = String::with_capacity(total);
        let mut segments = Vec::with_capacity(line_ranges.len());
        for range in line_ranges {
            let local_start = text.len();
            text.push_str(&source[range.clone()]);
            let local_end = text.len();
            segments.push((local_start, local_end, range.start));
        }
        let orig_start = line_ranges.first().unwrap().start;
        let orig_end = line_ranges.last().unwrap().end;
        Self::Mapped {
            text,
            segments,
            orig_start,
            orig_end,
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
        match self {
            Self::Contiguous { text, .. } => text,
            Self::Mapped { text, .. } => text.as_str(),
        }
    }

    /// Map a local byte offset (start of a token) to original document byte offset.
    #[inline]
    fn map_start(&self, local: usize) -> usize {
        match self {
            Self::Contiguous { base, .. } => base + local,
            Self::Mapped {
                segments,
                orig_start,
                orig_end,
                ..
            } => {
                if segments.is_empty() {
                    return *orig_start;
                }
                let idx = segments.partition_point(|&(s, _, _)| s <= local);
                if idx == 0 {
                    return *orig_start;
                }
                let (s, e, orig) = segments[idx - 1];
                if local < e {
                    orig + (local - s)
                } else if idx < segments.len() {
                    segments[idx].2
                } else {
                    *orig_end
                }
            }
        }
    }

    /// Map a local byte end offset (exclusive) to original document byte offset.
    #[inline]
    fn map_end(&self, local: usize) -> usize {
        match self {
            Self::Contiguous { base, .. } => base + local,
            Self::Mapped {
                segments,
                orig_start,
                orig_end: _,
                ..
            } => {
                if segments.is_empty() || local == 0 {
                    return *orig_start;
                }
                let idx = segments.partition_point(|&(s, _, _)| s < local);
                if idx == 0 {
                    return *orig_start;
                }
                let (s, e, orig) = segments[idx - 1];
                orig + local.min(e) - s
            }
        }
    }

    fn sub(&self, range: Range<usize>) -> SliceMap<'_> {
        match self {
            Self::Contiguous { text, base } => SliceMap::Contiguous {
                text: &text[range.clone()],
                base: base + range.start,
            },
            Self::Mapped { text, segments, .. } => {
                let mut sub_segs = Vec::new();
                for &(s, e, orig) in segments {
                    if e <= range.start || s >= range.end {
                        continue;
                    }
                    let cs = s.max(range.start);
                    let ce = e.min(range.end);
                    sub_segs.push((cs - range.start, ce - range.start, orig + (cs - s)));
                }
                let orig_start = self.map_start(range.start);
                let orig_end = self.map_end(range.end);
                SliceMap::Mapped {
                    text: text[range].to_string(),
                    segments: sub_segs,
                    orig_start,
                    orig_end,
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Line splitting helper (preserves exact byte ranges & line endings)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct LineSlice {
    /// Start byte in current `SliceMap`.
    start: usize,
    /// End byte excluding `\r` / `\n`.
    content_end: usize,
    /// End byte including `\r\n` / `\n` / `\r`.
    end: usize,
}

fn split_lines(text: &str) -> Vec<LineSlice> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity((bytes.len() / 48).max(4));
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        while i < bytes.len() && bytes[i] != b'\n' && bytes[i] != b'\r' {
            i += 1;
        }
        let content_end = i;
        if i < bytes.len() {
            if bytes[i] == b'\r' {
                i += 1;
                if i < bytes.len() && bytes[i] == b'\n' {
                    i += 1;
                }
            } else {
                i += 1;
            }
        }
        out.push(LineSlice {
            start,
            content_end,
            end: i,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// Parser context
// ---------------------------------------------------------------------------

struct ParseCtx<'a> {
    source: &'a str,
    lines: &'a LineIndex,
    options: &'a ParseOptions,
    definitions: HashMap<String, (String, Option<String>)>,
    footnotes: HashSet<String>,
}

impl<'a> ParseCtx<'a> {
    #[inline]
    fn pos(&self, orig_start: usize, orig_end: usize) -> Position {
        Position {
            start: self.lines.point(self.source, orig_start),
            end: self.lines.point(self.source, orig_end),
        }
    }

    #[inline]
    fn mapped_pos(&self, slice: &SliceMap<'_>, local_start: usize, local_end: usize) -> Position {
        self.pos(slice.map_start(local_start), slice.map_end(local_end))
    }

    fn collect_definitions(&mut self, slice: &SliceMap<'_>) {
        let text = slice.as_str();
        let lines = split_lines(text);
        let mut i = 0;
        let mut in_fence: Option<(u8, usize)> = None;
        while i < lines.len() {
            let line = &text[lines[i].start..lines[i].content_end];
            let (indent, rest) = count_indent(line);
            if let Some((ch, len)) = in_fence {
                if indent <= 3 && is_closing_fence(rest, ch, len) {
                    in_fence = None;
                }
                i += 1;
                continue;
            }
            if indent <= 3 {
                if let Some((ch, len, _, _)) = parse_code_fence_open(rest) {
                    in_fence = Some((ch, len));
                    i += 1;
                    continue;
                }
                if let Some((id, _, _)) = parse_footnote_def_start(rest) {
                    self.footnotes.insert(normalize_label(&id));
                } else if let Some((label, url, title, consumed)) =
                    parse_link_definition(text, &lines, i)
                {
                    let key = normalize_label(&label);
                    self.definitions.entry(key).or_insert((url, title));
                    i += consumed;
                    continue;
                }
            }
            i += 1;
        }
    }

    // -----------------------------------------------------------------------
    // Block pass
    // -----------------------------------------------------------------------

    fn parse_blocks(&self, slice: &SliceMap<'_>, is_root: bool) -> Vec<Node> {
        let text = slice.as_str();
        let lines = split_lines(text);
        let mut blocks = Vec::new();
        let mut i = 0;

        // Frontmatter at start of document (only when enabled).
        if is_root && self.options.constructs.frontmatter && !lines.is_empty() {
            if let Some((node, next)) = self.try_frontmatter(slice, text, &lines) {
                blocks.push(node);
                i = next;
            }
        }

        while i < lines.len() {
            let line = &text[lines[i].start..lines[i].content_end];
            if is_blank(line) {
                i += 1;
                continue;
            }

            let (indent, rest) = count_indent(line);

            // 1. Indented code block (4+ spaces)
            if self.options.constructs.code_indented && indent >= 4 {
                let (node, next) = self.parse_indented_code(slice, text, &lines, i);
                blocks.push(node);
                i = next;
                continue;
            }

            // 2. ATX Heading (# .. ######)
            if indent <= 3
                && self.options.constructs.heading_atx
                && let Some((depth, content_start_in_line, content_end_in_line)) =
                    parse_atx_heading(rest, line.len() - rest.len())
            {
                let start = lines[i].start;
                let end = lines[i].content_end;
                let inner_start = lines[i].start + content_start_in_line;
                let inner_end = lines[i].start + content_end_in_line;
                let children = if inner_start < inner_end {
                    self.parse_inlines(&slice.sub(inner_start..inner_end))
                } else {
                    Vec::new()
                };
                blocks.push(Node::Heading(mdast::Heading {
                    depth,
                    children,
                    position: Some(self.mapped_pos(slice, start, end)),
                }));
                i += 1;
                continue;
            }

            // 3. Thematic break (---, ***, ___)
            if indent <= 3
                && self.options.constructs.thematic_break
                && is_thematic_break(rest)
            {
                blocks.push(Node::ThematicBreak(mdast::ThematicBreak {
                    position: Some(self.mapped_pos(slice, lines[i].start, lines[i].content_end)),
                }));
                i += 1;
                continue;
            }

            // 4. Fenced code block (``` or ~~~)
            if indent <= 3
                && self.options.constructs.code_fenced
                && let Some((ch, fence_len, lang, meta)) = parse_code_fence_open(rest)
            {
                let (node, next) =
                    self.parse_fenced_code(slice, text, &lines, i, indent, ch, fence_len, lang, meta);
                blocks.push(node);
                i = next;
                continue;
            }

            // 5. Block Math (`$$` or `\[...\]`)
            if indent <= 3 && self.options.constructs.math_flow {
                if let Some((node, next)) = self.try_math_block_dollar(slice, text, &lines, i) {
                    blocks.push(node);
                    i = next;
                    continue;
                }
                if let Some((node, next)) = self.try_math_block_bracket(slice, text, &lines, i) {
                    blocks.push(node);
                    i = next;
                    continue;
                }
            }

            // 6. MDX Flow Expression (`{ ... }`)
            if indent <= 3
                && self.options.constructs.mdx_expression_flow
                && rest.starts_with('{')
            {
                if let Some((node, next)) = self.try_mdx_flow_expr(slice, text, &lines, i) {
                    blocks.push(node);
                    i = next;
                    continue;
                }
            }

            // 7. Blockquote (`>`)
            if indent <= 3
                && self.options.constructs.block_quote
                && rest.starts_with('>')
            {
                let (node, next) = self.parse_blockquote(slice, text, &lines, i);
                blocks.push(node);
                i = next;
                continue;
            }

            // 8. List (`-`, `*`, `+`, `1.`, `1)`)
            if indent <= 3
                && self.options.constructs.list_item
                && parse_list_marker(rest).is_some()
            {
                let (node, next) = self.parse_list(slice, text, &lines, i);
                blocks.push(node);
                i = next;
                continue;
            }

            // 9. Footnote definition (`[^id]: ...`)
            if indent <= 3
                && self.options.constructs.gfm_footnote_definition
                && parse_footnote_def_start(rest).is_some()
            {
                let (node, next) = self.parse_footnote_definition(slice, text, &lines, i);
                blocks.push(node);
                i = next;
                continue;
            }

            // 10. Link definition (`[label]: url "title"`)
            if indent <= 3
                && self.options.constructs.definition
                && let Some((label, url, title, consumed)) =
                    parse_link_definition(text, &lines, i)
            {
                let start = lines[i].start;
                let end = lines[i + consumed - 1].content_end;
                blocks.push(Node::Definition(mdast::Definition {
                    url,
                    title,
                    identifier: normalize_label(&label),
                    label: Some(label),
                    position: Some(self.mapped_pos(slice, start, end)),
                }));
                i += consumed;
                continue;
            }

            // 11. HTML block
            if indent <= 3 && self.options.constructs.html_flow {
                if let Some((node, next)) = self.try_html_block(slice, text, &lines, i, rest) {
                    blocks.push(node);
                    i = next;
                    continue;
                }
            }

            // 12. GFM Table (header row + delimiter row)
            if indent <= 3
                && self.options.constructs.gfm_table
                && i + 1 < lines.len()
            {
                if let Some((node, next)) = self.try_gfm_table(slice, text, &lines, i) {
                    blocks.push(node);
                    i = next;
                    continue;
                }
            }

            // 13. Paragraph (or Setext Heading if underlined with === / ---)
            let (node, next) = self.parse_paragraph_or_setext(slice, text, &lines, i);
            blocks.push(node);
            i = next;
        }

        blocks
    }

    fn try_frontmatter(
        &self,
        slice: &SliceMap<'_>,
        text: &str,
        lines: &[LineSlice],
    ) -> Option<(Node, usize)> {
        let first = &text[lines[0].start..lines[0].content_end];
        let (fence, is_yaml) = if first == "---" {
            ("---", true)
        } else if first == "+++" {
            ("+++", false)
        } else {
            return None;
        };
        for j in 1..lines.len() {
            let line = &text[lines[j].start..lines[j].content_end];
            if line == fence {
                let value = if j == 1 {
                    String::new()
                } else {
                    text[lines[1].start..lines[j - 1].content_end].to_string()
                };
                let pos = Some(self.mapped_pos(slice, lines[0].start, lines[j].content_end));
                let node = if is_yaml {
                    Node::Yaml(mdast::Yaml {
                        value,
                        position: pos,
                    })
                } else {
                    Node::Toml(mdast::Toml {
                        value,
                        position: pos,
                    })
                };
                return Some((node, j + 1));
            }
        }
        None
    }

    fn parse_indented_code(
        &self,
        slice: &SliceMap<'_>,
        text: &str,
        lines: &[LineSlice],
        start_idx: usize,
    ) -> (Node, usize) {
        let mut j = start_idx;
        let mut last_non_blank = start_idx;
        while j < lines.len() {
            let line = &text[lines[j].start..lines[j].content_end];
            if is_blank(line) {
                j += 1;
                continue;
            }
            let (indent, _) = count_indent(line);
            if indent >= 4 {
                last_non_blank = j;
                j += 1;
            } else {
                break;
            }
        }

        let mut value = String::new();
        for k in start_idx..=last_non_blank {
            if k > start_idx {
                value.push('\n');
            }
            let line = &text[lines[k].start..lines[k].content_end];
            let stripped = strip_indent(line, 4);
            value.push_str(stripped);
        }
        let pos = Some(self.mapped_pos(
            slice,
            lines[start_idx].start,
            lines[last_non_blank].content_end,
        ));
        (
            Node::Code(mdast::Code {
                value,
                lang: None,
                meta: None,
                position: pos,
            }),
            last_non_blank + 1,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn parse_fenced_code(
        &self,
        slice: &SliceMap<'_>,
        text: &str,
        lines: &[LineSlice],
        start_idx: usize,
        open_indent: usize,
        fence_char: u8,
        fence_len: usize,
        lang: Option<String>,
        meta: Option<String>,
    ) -> (Node, usize) {
        let mut j = start_idx + 1;
        let mut end_line = lines.len().saturating_sub(1);
        let mut closed = false;
        while j < lines.len() {
            let line = &text[lines[j].start..lines[j].content_end];
            let (indent, rest) = count_indent(line);
            if indent <= 3 && is_closing_fence(rest, fence_char, fence_len) {
                end_line = j;
                closed = true;
                break;
            }
            j += 1;
        }
        let content_end_idx = if closed { end_line } else { lines.len() };
        let mut value = String::new();
        for k in (start_idx + 1)..content_end_idx {
            if k > start_idx + 1 {
                value.push('\n');
            }
            let line = &text[lines[k].start..lines[k].content_end];
            value.push_str(strip_indent(line, open_indent));
        }
        let pos_end = if closed {
            lines[end_line].content_end
        } else {
            lines[lines.len() - 1].content_end
        };
        let next = if closed { end_line + 1 } else { lines.len() };
        (
            Node::Code(mdast::Code {
                value,
                lang,
                meta,
                position: Some(self.mapped_pos(slice, lines[start_idx].start, pos_end)),
            }),
            next,
        )
    }

    /// Block math delimited by `$$ ... $$`.
    /// Supports:
    /// - Multi-line `$$\n...\n$$`
    /// - Content on opening line: `$$\begin{aligned}\n...\n\end{aligned}$$` or `$$ x^2\n+ 1\n$$`
    /// - Closing `$$` at end of a content line: `$$\nx^2 + 1 $$`
    /// - Standalone single-line display block: `$$E = mc^2$$` (when nothing else is on the line)
    fn try_math_block_dollar(
        &self,
        slice: &SliceMap<'_>,
        text: &str,
        lines: &[LineSlice],
        start_idx: usize,
    ) -> Option<(Node, usize)> {
        let line = &text[lines[start_idx].start..lines[start_idx].content_end];
        let (open_indent, rest) = count_indent(line);
        if !rest.starts_with("$$") {
            return None;
        }
        let fence_len = rest.bytes().take_while(|&b| b == b'$').count();
        let after_open = &rest[fence_len..];

        // Single-line `$$ ... $$`: only treat as BlockMath when the ENTIRE line is a single
        // `$$...$$` block (e.g. `$$E = mc^2$$`, NOT `$$a$$ and $$b$$`).
        if let Some(close_pos) = find_unescaped_dollar_run(after_open, fence_len) {
            let after_close = &after_open[close_pos + fence_len..];
            if after_close.trim().is_empty() {
                let body = after_open[..close_pos].trim().to_string();
                let pos = Some(self.mapped_pos(
                    slice,
                    lines[start_idx].start,
                    lines[start_idx].content_end,
                ));
                return Some((
                    Node::Math(mdast::Math {
                        value: body,
                        meta: None,
                        position: pos,
                    }),
                    start_idx + 1,
                ));
            }
            // Multiple `$$` on same line with prose (e.g. `$$a$$ and $$b$$`): let paragraph/inline handle it.
            return None;
        }

        // Multi-line `$$` block: preserve any non-empty content on the opening line!
        let mut body_lines: Vec<String> = Vec::new();
        let open_tail = after_open.trim();
        if !open_tail.is_empty() {
            body_lines.push(open_tail.to_string());
        }

        let mut j = start_idx + 1;
        let mut closed = false;
        let mut end_line = lines.len() - 1;

        while j < lines.len() {
            let cur = &text[lines[j].start..lines[j].content_end];
            let stripped = strip_indent(cur, open_indent);
            let trimmed_end = stripped.trim_end();

            // Standalone closing fence (allowing optional whitespace; indented up to 3 spaces
            // OR same indent as opener).
            let (cur_indent, cur_rest) = count_indent(cur);
            if cur_indent <= 3 && is_closing_fence(cur_rest, b'$', fence_len) {
                end_line = j;
                closed = true;
                break;
            }

            // Closing `$$` at the end of a content line (e.g. `\end{aligned}$$` or `x^2 + 1 $$`).
            if trimmed_end.len() >= fence_len
                && trimmed_end.as_bytes()[trimmed_end.len() - fence_len..]
                    .iter()
                    .all(|&b| b == b'$')
                && !is_escaped_at(trimmed_end.as_bytes(), trimmed_end.len() - fence_len)
            {
                let before = trimmed_end[..trimmed_end.len() - fence_len].trim_end();
                if !before.is_empty() {
                    body_lines.push(before.to_string());
                }
                end_line = j;
                closed = true;
                break;
            }

            body_lines.push(stripped.to_string());
            j += 1;
        }

        let value = body_lines.join("\n");
        let pos_end = lines[end_line].content_end;
        let next = if closed { end_line + 1 } else { lines.len() };
        Some((
            Node::Math(mdast::Math {
                value,
                meta: None,
                position: Some(self.mapped_pos(slice, lines[start_idx].start, pos_end)),
            }),
            next,
        ))
    }

    /// Block math delimited by `\[ ... \]`.
    fn try_math_block_bracket(
        &self,
        slice: &SliceMap<'_>,
        text: &str,
        lines: &[LineSlice],
        start_idx: usize,
    ) -> Option<(Node, usize)> {
        let line = &text[lines[start_idx].start..lines[start_idx].content_end];
        let (open_indent, rest) = count_indent(line);
        if !rest.starts_with(r"\[") {
            return None;
        }
        let after_open = &rest[2..];

        // Single-line `\[ ... \]`
        if let Some(close_pos) = find_unescaped_close_bracket(after_open) {
            if after_open[close_pos + 2..].trim().is_empty() {
                let body = after_open[..close_pos].trim().to_string();
                let pos = Some(self.mapped_pos(
                    slice,
                    lines[start_idx].start,
                    lines[start_idx].content_end,
                ));
                return Some((
                    Node::Math(mdast::Math {
                        value: body,
                        meta: None,
                        position: pos,
                    }),
                    start_idx + 1,
                ));
            }
            return None;
        }

        // Multi-line `\[ ... \]`
        let mut body_lines: Vec<String> = Vec::new();
        let open_tail = after_open.trim();
        if !open_tail.is_empty() {
            body_lines.push(open_tail.to_string());
        }
        let mut j = start_idx + 1;
        let mut closed = false;
        let mut end_line = lines.len() - 1;
        while j < lines.len() {
            let cur = &text[lines[j].start..lines[j].content_end];
            let stripped = strip_indent(cur, open_indent);
            if let Some(close_pos) = find_unescaped_close_bracket(stripped) {
                if stripped[close_pos + 2..].trim().is_empty() {
                    let before = stripped[..close_pos].trim_end();
                    if !before.is_empty() {
                        body_lines.push(before.to_string());
                    }
                    end_line = j;
                    closed = true;
                    break;
                }
            }
            body_lines.push(stripped.to_string());
            j += 1;
        }
        if !closed {
            // Unclosed `\[`: do not swallow rest of document unless at EOF with no blank line.
            if body_lines.iter().any(|l| l.trim().is_empty()) {
                return None;
            }
        }
        let value = body_lines.join("\n");
        let pos_end = lines[end_line].content_end;
        let next = if closed { end_line + 1 } else { lines.len() };
        Some((
            Node::Math(mdast::Math {
                value,
                meta: None,
                position: Some(self.mapped_pos(slice, lines[start_idx].start, pos_end)),
            }),
            next,
        ))
    }

    fn try_mdx_flow_expr(
        &self,
        slice: &SliceMap<'_>,
        text: &str,
        lines: &[LineSlice],
        start_idx: usize,
    ) -> Option<(Node, usize)> {
        let start = lines[start_idx].start;
        let open_brace = text[start..lines[start_idx].content_end].find('{')? + start;
        let bytes = text.as_bytes();
        let mut depth = 0usize;
        let mut idx = open_brace;
        let mut close_brace = None;
        while idx < bytes.len() {
            match bytes[idx] {
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        close_brace = Some(idx);
                        break;
                    }
                }
                _ => {}
            }
            idx += 1;
        }
        let close_brace = close_brace?;
        // Find which line contains close_brace and make sure only whitespace follows on that line.
        let mut end_line = start_idx;
        while end_line + 1 < lines.len() && lines[end_line].end <= close_brace {
            end_line += 1;
        }
        if !text[close_brace + 1..lines[end_line].content_end]
            .trim()
            .is_empty()
        {
            return None;
        }
        let value = text[open_brace + 1..close_brace].to_string();
        let pos = Some(self.mapped_pos(slice, open_brace, close_brace + 1));
        Some((
            Node::MdxFlowExpression(mdast::MdxFlowExpression {
                value,
                position: pos,
                stops: Vec::new(),
            }),
            end_line + 1,
        ))
    }

    fn parse_blockquote(
        &self,
        slice: &SliceMap<'_>,
        text: &str,
        lines: &[LineSlice],
        start_idx: usize,
    ) -> (Node, usize) {
        let mut inner_ranges: Vec<Range<usize>> = Vec::new();
        let mut j = start_idx;
        while j < lines.len() {
            let line = &text[lines[j].start..lines[j].content_end];
            let (indent, rest) = count_indent(line);
            if indent <= 3 && rest.starts_with('>') {
                let gt_pos = lines[j].start + (line.len() - rest.len());
                let mut content_start = gt_pos + 1;
                if content_start < lines[j].content_end && text.as_bytes()[content_start] == b' ' {
                    content_start += 1;
                }
                let orig_s = slice.map_start(content_start);
                let orig_e = slice.map_end(lines[j].end);
                inner_ranges.push(orig_s..orig_e);
                j += 1;
            } else {
                break;
            }
        }
        let inner_slice = SliceMap::from_lines(self.source, &inner_ranges);
        let children = self.parse_blocks(&inner_slice, false);
        let pos = Some(self.mapped_pos(
            slice,
            lines[start_idx].start,
            lines[j - 1].content_end,
        ));
        (
            Node::Blockquote(mdast::Blockquote {
                children,
                position: pos,
            }),
            j,
        )
    }

    fn parse_list(
        &self,
        slice: &SliceMap<'_>,
        text: &str,
        lines: &[LineSlice],
        start_idx: usize,
    ) -> (Node, usize) {
        let first_line = &text[lines[start_idx].start..lines[start_idx].content_end];
        let (first_indent, first_rest) = count_indent(first_line);
        let first_marker = parse_list_marker(first_rest).unwrap();
        let ordered = first_marker.ordered;
        let start_num = first_marker.start;
        let delim = first_marker.delim;

        let mut items: Vec<Node> = Vec::new();
        let mut spread = false;
        let mut j = start_idx;

        while j < lines.len() {
            let line = &text[lines[j].start..lines[j].content_end];
            if is_blank(line) {
                // Peek ahead to see if another item of the same list follows.
                let mut k = j + 1;
                while k < lines.len()
                    && is_blank(&text[lines[k].start..lines[k].content_end])
                {
                    k += 1;
                }
                if k < lines.len() {
                    let next_line = &text[lines[k].start..lines[k].content_end];
                    let (ni, nr) = count_indent(next_line);
                    if ni <= first_indent + 3
                        && let Some(m) = parse_list_marker(nr)
                        && m.ordered == ordered
                        && m.delim == delim
                    {
                        spread = true;
                        j = k;
                        continue;
                    }
                }
                break;
            }

            let (indent, rest) = count_indent(line);
            let Some(marker) = parse_list_marker(rest) else {
                break;
            };
            if indent > first_indent + 3 || marker.ordered != ordered || marker.delim != delim {
                break;
            }

            let item_start_idx = j;
            let content_col = indent + marker.marker_len;
            let mut item_ranges: Vec<Range<usize>> = Vec::new();
            let mut item_spread = false;

            // First line of item (check GFM task list `[ ] ` / `[x] `).
            let marker_end_local =
                lines[j].start + (line.len() - rest.len()) + marker.marker_len;
            let mut first_content_local = marker_end_local;
            let mut checked = None;
            if self.options.constructs.gfm_task_list_item {
                let after_marker = &text[marker_end_local..lines[j].content_end];
                if let Some((is_checked, skip)) = parse_task_check(after_marker) {
                    checked = Some(is_checked);
                    first_content_local += skip;
                }
            }
            item_ranges.push(slice.map_start(first_content_local)..slice.map_end(lines[j].end));
            j += 1;

            // Continuation lines for this list item.
            let mut blank_run_start: Option<usize> = None;
            let mut last_item_line = item_start_idx;
            while j < lines.len() {
                let cur = &text[lines[j].start..lines[j].content_end];
                if is_blank(cur) {
                    if blank_run_start.is_none() {
                        blank_run_start = Some(j);
                    }
                    j += 1;
                    continue;
                }
                let (ci, cr) = count_indent(cur);
                if ci >= content_col {
                    if let Some(bs) = blank_run_start.take() {
                        item_spread = true;
                        for b in bs..j {
                            item_ranges
                                .push(slice.map_start(lines[b].start)..slice.map_end(lines[b].end));
                        }
                    }
                    let strip_bytes = indent_byte_offset(cur, content_col);
                    let ls = lines[j].start + strip_bytes;
                    item_ranges.push(slice.map_start(ls)..slice.map_end(lines[j].end));
                    last_item_line = j;
                    j += 1;
                } else if blank_run_start.is_none()
                    && !is_block_interrupt_for_list(cr, ci, self.options)
                {
                    // Lazy paragraph continuation line.
                    let ls = lines[j].start + (cur.len() - cr.len());
                    item_ranges.push(slice.map_start(ls)..slice.map_end(lines[j].end));
                    last_item_line = j;
                    j += 1;
                } else {
                    if let Some(bs) = blank_run_start {
                        j = bs;
                    }
                    break;
                }
            }
            if let Some(bs) = blank_run_start {
                j = bs;
            }
            if item_spread {
                spread = true;
            }
            let item_slice = SliceMap::from_lines(self.source, &item_ranges);
            let item_children = self.parse_blocks(&item_slice, false);
            items.push(Node::ListItem(mdast::ListItem {
                children: item_children,
                spread: item_spread,
                checked,
                position: Some(self.mapped_pos(
                    slice,
                    lines[item_start_idx].start,
                    lines[last_item_line].content_end,
                )),
            }));
        }

        let last_end = items
            .last()
            .and_then(|n| n.position())
            .map(|p| p.end.offset)
            .unwrap_or_else(|| slice.map_end(lines[start_idx].content_end));
        let pos = Some(self.pos(slice.map_start(lines[start_idx].start), last_end));
        (
            Node::List(mdast::List {
                children: items,
                ordered,
                start: start_num,
                spread,
                position: pos,
            }),
            j,
        )
    }

    fn parse_footnote_definition(
        &self,
        slice: &SliceMap<'_>,
        text: &str,
        lines: &[LineSlice],
        start_idx: usize,
    ) -> (Node, usize) {
        let first_line = &text[lines[start_idx].start..lines[start_idx].content_end];
        let (_, rest) = count_indent(first_line);
        let (label, content_offset_in_rest, _) = parse_footnote_def_start(rest).unwrap();
        let first_content_local =
            lines[start_idx].start + (first_line.len() - rest.len()) + content_offset_in_rest;

        let mut inner_ranges: Vec<Range<usize>> = Vec::new();
        if first_content_local < lines[start_idx].content_end {
            inner_ranges
                .push(slice.map_start(first_content_local)..slice.map_end(lines[start_idx].end));
        }

        let mut j = start_idx + 1;
        let mut last_line = start_idx;
        let mut blank_start: Option<usize> = None;
        while j < lines.len() {
            let cur = &text[lines[j].start..lines[j].content_end];
            if is_blank(cur) {
                if blank_start.is_none() {
                    blank_start = Some(j);
                }
                j += 1;
                continue;
            }
            let (ci, _) = count_indent(cur);
            if ci >= 4 {
                if let Some(bs) = blank_start.take() {
                    for b in bs..j {
                        inner_ranges
                            .push(slice.map_start(lines[b].start)..slice.map_end(lines[b].end));
                    }
                }
                let strip_bytes = indent_byte_offset(cur, 4);
                let ls = lines[j].start + strip_bytes;
                inner_ranges.push(slice.map_start(ls)..slice.map_end(lines[j].end));
                last_line = j;
                j += 1;
            } else {
                if let Some(bs) = blank_start {
                    j = bs;
                }
                break;
            }
        }
        if let Some(bs) = blank_start {
            j = bs;
        }
        let inner_slice = SliceMap::from_lines(self.source, &inner_ranges);
        let children = self.parse_blocks(&inner_slice, false);
        let pos = Some(self.mapped_pos(
            slice,
            lines[start_idx].start,
            lines[last_line].content_end,
        ));
        (
            Node::FootnoteDefinition(mdast::FootnoteDefinition {
                children,
                identifier: normalize_label(&label),
                label: Some(label),
                position: pos,
            }),
            j,
        )
    }

    fn try_html_block(
        &self,
        slice: &SliceMap<'_>,
        text: &str,
        lines: &[LineSlice],
        start_idx: usize,
        rest: &str,
    ) -> Option<(Node, usize)> {
        if !rest.starts_with('<') {
            return None;
        }
        let kind = classify_html_block(rest)?;
        let mut j = start_idx;
        let end_line = match kind {
            HtmlBlockKind::Raw(close_tags) => {
                loop {
                    let cur = &text[lines[j].start..lines[j].content_end];
                    let lower = cur.to_ascii_lowercase();
                    if close_tags.iter().any(|t| lower.contains(t)) {
                        break j;
                    }
                    if j + 1 >= lines.len() {
                        break j;
                    }
                    j += 1;
                }
            }
            HtmlBlockKind::Until(end_marker) => loop {
                let cur = &text[lines[j].start..lines[j].content_end];
                if cur.contains(end_marker) || j + 1 >= lines.len() {
                    break j;
                }
                j += 1;
            },
            HtmlBlockKind::UntilBlank => {
                while j + 1 < lines.len()
                    && !is_blank(&text[lines[j + 1].start..lines[j + 1].content_end])
                {
                    j += 1;
                }
                j
            }
        };
        let value = text[lines[start_idx].start..lines[end_line].content_end].to_string();
        let pos = Some(self.mapped_pos(
            slice,
            lines[start_idx].start,
            lines[end_line].content_end,
        ));
        Some((
            Node::Html(mdast::Html {
                value,
                position: pos,
            }),
            end_line + 1,
        ))
    }

    fn try_gfm_table(
        &self,
        slice: &SliceMap<'_>,
        text: &str,
        lines: &[LineSlice],
        start_idx: usize,
    ) -> Option<(Node, usize)> {
        let header_line = &text[lines[start_idx].start..lines[start_idx].content_end];
        let delim_line = &text[lines[start_idx + 1].start..lines[start_idx + 1].content_end];

        let align = parse_table_delimiter_row(delim_line)?;
        let header_cells = split_table_cells(header_line, self.options.constructs.math_text);
        if header_cells.len() != align.len() || align.is_empty() {
            return None;
        }
        let ncols = align.len();

        let mut rows = Vec::new();
        rows.push(self.build_table_row(slice, lines[start_idx], &header_cells, ncols));

        let mut j = start_idx + 2;
        while j < lines.len() {
            let line = &text[lines[j].start..lines[j].content_end];
            if is_blank(line) {
                break;
            }
            let (indent, rest) = count_indent(line);
            if indent <= 3
                && (rest.starts_with('#')
                    || rest.starts_with('>')
                    || is_thematic_break(rest)
                    || parse_code_fence_open(rest).is_some()
                    || (self.options.constructs.math_flow
                        && (rest.starts_with("$$") || rest.starts_with(r"\[")))
                    || parse_list_marker(rest).is_some())
            {
                break;
            }
            let cells = split_table_cells(line, self.options.constructs.math_text);
            if cells.is_empty() {
                break;
            }
            rows.push(self.build_table_row(slice, lines[j], &cells, ncols));
            j += 1;
        }

        let pos = Some(self.mapped_pos(
            slice,
            lines[start_idx].start,
            lines[j - 1].content_end,
        ));
        Some((
            Node::Table(mdast::Table {
                children: rows,
                align,
                position: pos,
            }),
            j,
        ))
    }

    fn build_table_row(
        &self,
        slice: &SliceMap<'_>,
        line: LineSlice,
        cells: &[Range<usize>],
        max_cols: usize,
    ) -> Node {
        let mut cell_nodes = Vec::with_capacity(cells.len().min(max_cols));
        for cell_rel in cells.iter().take(max_cols) {
            let abs_start = line.start + cell_rel.start;
            let abs_end = line.start + cell_rel.end;
            let cell_str = &slice.as_str()[abs_start..abs_end];
            let trimmed_start = abs_start + (cell_str.len() - cell_str.trim_start().len());
            let trimmed_end = abs_start + cell_str.trim_end().len();
            let children = if trimmed_start < trimmed_end {
                let raw_cell = &slice.as_str()[trimmed_start..trimmed_end];
                if has_table_escaped_pipe_outside_math(raw_cell, self.options.constructs.math_text)
                {
                    let unescaped =
                        unescape_table_pipes_outside_math(raw_cell, self.options.constructs.math_text);
                    let cell_slice = SliceMap::Mapped {
                        text: unescaped.text,
                        segments: unescaped
                            .segments
                            .into_iter()
                            .map(|(ls, le, rel)| (ls, le, slice.map_start(trimmed_start + rel)))
                            .collect(),
                        orig_start: slice.map_start(trimmed_start),
                        orig_end: slice.map_end(trimmed_end),
                    };
                    self.parse_inlines(&cell_slice)
                } else {
                    self.parse_inlines(&slice.sub(trimmed_start..trimmed_end))
                }
            } else {
                Vec::new()
            };
            cell_nodes.push(Node::TableCell(mdast::TableCell {
                children,
                position: Some(self.mapped_pos(slice, abs_start, abs_end)),
            }));
        }
        Node::TableRow(mdast::TableRow {
            children: cell_nodes,
            position: Some(self.mapped_pos(slice, line.start, line.content_end)),
        })
    }

    fn parse_paragraph_or_setext(
        &self,
        slice: &SliceMap<'_>,
        text: &str,
        lines: &[LineSlice],
        start_idx: usize,
    ) -> (Node, usize) {
        let mut j = start_idx + 1;
        let mut setext_depth: Option<u8> = None;

        while j < lines.len() {
            let line = &text[lines[j].start..lines[j].content_end];
            if is_blank(line) {
                break;
            }
            let (indent, rest) = count_indent(line);

            // Setext heading underline (`===` or `---`)
            if indent <= 3
                && self.options.constructs.heading_setext
                && let Some(depth) = parse_setext_underline(rest)
            {
                setext_depth = Some(depth);
                break;
            }

            // Block constructs that interrupt a paragraph
            if indent <= 3 {
                if (self.options.constructs.heading_atx
                    && parse_atx_heading(rest, line.len() - rest.len()).is_some())
                    || (self.options.constructs.thematic_break && is_thematic_break(rest))
                    || (self.options.constructs.code_fenced
                        && parse_code_fence_open(rest).is_some())
                    || (self.options.constructs.math_flow
                        && (rest.starts_with("$$") || rest.starts_with(r"\[")))
                    || (self.options.constructs.block_quote && rest.starts_with('>'))
                    || (self.options.constructs.list_item
                        && is_paragraph_interrupting_list(rest))
                    || (self.options.constructs.gfm_footnote_definition
                        && parse_footnote_def_start(rest).is_some())
                    || (self.options.constructs.html_flow
                        && matches!(
                            classify_html_block(rest),
                            Some(HtmlBlockKind::Raw(_) | HtmlBlockKind::Until(_))
                        )
                        || (self.options.constructs.html_flow
                            && is_type6_html_block_start(rest)))
                {
                    break;
                }
                // GFM table interrupting a paragraph
                if self.options.constructs.gfm_table
                    && j + 1 < lines.len()
                    && parse_table_delimiter_row(&text[lines[j + 1].start..lines[j + 1].content_end])
                        .is_some()
                {
                    break;
                }
            }
            j += 1;
        }

        let para_start = lines[start_idx].start;
        let para_end = lines[j - 1].content_end;
        let inner_slice = slice.sub(para_start..para_end);
        let children = self.parse_inlines(&inner_slice);

        if let Some(depth) = setext_depth {
            let pos = Some(self.mapped_pos(slice, para_start, lines[j].content_end));
            (
                Node::Heading(mdast::Heading {
                    depth,
                    children,
                    position: pos,
                }),
                j + 1,
            )
        } else {
            let pos = Some(self.mapped_pos(slice, para_start, para_end));
            (
                Node::Paragraph(mdast::Paragraph {
                    children,
                    position: pos,
                }),
                j,
            )
        }
    }

    // -----------------------------------------------------------------------
    // Inline pass (fast 256-byte LUT + CommonMark delimiter stack)
    // -----------------------------------------------------------------------

    fn parse_inlines(&self, slice: &SliceMap<'_>) -> Vec<Node> {
        let text = slice.as_str();
        if text.is_empty() {
            return Vec::new();
        }
        let bytes = text.as_bytes();
        let mut tokens: Vec<InlineToken> = Vec::with_capacity(16);
        let mut delims: Vec<Delimiter> = Vec::new();
        let mut i = 0;

        while i < bytes.len() {
            let b = bytes[i];
            if !INLINE_SPECIAL[b as usize] {
                let start = i;
                i += 1;
                while i < bytes.len() && !INLINE_SPECIAL[bytes[i] as usize] {
                    i += 1;
                }
                push_text_token(&mut tokens, &text[start..i], start, i);
                continue;
            }

            match b {
                b'\\' => {
                    // Inline LaTeX `\(...\)`
                    if self.options.constructs.math_text
                        && i + 1 < bytes.len()
                        && bytes[i + 1] == b'('
                    {
                        if let Some((body, end)) = scan_inline_paren_math(text, i) {
                            tokens.push(InlineToken::Node(Node::InlineMath(mdast::InlineMath {
                                value: body,
                                position: Some(self.mapped_pos(slice, i, end)),
                            })));
                            i = end;
                            continue;
                        }
                    }
                    // Inline display LaTeX `\[...\]` inside a paragraph
                    if self.options.constructs.math_text
                        && i + 1 < bytes.len()
                        && bytes[i + 1] == b'['
                    {
                        if let Some((body, end)) = scan_inline_bracket_math(text, i) {
                            tokens.push(InlineToken::Node(Node::InlineMath(mdast::InlineMath {
                                value: body,
                                position: Some(self.mapped_pos(slice, i, end)),
                            })));
                            i = end;
                            continue;
                        }
                    }
                    // Hard break `\\\n` or `\\\r\n`
                    if i + 1 < bytes.len() && (bytes[i + 1] == b'\n' || bytes[i + 1] == b'\r') {
                        let mut end = i + 2;
                        if bytes[i + 1] == b'\r' && end < bytes.len() && bytes[end] == b'\n' {
                            end += 1;
                        }
                        // Strip leading spaces on next line.
                        while end < bytes.len() && (bytes[end] == b' ' || bytes[end] == b'\t') {
                            end += 1;
                        }
                        tokens.push(InlineToken::Node(Node::Break(mdast::Break {
                            position: Some(self.mapped_pos(slice, i, end)),
                        })));
                        i = end;
                        continue;
                    }
                    // Backslash escape of ASCII punctuation
                    if self.options.constructs.character_escape
                        && i + 1 < bytes.len()
                        && bytes[i + 1].is_ascii_punctuation()
                    {
                        let ch_str = &text[i + 1..i + 2];
                        push_text_token(&mut tokens, ch_str, i, i + 2);
                        i += 2;
                        continue;
                    }
                    push_text_token(&mut tokens, "\\", i, i + 1);
                    i += 1;
                }

                b'`' if self.options.constructs.code_text => {
                    let run_len = bytes[i..].iter().take_while(|&&c| c == b'`').count();
                    if let Some((content, end)) = scan_code_span(text, i, run_len) {
                        tokens.push(InlineToken::Node(Node::InlineCode(mdast::InlineCode {
                            value: content,
                            position: Some(self.mapped_pos(slice, i, end)),
                        })));
                        i = end;
                        continue;
                    }
                    push_text_token(&mut tokens, &text[i..i + run_len], i, i + run_len);
                    i += run_len;
                }

                b'$' if self.options.constructs.math_text => {
                    let run_len = bytes[i..].iter().take_while(|&&c| c == b'$').count();
                    if run_len == 1 {
                        if let Some((body, end)) = scan_single_dollar_math(text, i) {
                            tokens.push(InlineToken::Node(Node::InlineMath(mdast::InlineMath {
                                value: body,
                                position: Some(self.mapped_pos(slice, i, end)),
                            })));
                            i = end;
                            continue;
                        }
                        push_text_token(&mut tokens, "$", i, i + 1);
                        i += 1;
                    } else if let Some((body, end)) = scan_multi_dollar_math(text, i, run_len) {
                        tokens.push(InlineToken::Node(Node::InlineMath(mdast::InlineMath {
                            value: body,
                            position: Some(self.mapped_pos(slice, i, end)),
                        })));
                        i = end;
                    } else {
                        push_text_token(&mut tokens, &text[i..i + run_len], i, i + run_len);
                        i += run_len;
                    }
                }

                b'{' if self.options.constructs.mdx_expression_text => {
                    if let Some((body, end)) = scan_balanced_braces(text, i) {
                        tokens.push(InlineToken::Node(Node::MdxTextExpression(
                            mdast::MdxTextExpression {
                                value: body,
                                position: Some(self.mapped_pos(slice, i, end)),
                                stops: Vec::new(),
                            },
                        )));
                        i = end;
                        continue;
                    }
                    push_text_token(&mut tokens, "{", i, i + 1);
                    i += 1;
                }

                b'&' if self.options.constructs.character_reference => {
                    if let Some((decoded, len)) = decode_html_entity(&text[i..]) {
                        push_text_token(&mut tokens, &decoded, i, i + len);
                        i += len;
                        continue;
                    }
                    push_text_token(&mut tokens, "&", i, i + 1);
                    i += 1;
                }

                b'<' => {
                    // Autolink `<https://...>` or `<user@host>`
                    if self.options.constructs.autolink
                        && let Some((url, label, end)) = scan_autolink(text, i)
                    {
                        let inner_pos = Some(self.mapped_pos(slice, i + 1, end - 1));
                        tokens.push(InlineToken::Node(Node::Link(mdast::Link {
                            url,
                            title: None,
                            children: vec![Node::Text(mdast::Text {
                                value: label,
                                position: inner_pos,
                            })],
                            position: Some(self.mapped_pos(slice, i, end)),
                        })));
                        i = end;
                        continue;
                    }
                    // Inline HTML tag / comment
                    if self.options.constructs.html_text
                        && let Some(end) = scan_inline_html(text, i)
                    {
                        tokens.push(InlineToken::Node(Node::Html(mdast::Html {
                            value: text[i..end].to_string(),
                            position: Some(self.mapped_pos(slice, i, end)),
                        })));
                        i = end;
                        continue;
                    }
                    push_text_token(&mut tokens, "<", i, i + 1);
                    i += 1;
                }

                b'*' | b'_' | b'~' => {
                    let enabled = if b == b'~' {
                        self.options.constructs.gfm_strikethrough
                    } else {
                        self.options.constructs.attention
                    };
                    let run_len = bytes[i..].iter().take_while(|&&c| c == b).count();
                    if !enabled || (b == b'~' && run_len > 2) {
                        push_text_token(&mut tokens, &text[i..i + run_len], i, i + run_len);
                        i += run_len;
                        continue;
                    }
                    let (can_open, can_close) = delimiter_flanking(text, i, i + run_len, b);
                    let token_idx = tokens.len();
                    tokens.push(InlineToken::Delim {
                        ch: b,
                        len: run_len,
                        start: i,
                        end: i + run_len,
                    });
                    if can_open || can_close {
                        delims.push(Delimiter {
                            token_idx,
                            ch: b,
                            orig_len: run_len,
                            remaining: run_len,
                            can_open,
                            can_close,
                        });
                    }
                    i += run_len;
                }

                b'!' if i + 1 < bytes.len() && bytes[i + 1] == b'[' => {
                    if let Some((node, end)) = self.try_image_or_link(slice, text, i, true) {
                        tokens.push(InlineToken::Node(node));
                        i = end;
                        continue;
                    }
                    push_text_token(&mut tokens, "!", i, i + 1);
                    i += 1;
                }

                b'[' => {
                    // Footnote reference `[^id]`
                    if self.options.constructs.gfm_label_start_footnote
                        && i + 1 < bytes.len()
                        && bytes[i + 1] == b'^'
                        && let Some((label, end)) = scan_footnote_ref(text, i)
                    {
                        let id = normalize_label(&label);
                        if self.footnotes.contains(&id) {
                            tokens.push(InlineToken::Node(Node::FootnoteReference(
                                mdast::FootnoteReference {
                                    identifier: id,
                                    label: Some(label),
                                    position: Some(self.mapped_pos(slice, i, end)),
                                },
                            )));
                            i = end;
                            continue;
                        }
                    }
                    // Link `[text](url "title")` or reference link `[text][id]`
                    if let Some((node, end)) = self.try_image_or_link(slice, text, i, false) {
                        tokens.push(InlineToken::Node(node));
                        i = end;
                        continue;
                    }
                    push_text_token(&mut tokens, "[", i, i + 1);
                    i += 1;
                }

                b'\n' | b'\r' => {
                    // Check for hard break (2+ trailing spaces on previous text token).
                    let mut nl_end = i + 1;
                    if b == b'\r' && nl_end < bytes.len() && bytes[nl_end] == b'\n' {
                        nl_end += 1;
                    }
                    let mut next_content = nl_end;
                    while next_content < bytes.len()
                        && (bytes[next_content] == b' ' || bytes[next_content] == b'\t')
                    {
                        next_content += 1;
                    }

                    let trailing_spaces = count_trailing_spaces_in_last_text(&tokens);
                    if trailing_spaces >= 2 {
                        let break_start = trim_trailing_spaces_in_last_text(&mut tokens, i);
                        tokens.push(InlineToken::Node(Node::Break(mdast::Break {
                            position: Some(self.mapped_pos(slice, break_start, next_content)),
                        })));
                    } else {
                        // Soft break: strip single trailing space (if any) + leading spaces after newline,
                        // emit the actual line ending inside Text so gpui-base's source_segments aligns it.
                        if trailing_spaces == 1 {
                            trim_trailing_spaces_in_last_text(&mut tokens, i);
                        }
                        let brk = &text[i..nl_end];
                        push_text_token(&mut tokens, brk, i, next_content);
                    }
                    i = next_content;
                }

                // GFM autolink literals (`http://`, `https://`, `www.`)
                b'h' | b'w' if self.options.constructs.gfm_autolink_literal => {
                    let prev_ok = i == 0 || is_autolink_literal_boundary(bytes[i - 1]);
                    if prev_ok && let Some((url, display, end)) = scan_gfm_autolink(text, i) {
                        let pos = Some(self.mapped_pos(slice, i, end));
                        tokens.push(InlineToken::Node(Node::Link(mdast::Link {
                            url,
                            title: None,
                            children: vec![Node::Text(mdast::Text {
                                value: display,
                                position: pos.clone(),
                            })],
                            position: pos,
                        })));
                        i = end;
                        continue;
                    }
                    let start = i;
                    i += 1;
                    while i < bytes.len() && !INLINE_SPECIAL[bytes[i] as usize] {
                        i += 1;
                    }
                    push_text_token(&mut tokens, &text[start..i], start, i);
                }

                _ => {
                    push_text_token(&mut tokens, &text[i..i + 1], i, i + 1);
                    i += 1;
                }
            }
        }

        // Resolve emphasis / strong / strikethrough pairs using CommonMark delimiter stack.
        self.resolve_delimiters(slice, &mut tokens, &mut delims)
    }

    fn try_image_or_link(
        &self,
        slice: &SliceMap<'_>,
        text: &str,
        start: usize,
        is_image: bool,
    ) -> Option<(Node, usize)> {
        let open_bracket = if is_image { start + 1 } else { start };
        let close_bracket = find_matching_bracket(text, open_bracket)?;
        let label_start = open_bracket + 1;
        let label_end = close_bracket;
        let after = close_bracket + 1;
        let bytes = text.as_bytes();

        // Inline link/image: `[label](url "title")`
        if after < bytes.len() && bytes[after] == b'(' {
            if let Some((url, title, end)) = parse_inline_link_dest(text, after) {
                let pos = Some(self.mapped_pos(slice, start, end));
                if is_image {
                    let alt = plain_text_of_inlines(&self.parse_inlines(&slice.sub(label_start..label_end)));
                    return Some((
                        Node::Image(mdast::Image {
                            alt,
                            url,
                            title,
                            position: pos,
                        }),
                        end,
                    ));
                } else {
                    let children = self.parse_inlines(&slice.sub(label_start..label_end));
                    return Some((
                        Node::Link(mdast::Link {
                            url,
                            title,
                            children,
                            position: pos,
                        }),
                        end,
                    ));
                }
            }
        }

        // Reference link/image: `[text][ref]`, `[text][]`, or shortcut `[text]`
        let (ref_label, ref_kind, end) = if after < bytes.len() && bytes[after] == b'[' {
            if let Some(close2) = find_matching_bracket(text, after) {
                let r = &text[after + 1..close2];
                if r.is_empty() {
                    (
                        text[label_start..label_end].to_string(),
                        ReferenceKind::Collapsed,
                        close2 + 1,
                    )
                } else {
                    (r.to_string(), ReferenceKind::Full, close2 + 1)
                }
            } else {
                (
                    text[label_start..label_end].to_string(),
                    ReferenceKind::Shortcut,
                    after,
                )
            }
        } else {
            (
                text[label_start..label_end].to_string(),
                ReferenceKind::Shortcut,
                after,
            )
        };

        let key = normalize_label(&ref_label);
        if let Some((url, title)) = self.definitions.get(&key) {
            let pos = Some(self.mapped_pos(slice, start, end));
            if is_image {
                let alt =
                    plain_text_of_inlines(&self.parse_inlines(&slice.sub(label_start..label_end)));
                return Some((
                    Node::Image(mdast::Image {
                        alt,
                        url: url.clone(),
                        title: title.clone(),
                        position: pos,
                    }),
                    end,
                ));
            } else {
                let children = self.parse_inlines(&slice.sub(label_start..label_end));
                return Some((
                    Node::LinkReference(mdast::LinkReference {
                        children,
                        reference_kind: ref_kind,
                        identifier: key,
                        label: Some(ref_label),
                        position: pos,
                    }),
                    end,
                ));
            }
        }

        None
    }

    fn resolve_delimiters(
        &self,
        slice: &SliceMap<'_>,
        tokens: &mut Vec<InlineToken>,
        delims: &mut Vec<Delimiter>,
    ) -> Vec<Node> {
        let mut wraps: Vec<SpanWrap> = Vec::new();
        let mut closer_idx = 0;

        while closer_idx < delims.len() {
            if !delims[closer_idx].can_close || delims[closer_idx].remaining == 0 {
                closer_idx += 1;
                continue;
            }
            let closer_ch = delims[closer_idx].ch;
            let mut opener_idx = closer_idx;
            let mut found = None;

            while opener_idx > 0 {
                opener_idx -= 1;
                let op = &delims[opener_idx];
                if !op.can_open || op.remaining == 0 || op.ch != closer_ch {
                    continue;
                }
                if closer_ch == b'~' && op.orig_len != delims[closer_idx].orig_len {
                    continue;
                }
                // CommonMark rule of 3 for `*` / `_`
                if closer_ch != b'~'
                    && (op.can_close || delims[closer_idx].can_open)
                    && delims[closer_idx].orig_len % 3 != 0
                    && (op.orig_len + delims[closer_idx].orig_len) % 3 == 0
                {
                    continue;
                }
                found = Some(opener_idx);
                break;
            }

            let Some(op_idx) = found else {
                closer_idx += 1;
                continue;
            };

            let use_len = if closer_ch == b'~' {
                delims[closer_idx].remaining
            } else if delims[op_idx].remaining >= 2 && delims[closer_idx].remaining >= 2 {
                2
            } else {
                1
            };
            let kind = match (closer_ch, use_len) {
                (b'~', _) => WrapKind::Delete,
                (_, 2) => WrapKind::Strong,
                _ => WrapKind::Emphasis,
            };

            let open_tok = delims[op_idx].token_idx;
            let close_tok = delims[closer_idx].token_idx;

            // Compute exact byte boundaries of this matched delimiter pair.
            let open_start = match tokens[open_tok] {
                InlineToken::Delim { end, .. } => end - delims[op_idx].remaining,
                _ => 0,
            };
            let close_end = match tokens[close_tok] {
                InlineToken::Delim { start, len, .. } => {
                    let already_used = len - delims[closer_idx].remaining;
                    start + already_used + use_len
                }
                _ => 0,
            };

            delims[op_idx].remaining -= use_len;
            delims[closer_idx].remaining -= use_len;

            // Deactivate any delimiters strictly between opener and closer.
            for d in &mut delims[op_idx + 1..closer_idx] {
                d.can_open = false;
                d.can_close = false;
            }

            wraps.push(SpanWrap {
                open_tok,
                close_tok,
                kind,
                start: open_start,
                end: close_end,
            });
        }

        // Convert remaining unmatched delimiter bytes into plain text info.
        let mut remaining_by_tok: HashMap<usize, (u8, usize, usize, bool)> = HashMap::new();
        for d in delims.iter() {
            if let InlineToken::Delim {
                ch,
                start,
                end,
                len,
            } = tokens[d.token_idx]
            {
                let used = len - d.remaining;
                // If this delimiter was consumed as an opener, leftover chars sit at the start.
                // If consumed as a closer, leftover chars sit at the end.
                let is_opener_only = d.can_open && !d.can_close;
                let rem_start = if is_opener_only || used == 0 {
                    start
                } else {
                    end - d.remaining
                };
                remaining_by_tok.insert(d.token_idx, (ch, d.remaining, rem_start, is_opener_only));
            }
        }

        // Outer wraps first: open_tok asc, close_tok desc, byte start asc, byte end desc.
        wraps.sort_by(|a, b| {
            a.open_tok
                .cmp(&b.open_tok)
                .then_with(|| b.close_tok.cmp(&a.close_tok))
                .then_with(|| a.start.cmp(&b.start))
                .then_with(|| b.end.cmp(&a.end))
        });

        let mut wrap_cursor = 0;
        let nodes = self.materialize_inline_range(
            slice,
            tokens,
            &remaining_by_tok,
            &wraps,
            &mut wrap_cursor,
            0,
            tokens.len(),
        );
        merge_adjacent_text(nodes)
    }

    #[allow(clippy::too_many_arguments)]
    fn materialize_inline_range(
        &self,
        slice: &SliceMap<'_>,
        tokens: &[InlineToken],
        remaining_by_tok: &HashMap<usize, (u8, usize, usize, bool)>,
        wraps: &[SpanWrap],
        wrap_cursor: &mut usize,
        start_tok: usize,
        end_tok: usize,
    ) -> Vec<Node> {
        let mut out = Vec::new();
        let mut tok = start_tok;
        while tok < end_tok {
            if *wrap_cursor < wraps.len() && wraps[*wrap_cursor].open_tok == tok {
                let w = wraps[*wrap_cursor];
                *wrap_cursor += 1;

                // Emit any leftover unmatched prefix chars of this opener token before outer wrap.
                if let Some(&(ch, rem, rem_start, true)) = remaining_by_tok.get(&tok)
                    && rem > 0
                    && rem_start < w.start
                {
                    let s: String = std::iter::repeat_n(ch as char, rem).collect();
                    out.push(Node::Text(mdast::Text {
                        value: s,
                        position: Some(self.mapped_pos(slice, rem_start, rem_start + rem)),
                    }));
                }

                // If another inner wrap starts on the exact same `open_tok`, keep `tok` as start;
                // otherwise start children at `tok + 1`.
                let inner_start =
                    if *wrap_cursor < wraps.len() && wraps[*wrap_cursor].open_tok == tok {
                        tok
                    } else {
                        tok + 1
                    };
                let children = self.materialize_inline_range(
                    slice,
                    tokens,
                    remaining_by_tok,
                    wraps,
                    wrap_cursor,
                    inner_start,
                    w.close_tok,
                );
                let children = merge_adjacent_text(children);
                let pos = Some(self.mapped_pos(slice, w.start, w.end));
                let node = match w.kind {
                    WrapKind::Emphasis => Node::Emphasis(mdast::Emphasis {
                        children,
                        position: pos,
                    }),
                    WrapKind::Strong => Node::Strong(mdast::Strong {
                        children,
                        position: pos,
                    }),
                    WrapKind::Delete => Node::Delete(mdast::Delete {
                        children,
                        position: pos,
                    }),
                };
                out.push(node);

                // Emit any leftover unmatched suffix chars of the closer token after the outermost wrap closing there.
                let next_closes_same = *wrap_cursor < wraps.len()
                    && wraps[*wrap_cursor].close_tok == w.close_tok
                    && wraps[*wrap_cursor].open_tok < w.open_tok;
                if !next_closes_same
                    && let Some(&(ch, rem, rem_start, false)) = remaining_by_tok.get(&w.close_tok)
                    && rem > 0
                    && rem_start >= w.end
                {
                    let s: String = std::iter::repeat_n(ch as char, rem).collect();
                    out.push(Node::Text(mdast::Text {
                        value: s,
                        position: Some(self.mapped_pos(slice, rem_start, rem_start + rem)),
                    }));
                }

                tok = w.close_tok + 1;
                continue;
            }

            match &tokens[tok] {
                InlineToken::Text { value, start, end } => {
                    out.push(Node::Text(mdast::Text {
                        value: value.clone(),
                        position: Some(self.mapped_pos(slice, *start, *end)),
                    }));
                }
                InlineToken::Node(node) => out.push(node.clone()),
                InlineToken::Delim {
                    ch,
                    len,
                    start,
                    end,
                } => {
                    let (rem, rem_start) = remaining_by_tok
                        .get(&tok)
                        .map(|&(_, r, rs, _)| (r, rs))
                        .unwrap_or((*len, *start));
                    if rem > 0 {
                        let s: String = std::iter::repeat_n(*ch as char, rem).collect();
                        out.push(Node::Text(mdast::Text {
                            value: s,
                            position: Some(self.mapped_pos(
                                slice,
                                rem_start,
                                (rem_start + rem).min(*end),
                            )),
                        }));
                    }
                }
            }
            tok += 1;
        }
        out
    }
}

#[derive(Clone, Copy)]
enum WrapKind {
    Emphasis,
    Strong,
    Delete,
}

#[derive(Clone, Copy)]
struct SpanWrap {
    open_tok: usize,
    close_tok: usize,
    kind: WrapKind,
    start: usize,
    end: usize,
}

// ---------------------------------------------------------------------------
// Inline token & delimiter structures + fast LUT
// ---------------------------------------------------------------------------

enum InlineToken {
    Text {
        value: String,
        start: usize,
        end: usize,
    },
    Node(Node),
    Delim {
        ch: u8,
        len: usize,
        start: usize,
        end: usize,
    },
}

struct Delimiter {
    token_idx: usize,
    ch: u8,
    orig_len: usize,
    remaining: usize,
    can_open: bool,
    can_close: bool,
}

const INLINE_SPECIAL: [bool; 256] = {
    let mut t = [false; 256];
    t[b'\\' as usize] = true;
    t[b'`' as usize] = true;
    t[b'$' as usize] = true;
    t[b'*' as usize] = true;
    t[b'_' as usize] = true;
    t[b'~' as usize] = true;
    t[b'[' as usize] = true;
    t[b'!' as usize] = true;
    t[b'<' as usize] = true;
    t[b'&' as usize] = true;
    t[b'{' as usize] = true;
    t[b'\n' as usize] = true;
    t[b'\r' as usize] = true;
    t[b'h' as usize] = true;
    t[b'w' as usize] = true;
    t
};

fn push_text_token(tokens: &mut Vec<InlineToken>, value: &str, start: usize, end: usize) {
    if value.is_empty() {
        return;
    }
    if let Some(InlineToken::Text {
        value: prev,
        end: prev_end,
        ..
    }) = tokens.last_mut()
    {
        if *prev_end == start {
            prev.push_str(value);
            *prev_end = end;
            return;
        }
    }
    tokens.push(InlineToken::Text {
        value: value.to_string(),
        start,
        end,
    });
}

fn count_trailing_spaces_in_last_text(tokens: &[InlineToken]) -> usize {
    let Some(InlineToken::Text { value, .. }) = tokens.last() else {
        return 0;
    };
    value.bytes().rev().take_while(|&b| b == b' ').count()
}

fn trim_trailing_spaces_in_last_text(tokens: &mut Vec<InlineToken>, nl_pos: usize) -> usize {
    if let Some(InlineToken::Text { value, end, .. }) = tokens.last_mut() {
        let spaces = value.bytes().rev().take_while(|&b| b == b' ').count();
        if spaces > 0 {
            let new_len = value.len() - spaces;
            value.truncate(new_len);
            let break_start = (*end).saturating_sub(spaces);
            *end = break_start;
            if value.is_empty() {
                tokens.pop();
            }
            return break_start;
        }
    }
    nl_pos
}

fn merge_adjacent_text(nodes: Vec<Node>) -> Vec<Node> {
    let mut out: Vec<Node> = Vec::with_capacity(nodes.len());
    for node in nodes {
        match (out.last_mut(), node) {
            (Some(Node::Text(prev)), Node::Text(next)) => {
                prev.value.push_str(&next.value);
                if let (Some(pp), Some(np)) = (&mut prev.position, next.position) {
                    pp.end = np.end;
                }
            }
            (_, other) => out.push(other),
        }
    }
    out
}

fn plain_text_of_inlines(nodes: &[Node]) -> String {
    let mut out = String::new();
    for node in nodes {
        match node {
            Node::Text(t) => out.push_str(&t.value),
            Node::InlineCode(c) => out.push_str(&c.value),
            Node::InlineMath(m) => out.push_str(&m.value),
            Node::Emphasis(e) => out.push_str(&plain_text_of_inlines(&e.children)),
            Node::Strong(s) => out.push_str(&plain_text_of_inlines(&s.children)),
            Node::Delete(d) => out.push_str(&plain_text_of_inlines(&d.children)),
            Node::Link(l) => out.push_str(&plain_text_of_inlines(&l.children)),
            Node::Image(img) => out.push_str(&img.alt),
            Node::Break(_) => out.push('\n'),
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Inline scanners (Math, Code, HTML, Links, Entities, Delimiters)
// ---------------------------------------------------------------------------

/// Scan `\( ... \)` inline math starting at `start` (pointing at `\`).
fn scan_inline_paren_math(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let mut i = start + 2;
    let mut brace_depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if i + 1 < bytes.len() {
                    if bytes[i + 1] == b')' && brace_depth == 0 {
                        let raw = &text[start + 2..i];
                        return Some((raw.trim().to_string(), i + 2));
                    }
                    i += 2;
                } else {
                    break;
                }
            }
            b'{' => {
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Scan `\[ ... \]` inline display math starting at `start` (pointing at `\`).
fn scan_inline_bracket_math(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let mut i = start + 2;
    let mut brace_depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if i + 1 < bytes.len() {
                    if bytes[i + 1] == b']' && brace_depth == 0 {
                        let raw = &text[start + 2..i];
                        return Some((raw.trim().to_string(), i + 2));
                    }
                    i += 2;
                } else {
                    break;
                }
            }
            b'{' => {
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                brace_depth = brace_depth.saturating_sub(1);
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Scan single-dollar `$ ... $` inline math with:
/// - `\text{...}` / `\mbox{...}` nested `$` tracking (so `$\text{if $x>0$}$` works),
/// - escaped `\$` preservation,
/// - support for `$ x^2 $` (inner spaces on same line when not currency),
/// - English & Japanese currency protection (`$5 and $10`, `価格は$5で、式は$x^2$です`).
fn scan_single_dollar_math(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let after_open = start + 1;
    if after_open >= bytes.len() {
        return None;
    }

    let leading_ws = bytes[after_open].is_ascii_whitespace();
    let starts_with_digit = bytes[after_open].is_ascii_digit();

    let mut i = after_open;
    let mut text_brace_depth = 0usize;
    let mut inner_dollar_open = false;

    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'\\' => {
                // Detect `\text{` / `\mbox{` / `\textrm{` / `\textbf{` / `\textit{`
                if text_brace_depth == 0 && i + 1 < bytes.len() && bytes[i + 1].is_ascii_alphabetic()
                {
                    let cmd_start = i + 1;
                    let mut cmd_end = cmd_start;
                    while cmd_end < bytes.len() && bytes[cmd_end].is_ascii_alphabetic() {
                        cmd_end += 1;
                    }
                    let cmd = &text[cmd_start..cmd_end];
                    let mut k = cmd_end;
                    while k < bytes.len() && bytes[k] == b' ' {
                        k += 1;
                    }
                    if matches!(
                        cmd,
                        "text" | "mbox" | "textrm" | "textbf" | "textit" | "textsf" | "texttt"
                    ) && k < bytes.len()
                        && bytes[k] == b'{'
                    {
                        text_brace_depth = 1;
                        i = k + 1;
                        continue;
                    }
                    i = cmd_end;
                    continue;
                }
                // Skip escaped char (including `\$`, `\{`, `\}`)
                i += if i + 1 < bytes.len() { 2 } else { 1 };
            }
            b'{' if text_brace_depth > 0 => {
                text_brace_depth += 1;
                i += 1;
            }
            b'}' if text_brace_depth > 0 => {
                text_brace_depth -= 1;
                if text_brace_depth == 0 {
                    inner_dollar_open = false;
                }
                i += 1;
            }
            b'$' => {
                // Nested `$...$` inside `\text{...}` is math inside text, not the outer closer!
                if text_brace_depth > 0 {
                    inner_dollar_open = !inner_dollar_open;
                    i += 1;
                    continue;
                }
                // `$$` is not a single-dollar closer.
                if i + 1 < bytes.len() && bytes[i + 1] == b'$' {
                    return None;
                }
                let raw = &text[after_open..i];
                if raw.trim().is_empty() {
                    return None;
                }
                let trailing_ws = bytes[i - 1].is_ascii_whitespace();
                let next_is_digit = i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit();

                if looks_like_currency_span(raw, leading_ws, trailing_ws, starts_with_digit, next_is_digit)
                {
                    return None;
                }
                let value = if leading_ws || trailing_ws {
                    raw.trim().to_string()
                } else {
                    raw.to_string()
                };
                return Some((value, i + 1));
            }
            b'\n' | b'\r' => {
                // Single-dollar math with leading whitespace cannot span across lines.
                if leading_ws {
                    return None;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Heuristic to distinguish genuine `$...$` math (including `$ x^2 $` and `$100$`)
/// from currency spans like `$5 and $10`, `<strong>$1.56</strong>...1.50$`, and
/// Japanese currency `価格は$5で、式は$x^2$です`.
fn looks_like_currency_span(
    raw: &str,
    leading_ws: bool,
    trailing_ws: bool,
    starts_with_digit: bool,
    next_is_digit: bool,
) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return true;
    }

    // Inline HTML tags inside `$...$` (e.g. `$1.56</strong> beat ... 1.50$`) are prose, not math.
    if contains_html_tag_like(raw) {
        return true;
    }

    // Currency like `$5 and $10` or `$5 $10`:
    // Starts with a digit and either has trailing whitespace before closer,
    // or is followed by prose words / non-ASCII CJK outside `\text{...}`,
    // or the closer is immediately followed by an ASCII digit.
    if starts_with_digit {
        if next_is_digit && (trailing_ws || raw.contains(' ')) {
            return true;
        }
        if trailing_ws {
            return true;
        }
        // Check if after leading number comes CJK/Kana (e.g. `5で、式は`) or English prose (`5 and `).
        let after_num = trimmed.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ',');
        if !after_num.is_empty() && !trimmed.contains('\\') {
            if let Some(first) = after_num.chars().next() {
                if is_cjk_or_kana(first) {
                    return true;
                }
            }
            // e.g. `5 and ` or `5 to ` (number + whitespace + alphabetic word without math ops)
            if after_num.starts_with(' ') {
                let rest = after_num.trim_start();
                if rest.chars().take_while(|c| c.is_ascii_alphabetic()).count() >= 2
                    && !trimmed.chars().any(|c| matches!(c, '=' | '+' | '-' | '*' | '/' | '^' | '_' | '<' | '>'))
                {
                    return true;
                }
            }
        }
    }

    // If leading whitespace was present (`$ ... $`), require single-line and reject obvious
    // currency/prose spans like `$ 5 and $10`.
    if leading_ws && next_is_digit {
        return true;
    }

    // If there is trailing whitespace right before `$` and the next char is a digit (`$a $10`),
    // reject so `$10` isn't paired with an earlier `$`.
    if trailing_ws && next_is_digit {
        return true;
    }

    // Unescaped CJK/Kana outside `\text{...}` is almost always Japanese prose between two `$`s
    // (unless it has explicit LaTeX commands like `\sum` or math operators `=`, `+`, etc.).
    if !raw.contains('\\')
        && raw.chars().any(is_cjk_or_kana)
        && !raw.chars().any(|c| matches!(c, '=' | '+' | '-' | '^' | '_' | '<' | '>' | '≤' | '≥'))
    {
        return true;
    }

    false
}

fn contains_html_tag_like(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'<'
            && (bytes[i + 1] == b'/' || bytes[i + 1].is_ascii_alphabetic())
            && s[i + 1..].contains('>')
        {
            // Distinguish `a < b` from `<strong>` / `</strong>`: tag name directly after `<` or `</`.
            let mut k = i + 1;
            if bytes[k] == b'/' {
                k += 1;
            }
            let name_start = k;
            while k < bytes.len() && bytes[k].is_ascii_alphanumeric() {
                k += 1;
            }
            if k > name_start && k < bytes.len() && matches!(bytes[k], b'>' | b' ' | b'/') {
                return true;
            }
        }
        i += 1;
    }
    false
}

#[inline]
fn is_cjk_or_kana(c: char) -> bool {
    matches!(
        c as u32,
        0x3000..=0x30FF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF | 0xAC00..=0xD7AF
    )
}

fn scan_multi_dollar_math(text: &str, start: usize, run_len: usize) -> Option<(String, usize)> {
    let after_open = start + run_len;
    let close_rel = find_unescaped_dollar_run(&text[after_open..], run_len)?;
    let raw = &text[after_open..after_open + close_rel];
    let body = strip_single_outer_spaces(raw);
    Some((body, after_open + close_rel + run_len))
}

fn scan_code_span(text: &str, start: usize, run_len: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let mut i = start + run_len;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let close_len = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            if close_len == run_len {
                let raw = &text[start + run_len..i];
                let mut normalized = raw.replace("\r\n", " ").replace(['\n', '\r'], " ");
                if normalized.len() >= 2
                    && normalized.starts_with(' ')
                    && normalized.ends_with(' ')
                    && normalized.bytes().any(|b| b != b' ')
                {
                    normalized = normalized[1..normalized.len() - 1].to_string();
                }
                return Some((normalized, i + run_len));
            }
            i += close_len;
        } else {
            i += 1;
        }
    }
    None
}

fn strip_single_outer_spaces(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n");
    if normalized.len() >= 2
        && (normalized.starts_with(' ') || normalized.starts_with('\n'))
        && (normalized.ends_with(' ') || normalized.ends_with('\n'))
        && normalized.bytes().any(|b| !b.is_ascii_whitespace())
    {
        normalized[1..normalized.len() - 1].to_string()
    } else {
        normalized
    }
}

fn scan_balanced_braces(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((text[start + 1..i].to_string(), i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn decode_html_entity(source: &str) -> Option<(String, usize)> {
    let rest = source.strip_prefix('&')?;
    let semicolon = rest.bytes().take(48).position(|b| b == b';')?;
    let name = &rest[..semicolon];
    if name.is_empty() {
        return None;
    }
    let decoded = if let Some(hex) = name.strip_prefix("#x").or_else(|| name.strip_prefix("#X")) {
        if hex.is_empty() || hex.len() > 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let code = u32::from_str_radix(hex, 16).ok()?;
        let ch = if code == 0 {
            '\u{FFFD}'
        } else {
            char::from_u32(code).unwrap_or('\u{FFFD}')
        };
        ch.to_string()
    } else if let Some(dec) = name.strip_prefix('#') {
        if dec.is_empty() || dec.len() > 7 || !dec.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let code = dec.parse::<u32>().ok()?;
        let ch = if code == 0 {
            '\u{FFFD}'
        } else {
            char::from_u32(code).unwrap_or('\u{FFFD}')
        };
        ch.to_string()
    } else {
        let &(first, second) = html5ever::data::NAMED_ENTITIES.get(name)?;
        let mut s = char::from_u32(first)?.to_string();
        if second != 0 {
            s.push(char::from_u32(second)?);
        }
        s
    };
    Some((decoded, semicolon + 2))
}

fn scan_autolink(text: &str, start: usize) -> Option<(String, String, usize)> {
    let rest = &text[start + 1..];
    let close = rest.find('>')?;
    let inner = &rest[..close];
    if inner.is_empty() || inner.bytes().any(|b| b <= b' ' || b == b'<' || b == b'>') {
        return None;
    }
    // URI autolink: `scheme:rest`
    if let Some(colon) = inner.find(':') {
        let scheme = &inner[..colon];
        if (2..=32).contains(&scheme.len())
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return Some((inner.to_string(), inner.to_string(), start + 1 + close + 1));
        }
    }
    // Email autolink
    if let Some(at) = inner.find('@')
        && at > 0
        && at + 1 < inner.len()
        && inner[at + 1..].contains('.')
    {
        return Some((
            format!("mailto:{inner}"),
            inner.to_string(),
            start + 1 + close + 1,
        ));
    }
    None
}

fn scan_inline_html(text: &str, start: usize) -> Option<usize> {
    let rest = &text[start..];
    if rest.starts_with("<!--") {
        let end = rest[4..].find("-->")?;
        return Some(start + 4 + end + 3);
    }
    if rest.starts_with("<?") {
        let end = rest[2..].find("?>")?;
        return Some(start + 2 + end + 2);
    }
    if rest.starts_with("<![CDATA[") {
        let end = rest[9..].find("]]>")?;
        return Some(start + 9 + end + 3);
    }
    let bytes = rest.as_bytes();
    if bytes.len() < 3 {
        return None;
    }
    let closing = bytes[1] == b'/';
    let name_start = if closing { 2 } else { 1 };
    if name_start >= bytes.len() || !bytes[name_start].is_ascii_alphabetic() {
        return None;
    }
    let mut i = name_start;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
        i += 1;
    }
    if closing {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        return (i < bytes.len() && bytes[i] == b'>').then_some(start + i + 1);
    }
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else {
            match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return Some(start + i + 1),
                b'<' => return None,
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn is_autolink_literal_boundary(b: u8) -> bool {
    b.is_ascii_whitespace() || matches!(b, b'(' | b'*' | b'_' | b'~' | b'[' | b'>')
}

fn scan_gfm_autolink(text: &str, start: usize) -> Option<(String, String, usize)> {
    let rest = &text[start..];
    let is_www = rest.starts_with("www.");
    let is_http = rest.starts_with("http://") || rest.starts_with("https://");
    if !is_www && !is_http {
        return None;
    }
    let mut end = 0;
    let bytes = rest.as_bytes();
    while end < bytes.len() && !bytes[end].is_ascii_whitespace() && bytes[end] != b'<' {
        end += 1;
    }
    // Trim GFM trailing punctuation.
    while end > 0 {
        let last = bytes[end - 1];
        if matches!(last, b'?' | b'!' | b'.' | b',' | b':' | b'*' | b'_' | b'~') {
            end -= 1;
        } else if last == b')' {
            let opens = rest[..end].bytes().filter(|&b| b == b'(').count();
            let closes = rest[..end].bytes().filter(|&b| b == b')').count();
            if closes > opens {
                end -= 1;
            } else {
                break;
            }
        } else {
            break;
        }
    }
    let display = &rest[..end];
    if is_www && !display[4..].contains('.') {
        return None;
    }
    if is_http && display.len() <= 8 {
        return None;
    }
    let url = if is_www {
        format!("http://{display}")
    } else {
        display.to_string()
    };
    Some((url, display.to_string(), start + end))
}

fn scan_footnote_ref(text: &str, start: usize) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let mut i = start + 2;
    while i < bytes.len() {
        match bytes[i] {
            b']' => {
                if i == start + 2 {
                    return None;
                }
                return Some((text[start + 2..i].to_string(), i + 1));
            }
            b' ' | b'\t' | b'\n' | b'\r' | b'[' => return None,
            _ => i += 1,
        }
    }
    None
}

fn find_matching_bracket(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += if i + 1 < bytes.len() { 2 } else { 1 },
            b'`' => {
                let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                if let Some((_, end)) = scan_code_span(text, i, run) {
                    i = end;
                } else {
                    i += run;
                }
            }
            b'[' => {
                depth += 1;
                i += 1;
            }
            b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn parse_inline_link_dest(text: &str, open_paren: usize) -> Option<(String, Option<String>, usize)> {
    let bytes = text.as_bytes();
    let mut i = open_paren + 1;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b')' {
        return Some((String::new(), None, i + 1));
    }

    let url = if bytes[i] == b'<' {
        i += 1;
        let url_start = i;
        while i < bytes.len() && bytes[i] != b'>' && bytes[i] != b'\n' {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
            } else {
                i += 1;
            }
        }
        if i >= bytes.len() || bytes[i] != b'>' {
            return None;
        }
        let u = unescape_string(&text[url_start..i]);
        i += 1;
        u
    } else {
        let url_start = i;
        let mut paren_depth = 0usize;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            match bytes[i] {
                b'\\' if i + 1 < bytes.len() => i += 2,
                b'(' => {
                    paren_depth += 1;
                    i += 1;
                }
                b')' => {
                    if paren_depth == 0 {
                        break;
                    }
                    paren_depth -= 1;
                    i += 1;
                }
                _ => i += 1,
            }
        }
        unescape_string(&text[url_start..i])
    };

    let ws_start = i;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b')' {
        return Some((url, None, i + 1));
    }

    // Optional title (`"..."`, `'...'`, `(...)`)
    if i == ws_start {
        return None;
    }
    let close_q = match bytes[i] {
        b'"' => b'"',
        b'\'' => b'\'',
        b'(' => b')',
        _ => return None,
    };
    i += 1;
    let title_start = i;
    while i < bytes.len() && bytes[i] != close_q {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
        } else {
            i += 1;
        }
    }
    if i >= bytes.len() {
        return None;
    }
    let title = unescape_string(&text[title_start..i]);
    i += 1;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b')' {
        Some((url, Some(title), i + 1))
    } else {
        None
    }
}

fn unescape_string(s: &str) -> String {
    if !s.contains('\\') && !s.contains('&') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_punctuation() {
            out.push(bytes[i + 1] as char);
            i += 2;
        } else if bytes[i] == b'&'
            && let Some((decoded, len)) = decode_html_entity(&s[i..])
        {
            out.push_str(&decoded);
            i += len;
        } else {
            let ch = s[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn delimiter_flanking(text: &str, start: usize, end: usize, ch: u8) -> (bool, bool) {
    let before = text[..start].chars().next_back();
    let after = text[end..].chars().next();

    let before_ws = before.is_none_or(char::is_whitespace);
    let after_ws = after.is_none_or(char::is_whitespace);
    let before_punct = before.is_some_and(is_unicode_punct);
    let after_punct = after.is_some_and(is_unicode_punct);

    let left = !after_ws && (!after_punct || before_ws || before_punct);
    let right = !before_ws && (!before_punct || after_ws || after_punct);

    if ch == b'_' {
        let can_open = left && (!right || before_punct);
        let can_close = right && (!left || after_punct);
        (can_open, can_close)
    } else {
        (left, right)
    }
}

fn is_unicode_punct(c: char) -> bool {
    c.is_ascii_punctuation()
        || matches!(
            c as u32,
            0x2000..=0x206F | 0x3001..=0x303F | 0xFF01..=0xFF0F | 0xFF1A..=0xFF20 | 0xFF3B..=0xFF40 | 0xFF5B..=0xFF65
        )
}

// ---------------------------------------------------------------------------
// Block helpers (indent, fences, headings, lists, tables, HTML, definitions)
// ---------------------------------------------------------------------------

#[inline]
fn is_blank(line: &str) -> bool {
    line.bytes().all(|b| b == b' ' || b == b'\t')
}

#[inline]
fn count_indent(line: &str) -> (usize, &str) {
    let bytes = line.as_bytes();
    let mut cols = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' => {
                cols += 1;
                i += 1;
            }
            b'\t' => {
                cols += 4 - (cols % 4);
                i += 1;
            }
            _ => break,
        }
    }
    (cols, &line[i..])
}

fn strip_indent(line: &str, max_cols: usize) -> &str {
    let off = indent_byte_offset(line, max_cols);
    &line[off..]
}

fn indent_byte_offset(line: &str, max_cols: usize) -> usize {
    let bytes = line.as_bytes();
    let mut cols = 0;
    let mut i = 0;
    while i < bytes.len() && cols < max_cols {
        match bytes[i] {
            b' ' => {
                cols += 1;
                i += 1;
            }
            b'\t' => {
                let next = cols + (4 - (cols % 4));
                if next > max_cols {
                    break;
                }
                cols = next;
                i += 1;
            }
            _ => break,
        }
    }
    i
}

fn parse_atx_heading(rest: &str, lead_bytes: usize) -> Option<(u8, usize, usize)> {
    let bytes = rest.as_bytes();
    let hashes = bytes.iter().take_while(|&&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    if hashes < bytes.len() && bytes[hashes] != b' ' && bytes[hashes] != b'\t' {
        return None;
    }
    let after_hashes = &rest[hashes..];
    let trimmed_start = after_hashes.trim_start_matches([' ', '\t']);
    let start_in_line = lead_bytes + hashes + (after_hashes.len() - trimmed_start.len());
    let mut content = trimmed_start.trim_end_matches([' ', '\t']);
    // Strip optional closing `#` sequence preceded by space/tab (or whole line is `#`).
    let trailing_hashes = content.bytes().rev().take_while(|&b| b == b'#').count();
    if trailing_hashes > 0 {
        let before_hashes = &content[..content.len() - trailing_hashes];
        if before_hashes.is_empty()
            || before_hashes.ends_with(' ')
            || before_hashes.ends_with('\t')
        {
            content = before_hashes.trim_end_matches([' ', '\t']);
        }
    }
    let end_in_line = start_in_line + content.len();
    Some((hashes as u8, start_in_line, end_in_line))
}

fn parse_setext_underline(rest: &str) -> Option<u8> {
    let trimmed = rest.trim_end_matches([' ', '\t']);
    if trimmed.is_empty() {
        return None;
    }
    let first = trimmed.as_bytes()[0];
    if (first == b'=' || first == b'-') && trimmed.bytes().all(|b| b == first) {
        Some(if first == b'=' { 1 } else { 2 })
    } else {
        None
    }
}

fn is_thematic_break(rest: &str) -> bool {
    let bytes = rest.as_bytes();
    let Some(&marker) = bytes.first() else {
        return false;
    };
    if !matches!(marker, b'-' | b'*' | b'_') {
        return false;
    }
    let mut count = 0;
    for &b in bytes {
        if b == marker {
            count += 1;
        } else if b != b' ' && b != b'\t' {
            return false;
        }
    }
    count >= 3
}

fn parse_code_fence_open(rest: &str) -> Option<(u8, usize, Option<String>, Option<String>)> {
    let bytes = rest.as_bytes();
    let &ch = bytes.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = bytes.iter().take_while(|&&b| b == ch).count();
    if len < 3 {
        return None;
    }
    let info_raw = rest[len..].trim();
    if ch == b'`' && info_raw.contains('`') {
        return None;
    }
    if info_raw.is_empty() {
        return Some((ch, len, None, None));
    }
    let mut parts = info_raw.splitn(2, |c: char| c.is_ascii_whitespace());
    let lang = parts.next().map(unescape_string);
    let meta = parts
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(unescape_string);
    Some((ch, len, lang, meta))
}

fn is_closing_fence(rest: &str, ch: u8, min_len: usize) -> bool {
    let bytes = rest.as_bytes();
    let len = bytes.iter().take_while(|&&b| b == ch).count();
    len >= min_len && rest[len..].bytes().all(|b| b == b' ' || b == b'\t')
}

fn is_escaped_at(bytes: &[u8], idx: usize) -> bool {
    let mut bs = 0;
    let mut k = idx;
    while k > 0 && bytes[k - 1] == b'\\' {
        bs += 1;
        k -= 1;
    }
    bs % 2 == 1
}

fn find_unescaped_dollar_run(s: &str, run_len: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && !is_escaped_at(bytes, i) {
            let count = bytes[i..].iter().take_while(|&&b| b == b'$').count();
            if count == run_len {
                return Some(i);
            }
            i += count;
        } else {
            i += 1;
        }
    }
    None
}

fn find_unescaped_close_bracket(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 1 < bytes.len() {
        if bytes[i] == b'\\' && bytes[i + 1] == b']' && !is_escaped_at(bytes, i) {
            return Some(i);
        }
        i += 1;
    }
    None
}

struct ListMarker {
    ordered: bool,
    start: Option<u32>,
    delim: u8,
    marker_len: usize,
}

fn parse_list_marker(rest: &str) -> Option<ListMarker> {
    let bytes = rest.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    if matches!(bytes[0], b'-' | b'*' | b'+') {
        if bytes.len() == 1 {
            return Some(ListMarker {
                ordered: false,
                start: None,
                delim: bytes[0],
                marker_len: 1,
            });
        }
        if bytes[1] == b' ' || bytes[1] == b'\t' {
            return Some(ListMarker {
                ordered: false,
                start: None,
                delim: bytes[0],
                marker_len: 2,
            });
        }
        return None;
    }
    let digits = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if (1..=9).contains(&digits) && digits < bytes.len() && matches!(bytes[digits], b'.' | b')') {
        let after = digits + 1;
        if after == bytes.len() || bytes[after] == b' ' || bytes[after] == b'\t' {
            let num = rest[..digits].parse::<u32>().ok()?;
            let marker_len = if after < bytes.len() { after + 1 } else { after };
            return Some(ListMarker {
                ordered: true,
                start: Some(num),
                delim: bytes[digits],
                marker_len,
            });
        }
    }
    None
}

fn is_paragraph_interrupting_list(rest: &str) -> bool {
    let Some(m) = parse_list_marker(rest) else {
        return false;
    };
    // CommonMark: ordered list can interrupt paragraph only if start == 1, and item is non-empty.
    if m.ordered && m.start != Some(1) {
        return false;
    }
    !rest[m.marker_len..].trim().is_empty()
}

fn is_block_interrupt_for_list(rest: &str, indent: usize, options: &ParseOptions) -> bool {
    if indent > 3 {
        return false;
    }
    (options.constructs.heading_atx && parse_atx_heading(rest, indent).is_some())
        || (options.constructs.thematic_break && is_thematic_break(rest))
        || (options.constructs.code_fenced && parse_code_fence_open(rest).is_some())
        || (options.constructs.math_flow && (rest.starts_with("$$") || rest.starts_with(r"\[")))
        || (options.constructs.block_quote && rest.starts_with('>'))
        || (options.constructs.list_item && parse_list_marker(rest).is_some())
}

fn parse_task_check(after_marker: &str) -> Option<(bool, usize)> {
    let b = after_marker.as_bytes();
    if b.len() >= 3
        && b[0] == b'['
        && matches!(b[1], b' ' | b'x' | b'X')
        && b[2] == b']'
        && (b.len() == 3 || b[3] == b' ' || b[3] == b'\t')
    {
        let skip = if b.len() > 3 { 4 } else { 3 };
        Some((b[1] != b' ', skip))
    } else {
        None
    }
}

fn parse_footnote_def_start(rest: &str) -> Option<(String, usize, ())> {
    let after = rest.strip_prefix("[^")?;
    let close = after.find("]:")?;
    let label = &after[..close];
    if label.is_empty() || label.bytes().any(|b| b.is_ascii_whitespace() || b == b'[') {
        return None;
    }
    let mut content_off = 2 + close + 2;
    while content_off < rest.len() && matches!(rest.as_bytes()[content_off], b' ' | b'\t') {
        content_off += 1;
    }
    Some((label.to_string(), content_off, ()))
}

fn parse_link_definition(
    text: &str,
    lines: &[LineSlice],
    start_idx: usize,
) -> Option<(String, String, Option<String>, usize)> {
    let first = &text[lines[start_idx].start..lines[start_idx].content_end];
    let (_, rest) = count_indent(first);
    if !rest.starts_with('[') || rest.starts_with("[^") {
        return None;
    }
    let close = rest[1..].find("]:")?;
    let label = &rest[1..1 + close];
    if label.trim().is_empty() || label.contains('[') || label.contains(']') {
        return None;
    }
    let after_colon = rest[1 + close + 2..].trim_start();
    if after_colon.is_empty() {
        return None;
    }
    let bytes = after_colon.as_bytes();
    let (url, mut pos) = if bytes[0] == b'<' {
        let end = after_colon[1..].find('>')?;
        (unescape_string(&after_colon[1..1 + end]), end + 2)
    } else {
        let end = after_colon
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(after_colon.len());
        (unescape_string(&after_colon[..end]), end)
    };
    if url.is_empty() {
        return None;
    }
    let rem = after_colon[pos..].trim();
    if rem.is_empty() {
        return Some((label.to_string(), url, None, 1));
    }
    let rb = rem.as_bytes();
    let close_q = match rb[0] {
        b'"' => b'"',
        b'\'' => b'\'',
        b'(' => b')',
        _ => return None,
    };
    if rb.len() >= 2 && rb[rb.len() - 1] == close_q {
        let title = unescape_string(&rem[1..rem.len() - 1]);
        pos = rem.len();
        let _ = pos;
        Some((label.to_string(), url, Some(title), 1))
    } else {
        None
    }
}

fn normalize_label(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

enum HtmlBlockKind {
    Raw(&'static [&'static str]),
    Until(&'static str),
    UntilBlank,
}

fn classify_html_block(rest: &str) -> Option<HtmlBlockKind> {
    if rest.starts_with("<!--") {
        return Some(HtmlBlockKind::Until("-->"));
    }
    if rest.starts_with("<?") {
        return Some(HtmlBlockKind::Until("?>"));
    }
    if rest.starts_with("<![CDATA[") {
        return Some(HtmlBlockKind::Until("]]>"));
    }
    if rest.starts_with("<!")
        && rest
            .as_bytes()
            .get(2)
            .is_some_and(u8::is_ascii_alphabetic)
    {
        return Some(HtmlBlockKind::Until(">"));
    }
    let lower = rest.to_ascii_lowercase();
    for (open, close) in [
        ("<pre", "</pre>"),
        ("<script", "</script>"),
        ("<style", "</style>"),
        ("<textarea", "</textarea>"),
    ] {
        if let Some(after) = lower.strip_prefix(open)
            && (after.is_empty()
                || matches!(after.as_bytes()[0], b' ' | b'\t' | b'>' | b'\r' | b'\n'))
        {
            return Some(HtmlBlockKind::Raw(match close {
                "</pre>" => &["</pre>"],
                "</script>" => &["</script>"],
                "</style>" => &["</style>"],
                _ => &["</textarea>"],
            }));
        }
    }
    if is_type6_html_block_start(rest) {
        return Some(HtmlBlockKind::UntilBlank);
    }
    None
}

fn is_type6_html_block_start(rest: &str) -> bool {
    let Some(after_lt) = rest.strip_prefix('<') else {
        return false;
    };
    let after_slash = after_lt.strip_prefix('/').unwrap_or(after_lt);
    let name_len = after_slash
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric())
        .count();
    if name_len == 0 {
        return false;
    }
    let after_name = &after_slash[name_len..];
    if !after_name.is_empty()
        && !matches!(after_name.as_bytes()[0], b' ' | b'\t' | b'>' | b'/')
    {
        return false;
    }
    let name = after_slash[..name_len].to_ascii_lowercase();
    matches!(
        name.as_str(),
        "address"
            | "article"
            | "aside"
            | "base"
            | "basefont"
            | "blockquote"
            | "body"
            | "caption"
            | "center"
            | "col"
            | "colgroup"
            | "dd"
            | "details"
            | "dialog"
            | "dir"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "frame"
            | "frameset"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "head"
            | "header"
            | "hr"
            | "html"
            | "iframe"
            | "legend"
            | "li"
            | "link"
            | "main"
            | "menu"
            | "menuitem"
            | "nav"
            | "noframes"
            | "ol"
            | "optgroup"
            | "option"
            | "p"
            | "param"
            | "search"
            | "section"
            | "summary"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "title"
            | "tr"
            | "track"
            | "ul"
    )
}

// ---------------------------------------------------------------------------
// GFM Table helpers (inline-code and math-span aware!)
// ---------------------------------------------------------------------------

fn parse_table_delimiter_row(line: &str) -> Option<Vec<AlignKind>> {
    let trimmed = line.trim();
    if !trimmed.contains('-') {
        return None;
    }
    let inner = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut aligns = Vec::new();
    for part in inner.split('|') {
        let cell = part.trim();
        if cell.is_empty() {
            return None;
        }
        let left = cell.starts_with(':');
        let right = cell.ends_with(':');
        // A streamed cell can be just `:`, so the two alignment markers overlap.
        let dashes = cell.get(usize::from(left)..cell.len() - usize::from(right))?;
        if dashes.is_empty() || !dashes.bytes().all(|b| b == b'-') {
            return None;
        }
        let align = match (left, right) {
            (true, true) => AlignKind::Center,
            (true, false) => AlignKind::Left,
            (false, true) => AlignKind::Right,
            (false, false) => AlignKind::None,
        };
        aligns.push(align);
    }
    if aligns.is_empty() || (!trimmed.contains('|') && aligns.len() == 1) {
        // Require at least one `|` on the delimiter line when single-column to avoid
        // matching a thematic break `---` as a 1-column table.
        if !trimmed.contains('|') {
            return None;
        }
    }
    Some(aligns)
}

/// Split a GFM table row into cell byte ranges, skipping `|` inside inline code `` `...` ``,
/// inline math `$...$`, `$$...$$`, `\(...\)`, and escaped `\|`.
fn split_table_cells(line: &str, math_enabled: bool) -> Vec<Range<usize>> {
    let bytes = line.as_bytes();
    let mut start = 0;
    while start < bytes.len() && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    let mut end = bytes.len();
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    if start >= end {
        return Vec::new();
    }

    let leading_pipe = bytes[start] == b'|';
    if leading_pipe {
        start += 1;
    }
    // Strip unescaped trailing `|` if not inside a math/code span.
    let mut pipes: Vec<usize> = Vec::new();
    let mut i = start;
    while i < end {
        match bytes[i] {
            b'\\' => {
                // `\(...\)` math inside table cell
                if math_enabled
                    && i + 1 < end
                    && bytes[i + 1] == b'('
                    && let Some((_, m_end)) = scan_inline_paren_math(&line[..end], i)
                {
                    i = m_end;
                    continue;
                }
                i += if i + 1 < end { 2 } else { 1 };
            }
            b'`' => {
                let run = bytes[i..end].iter().take_while(|&&b| b == b'`').count();
                if let Some((_, c_end)) = scan_code_span(&line[..end], i, run) {
                    i = c_end;
                } else {
                    i += run;
                }
            }
            b'$' if math_enabled => {
                let run = bytes[i..end].iter().take_while(|&&b| b == b'$').count();
                if run == 1 {
                    if let Some((_, m_end)) = scan_single_dollar_math(&line[..end], i) {
                        i = m_end;
                        continue;
                    }
                    i += 1;
                } else if let Some((_, m_end)) = scan_multi_dollar_math(&line[..end], i, run) {
                    i = m_end;
                } else {
                    i += run;
                }
            }
            b'|' => {
                pipes.push(i);
                i += 1;
            }
            _ => i += 1,
        }
    }

    if !leading_pipe && pipes.is_empty() {
        return Vec::new();
    }

    let mut cells = Vec::with_capacity(pipes.len() + 1);
    let mut cell_start = start;
    for &p in &pipes {
        cells.push(cell_start..p);
        cell_start = p + 1;
    }
    if cell_start < end {
        cells.push(cell_start..end);
    } else if !pipes.last().is_some_and(|&p| p + 1 == end) {
        // Leading pipe with empty cell (`| `)
        cells.push(cell_start..end);
    }
    cells
}

fn has_table_escaped_pipe_outside_math(cell: &str, math_enabled: bool) -> bool {
    let bytes = cell.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if math_enabled
                    && i + 1 < bytes.len()
                    && bytes[i + 1] == b'('
                    && let Some((_, m_end)) = scan_inline_paren_math(cell, i)
                {
                    i = m_end;
                    continue;
                }
                if i + 1 < bytes.len() && bytes[i + 1] == b'|' {
                    return true;
                }
                i += if i + 1 < bytes.len() { 2 } else { 1 };
            }
            b'`' => {
                let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                if let Some((_, c_end)) = scan_code_span(cell, i, run) {
                    i = c_end;
                } else {
                    i += run;
                }
            }
            b'$' if math_enabled => {
                let run = bytes[i..].iter().take_while(|&&b| b == b'$').count();
                if run == 1 {
                    if let Some((_, m_end)) = scan_single_dollar_math(cell, i) {
                        i = m_end;
                        continue;
                    }
                    i += 1;
                } else if let Some((_, m_end)) = scan_multi_dollar_math(cell, i, run) {
                    i = m_end;
                } else {
                    i += run;
                }
            }
            _ => i += 1,
        }
    }
    false
}

struct UnescapedCell {
    text: String,
    segments: Vec<(usize, usize, usize)>,
}

fn unescape_table_pipes_outside_math(cell: &str, math_enabled: bool) -> UnescapedCell {
    let bytes = cell.as_bytes();
    let mut text = String::with_capacity(cell.len());
    let mut segments: Vec<(usize, usize, usize)> = Vec::new();
    let mut seg_orig_start = 0usize;
    let mut seg_local_start = 0usize;
    let mut i = 0;

    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                if math_enabled
                    && i + 1 < bytes.len()
                    && bytes[i + 1] == b'('
                    && let Some((_, m_end)) = scan_inline_paren_math(cell, i)
                {
                    text.push_str(&cell[i..m_end]);
                    i = m_end;
                    continue;
                }
                if i + 1 < bytes.len() && bytes[i + 1] == b'|' {
                    if text.len() > seg_local_start {
                        segments.push((seg_local_start, text.len(), seg_orig_start));
                    }
                    let pipe_local = text.len();
                    text.push('|');
                    segments.push((pipe_local, text.len(), i + 1));
                    i += 2;
                    seg_orig_start = i;
                    seg_local_start = text.len();
                    continue;
                }
                let next = if i + 1 < bytes.len() { i + 2 } else { i + 1 };
                text.push_str(&cell[i..next]);
                i = next;
            }
            b'`' => {
                let run = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                let next = scan_code_span(cell, i, run)
                    .map(|(_, e)| e)
                    .unwrap_or(i + run);
                text.push_str(&cell[i..next]);
                i = next;
            }
            b'$' if math_enabled => {
                let run = bytes[i..].iter().take_while(|&&b| b == b'$').count();
                let next = if run == 1 {
                    scan_single_dollar_math(cell, i)
                        .map(|(_, e)| e)
                        .unwrap_or(i + 1)
                } else {
                    scan_multi_dollar_math(cell, i, run)
                        .map(|(_, e)| e)
                        .unwrap_or(i + run)
                };
                text.push_str(&cell[i..next]);
                i = next;
            }
            _ => {
                let ch = cell[i..].chars().next().unwrap();
                text.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    if text.len() > seg_local_start {
        segments.push((seg_local_start, text.len(), seg_orig_start));
    }
    UnescapedCell { text, segments }
}

