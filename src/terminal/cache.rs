//! Retain terminal rows and their glyph layouts across paints. Cells stay on
//! the terminal grid: shaping a whole row would change ligatures and wide glyphs.
use super::screen::{self, Screen};
use alacritty_terminal::{
    grid::Dimensions,
    index::{Column, Line, Point as TermPoint},
    term::{
        TermMode,
        cell::{Cell, Flags},
        color::COUNT,
    },
    vte::ansi::{Color, CursorShape, NamedColor, Rgb},
};
use gpui_kit::{
    App, Bounds, Font, FontStyle, FontWeight, Hsla, Pixels, Point, ShapedLine, SharedString, Size,
    StrikethroughStyle, TextAlign, TextRun, UnderlineStyle, Window, fill, point, px, rgb, size,
};
use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    hash::{Hash as _, Hasher as _},
    ops::Range,
    rc::Rc,
};

type Selection = Option<((usize, usize), (usize, usize))>;

const MAX_GLYPH_CACHE: usize = 4096;

#[derive(Clone, Eq, Hash, PartialEq)]
enum CellText {
    Char(char),
    Cluster(Box<str>),
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct GlyphKey {
    text: CellText,
    rgb: [u8; 3],
    style_bits: u8,
}

struct BackgroundRun {
    columns: Range<usize>,
    color: Hsla,
}

#[derive(Default)]
struct CachedRow {
    cells: Vec<Cell>,
    hash: u64,
    text: String,
    backgrounds: Vec<BackgroundRun>,
    glyphs: Vec<(usize, Rc<ShapedLine>)>,
    prepared: bool,
}

pub(super) struct RenderCache {
    rows: Vec<CachedRow>,
    palette: [Rgb; COUNT],
    font: Option<(Font, Pixels)>,
    glyph_cache: HashMap<GlyphKey, Rc<ShapedLine>>,
    last_sync: Option<(u64, usize, Hsla, Hsla)>,
    pub text: SharedString,
    pub cell: Size<Pixels>,
    pub cursor: TermPoint,
    pub cursor_shape: CursorShape,
    pub mode: TermMode,
}

impl Default for RenderCache {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            palette: [Rgb { r: 0, g: 0, b: 0 }; COUNT],
            font: None,
            glyph_cache: HashMap::new(),
            last_sync: None,
            text: "".into(),
            cell: size(px(8.), px(16.)),
            cursor: TermPoint::new(Line(0), Column(0)),
            cursor_shape: CursorShape::Hidden,
            mode: TermMode::empty(),
        }
    }
}

impl RenderCache {
    /// Borrow the emulator only while comparing/copying changed rows. Text
    /// shaping and painting never hold the PTY worker's screen lock.
    pub fn sync(&mut self, screen: &Screen, scroll: usize, foreground: Hsla, background: Hsla) {
        let scroll = scroll.min(screen.term.history_size());
        let sync_key = (screen.generation, scroll, foreground, background);
        if self.last_sync == Some(sync_key) {
            return;
        }
        self.last_sync = Some(sync_key);

        let palette = screen::palette(screen.term.colors(), foreground, background);
        if self.palette != palette {
            self.palette = palette;
            for row in &mut self.rows {
                row.prepared = false;
            }
        }
        let count = screen.term.screen_lines();
        let same_count = self.rows.len() == count;
        let all_match_in_place = same_count
            && self
                .rows
                .iter()
                .enumerate()
                .all(|(index, row)| row.cells == screen.row(index, scroll));

        if !all_match_in_place {
            let mut old_rows: Vec<Option<CachedRow>> =
                std::mem::take(&mut self.rows).into_iter().map(Some).collect();
            let mut next_rows: Vec<Option<CachedRow>> = (0..count).map(|_| None).collect();
            let mut unmatched = Vec::new();
            for index in 0..count {
                let cells = screen.row(index, scroll);
                if old_rows
                    .get(index)
                    .and_then(|slot| slot.as_ref())
                    .is_some_and(|row| row.cells == cells)
                {
                    next_rows[index] = old_rows[index].take();
                } else {
                    unmatched.push(index);
                }
            }
            if !unmatched.is_empty() {
                // Pool remaining old rows by content hash so scrolling reuses
                // prepared rows (glyphs, backgrounds, text) instead of reshaping.
                let mut pool: HashMap<u64, Vec<usize>> = HashMap::with_capacity(old_rows.len());
                for (old_index, slot) in old_rows.iter().enumerate() {
                    if let Some(row) = slot {
                        pool.entry(row.hash).or_default().push(old_index);
                    }
                }
                let mut still_unmatched = Vec::new();
                for index in unmatched {
                    let cells = screen.row(index, scroll);
                    let hash = hash_cells(cells);
                    let reused = pool.get_mut(&hash).and_then(|bucket| {
                        let pos = bucket.iter().position(|&old_idx| {
                            old_rows[old_idx]
                                .as_ref()
                                .is_some_and(|row| row.cells == cells)
                        })?;
                        let old_idx = bucket.swap_remove(pos);
                        old_rows[old_idx].take()
                    });
                    if let Some(row) = reused {
                        next_rows[index] = Some(row);
                    } else {
                        still_unmatched.push((index, hash));
                    }
                }
                let mut spares = old_rows.into_iter().flatten();
                for (index, hash) in still_unmatched {
                    let cells = screen.row(index, scroll);
                    let mut row = spares.next().unwrap_or_default();
                    row.cells.clear();
                    row.cells.extend_from_slice(cells);
                    row.hash = hash;
                    row.text = screen::row_text(cells);
                    row.prepared = false;
                    next_rows[index] = Some(row);
                }
            }
            self.rows = next_rows
                .into_iter()
                .map(|row| row.expect("every viewport row populated"))
                .collect();

            let capacity = self.rows.iter().map(|row| row.text.len() + 1).sum();
            let mut text = String::with_capacity(capacity);
            for (index, row) in self.rows.iter().enumerate() {
                if index != 0 {
                    text.push('\n');
                }
                text.push_str(&row.text);
            }
            self.text = text.into();
        }
        self.cursor = screen.term.grid().cursor.point;
        self.cursor_shape = screen.term.cursor_style().shape;
        self.mode = *screen.term.mode();
    }

    pub fn foreground(&self) -> Hsla {
        to_color(self.palette[NamedColor::Foreground as usize])
    }

    pub fn background(&self) -> Hsla {
        to_color(self.palette[NamedColor::Background as usize])
    }

    fn cursor_cell(&self) -> Option<&Cell> {
        let row = usize::try_from(self.cursor.line.0).ok()?;
        self.rows.get(row)?.cells.get(self.cursor.column.0)
    }

    pub fn cursor_is_wide(&self) -> bool {
        self.cursor_cell()
            .is_some_and(|cell| cell.flags.contains(Flags::WIDE_CHAR))
    }

    pub fn paint_cursor_glyph(
        &mut self,
        origin: Point<Pixels>,
        font: Font,
        font_size: Pixels,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(cell) = self.cursor_cell().cloned() else {
            return;
        };
        if (cell.c == ' '
            && !cell
                .flags
                .intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT))
            || cell.flags.intersects(
                Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER | Flags::HIDDEN,
            )
        {
            return;
        }
        let bg_rgb = self.palette[NamedColor::Background as usize];
        let flags = cell.flags - Flags::DIM;
        let line = self.shape_cell_glyph(&cell, bg_rgb, flags, &font, font_size, window);
        let _ = line.paint(origin, self.cell.height, TextAlign::Left, None, window, cx);
    }

    fn shape_cell_glyph(
        &mut self,
        cell: &Cell,
        fg_rgb: Rgb,
        flags: Flags,
        font: &Font,
        font_size: Pixels,
        window: &mut Window,
    ) -> Rc<ShapedLine> {
        let cell_text = match cell.zerowidth() {
            Some(zero) if !zero.is_empty() => {
                let mut text = String::with_capacity(cell.c.len_utf8() + zero.len() * 4);
                text.push(cell.c);
                text.extend(zero);
                CellText::Cluster(text.into_boxed_str())
            }
            _ => CellText::Char(cell.c),
        };
        let key = GlyphKey {
            text: cell_text,
            rgb: [fg_rgb.r, fg_rgb.g, fg_rgb.b],
            style_bits: glyph_style_bits(flags),
        };
        if let Some(cached) = self.glyph_cache.get(&key) {
            return cached.clone();
        }
        let mut fg = to_color(fg_rgb);
        if flags.contains(Flags::DIM) {
            fg.a *= 0.65;
        }
        let shared: SharedString = match &key.text {
            CellText::Char(c) => {
                let mut buf = [0u8; 4];
                c.encode_utf8(&mut buf).to_owned().into()
            }
            CellText::Cluster(s) => s.as_ref().to_owned().into(),
        };
        let run = text_run(shared.len(), font.clone(), fg, flags);
        let shaped = Rc::new(
            window
                .text_system()
                .shape_line(shared, font_size, &[run], None),
        );
        if self.glyph_cache.len() >= MAX_GLYPH_CACHE {
            self.glyph_cache.clear();
        }
        self.glyph_cache.insert(key, shaped.clone());
        shaped
    }

    pub fn prepare(&mut self, font: Font, font_size: Pixels, window: &mut Window) {
        if self
            .font
            .as_ref()
            .is_none_or(|(previous_font, previous_size)| {
                previous_font != &font || *previous_size != font_size
            })
        {
            let run = text_run(1, font.clone(), self.foreground(), Flags::empty());
            self.cell = size(
                window
                    .text_system()
                    .shape_line("M".into(), font_size, &[run], None)
                    .width
                    .max(px(1.)),
                (font_size * 1.5).ceil(),
            );
            self.font = Some((font.clone(), font_size));
            self.glyph_cache.clear();
            for row in &mut self.rows {
                row.prepared = false;
            }
        }
        let default_background = self.palette[NamedColor::Background as usize];
        let mut rows = std::mem::take(&mut self.rows);
        for row in &mut rows {
            if row.prepared {
                continue;
            }
            row.backgrounds.clear();
            row.glyphs.clear();
            for (column, cell) in row.cells.iter().enumerate() {
                let inverse = cell.flags.contains(Flags::INVERSE);
                let bg = screen::color(if inverse { cell.fg } else { cell.bg }, &self.palette);
                if bg != default_background {
                    let color = to_color(bg);
                    if let Some(previous) = row.backgrounds.last_mut()
                        && previous.columns.end == column
                        && previous.color == color
                    {
                        previous.columns.end += 1;
                    } else {
                        row.backgrounds.push(BackgroundRun {
                            columns: column..column + 1,
                            color,
                        });
                    }
                }
                if (cell.c == ' '
                    && !cell
                        .flags
                        .intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT))
                    || cell.flags.intersects(
                        Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER | Flags::HIDDEN,
                    )
                {
                    continue;
                }
                let fg_rgb = screen::color(if inverse { cell.bg } else { cell.fg }, &self.palette);
                let line =
                    self.shape_cell_glyph(cell, fg_rgb, cell.flags, &font, font_size, window);
                row.glyphs.push((column, line));
            }
            row.prepared = true;
        }
        self.rows = rows;
    }

    pub fn paint(
        &self,
        bounds: Bounds<Pixels>,
        selection: Selection,
        selection_color: Hsla,
        window: &mut Window,
        cx: &mut App,
    ) {
        let visible_rows = (bounds.size.height / self.cell.height).ceil().max(0.) as usize;
        let visible_columns = (bounds.size.width / self.cell.width).ceil().max(0.) as usize;
        let background = self.background();
        for (index, row) in self.rows.iter().take(visible_rows).enumerate() {
            let top = bounds.top() + self.cell.height * index as f32;
            // One base rectangle replaces the per-cell fills, preserving row
            // paint order even when a glyph overhangs its line height.
            window.paint_quad(fill(
                Bounds::new(
                    point(bounds.left(), top),
                    size(self.cell.width * row.cells.len() as f32, self.cell.height),
                ),
                background,
            ));
            for run in &row.backgrounds {
                if run.columns.start >= visible_columns {
                    break;
                }
                window.paint_quad(fill(
                    Bounds::new(
                        point(
                            bounds.left() + self.cell.width * run.columns.start as f32,
                            top,
                        ),
                        size(self.cell.width * run.columns.len() as f32, self.cell.height),
                    ),
                    run.color,
                ));
            }
            if let Some((start, end)) = selection
                && index >= start.0
                && index <= end.0
            {
                let first = if index == start.0 { start.1 } else { 0 }.min(row.cells.len());
                let last = if index == end.0 {
                    end.1.saturating_add(1)
                } else {
                    row.cells.len()
                }
                .min(row.cells.len());
                if first < last {
                    window.paint_quad(fill(
                        Bounds::new(
                            point(bounds.left() + self.cell.width * first as f32, top),
                            size(self.cell.width * (last - first) as f32, self.cell.height),
                        ),
                        selection_color,
                    ));
                }
            }
            // Paint backgrounds before glyphs so spacer cells cannot erase
            // the right half of a wide glyph.
            for (column, line) in &row.glyphs {
                if *column >= visible_columns {
                    break;
                }
                let origin = point(bounds.left() + self.cell.width * *column as f32, top);
                let _ = line.paint(origin, self.cell.height, TextAlign::Left, None, window, cx);
            }
        }
    }
}

fn text_run(len: usize, mut font: Font, color: Hsla, flags: Flags) -> TextRun {
    if flags.contains(Flags::BOLD) {
        font.weight = FontWeight::BOLD;
    }
    if flags.contains(Flags::ITALIC) {
        font.style = FontStyle::Italic;
    }
    TextRun {
        len,
        font,
        color,
        background_color: None,
        underline: flags
            .intersects(Flags::ALL_UNDERLINES)
            .then_some(UnderlineStyle {
                color: Some(color),
                thickness: px(1.),
                wavy: flags.contains(Flags::UNDERCURL),
            }),
        strikethrough: flags
            .contains(Flags::STRIKEOUT)
            .then_some(StrikethroughStyle {
                color: Some(color),
                thickness: px(1.),
            }),
    }
}

fn to_color(value: Rgb) -> Hsla {
    rgb((value.r as u32) << 16 | (value.g as u32) << 8 | value.b as u32).into()
}

fn glyph_style_bits(flags: Flags) -> u8 {
    let mut bits = 0u8;
    if flags.contains(Flags::BOLD) {
        bits |= 1 << 0;
    }
    if flags.contains(Flags::ITALIC) {
        bits |= 1 << 1;
    }
    if flags.contains(Flags::DIM) {
        bits |= 1 << 2;
    }
    if flags.intersects(Flags::ALL_UNDERLINES) {
        bits |= 1 << 3;
    }
    if flags.contains(Flags::UNDERCURL) {
        bits |= 1 << 4;
    }
    if flags.contains(Flags::STRIKEOUT) {
        bits |= 1 << 5;
    }
    bits
}

fn hash_color(color: Color, hasher: &mut impl std::hash::Hasher) {
    match color {
        Color::Spec(rgb) => (0u8, rgb.r, rgb.g, rgb.b).hash(hasher),
        Color::Indexed(index) => (1u8, index).hash(hasher),
        Color::Named(name) => (2u8, name as u16).hash(hasher),
    }
}

fn hash_cells(cells: &[Cell]) -> u64 {
    let mut hasher = DefaultHasher::new();
    cells.len().hash(&mut hasher);
    for cell in cells {
        cell.c.hash(&mut hasher);
        cell.flags.bits().hash(&mut hasher);
        hash_color(cell.fg, &mut hasher);
        hash_color(cell.bg, &mut hasher);
        if let Some(zero) = cell.zerowidth() {
            zero.hash(&mut hasher);
        }
    }
    hasher.finish()
}
