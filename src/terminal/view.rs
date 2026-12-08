use super::{TerminalSession, cache::RenderCache, keys, screen::Size};
use crate::mode::Mode;
use alacritty_terminal::{
    grid::Dimensions,
    index::{Column, Line, Point as TermPoint},
    term::TermMode,
    vte::ansi::CursorShape,
};
use gpui_kit::{
    App, Bounds, ClipboardItem, Context, ElementInputHandler, Entity, EntityInputHandler,
    FocusHandle, Focusable, Font, InteractiveElement as _, IntoElement, Keystroke, MouseButton,
    ParentElement as _, Pixels, Point, Render, Role, StatefulInteractiveElement as _, Styled as _,
    TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window, canvas,
    component::{ActiveTheme as _, button::Button}, div, fill, outline, point, px, size,
};
use std::ops::Range;

pub(crate) struct TerminalView {
    pub(crate) session: Entity<TerminalSession>,
    focus: FocusHandle,
    scroll: usize,
    bounds: Bounds<Pixels>,
    cell: gpui_kit::Size<Pixels>,
    cursor: Bounds<Pixels>,
    selection: Option<((usize, usize), (usize, usize))>,
    preedit: String,
    preedit_selection: Range<usize>,
    cache: RenderCache,
    visible: bool,
}

impl TerminalView {
    pub(crate) fn new(
        session: Entity<TerminalSession>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Repaint cached panes so entering Insert registers the text input handler again.
        cx.observe_global::<Mode>(|this, cx| {
            if this.visible {
                cx.notify();
            }
        })
        .detach();
        cx.observe_in(&session, window, |this, _, _, cx| {
            if this.visible {
                cx.notify();
            }
        })
        .detach();
        let focus = cx.focus_handle();
        cx.on_focus(&focus, window, |_, _, cx| cx.notify()).detach();
        cx.on_blur(&focus, window, |_, _, cx| cx.notify()).detach();
        cx.observe_window_activation(window, |this, _, cx| {
            if this.visible {
                cx.notify();
            }
        })
        .detach();
        Self {
            session,
            focus,
            scroll: 0,
            bounds: Bounds::default(),
            cell: size(px(8.), px(16.)),
            cursor: Bounds::default(),
            selection: None,
            preedit: String::new(),
            preedit_selection: 0..0,
            cache: RenderCache::default(),
            visible: true,
        }
    }

    pub(crate) fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible != visible {
            self.visible = visible;
            if visible {
                cx.notify();
            }
        }
    }

    pub(crate) fn focus(&self, window: &mut Window, cx: &mut App) {
        self.focus.focus(window, cx);
    }

    fn send(&mut self, bytes: Vec<u8>, window: &mut Window, cx: &mut Context<Self>) {
        let view_changed = self.scroll != 0 || self.selection.is_some();
        self.scroll = 0;
        self.selection = None;
        self.session
            .update(cx, |session, cx| session.write(bytes, window, cx));
        // The PTY echo notifies us when there is new output to draw.
        if view_changed {
            cx.notify();
        }
    }

    fn terminal_mode(&self, cx: &App) -> TermMode {
        *self
            .session
            .read(cx)
            .process
            .screen
            .lock()
            .unwrap()
            .term
            .mode()
    }

    pub(crate) fn key(
        &mut self,
        key: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if key.key == "escape" {
            self.preedit.clear();
            self.preedit_selection = 0..0;
            window.notify_text_input_changed(&self.focus);
            cx.set_global(Mode::Normal);
            cx.notify();
            return true;
        }
        let normal = *cx.global::<Mode>() == Mode::Normal;
        // In Insert these keys belong to the shell/TUI (especially Ctrl+D).
        if normal
            && let Some(nav) = crate::keymap::ScrollNav::from_keystroke(
                key,
                crate::keymap::ScrollOpts {
                    jk: false,
                    arrows: false,
                    ctrl_udbf: true,
                    pages: false,
                    home_end: false,
                    shift_g: false,
                },
            )
        {
            let fraction = match nav {
                crate::keymap::ScrollNav::HalfUp => 0.5_f32,
                crate::keymap::ScrollNav::HalfDown => -0.5_f32,
                crate::keymap::ScrollNav::PageUp => 1.0_f32,
                crate::keymap::ScrollNav::PageDown => -1.0_f32,
                _ => return false,
            };
            let rows = self.session.read(cx).process.screen.lock().unwrap().size.rows;
            let lines = ((rows as f32 * fraction.abs()).ceil() as i32).max(1);
            self.scroll_by(if fraction > 0. { lines } else { -lines }, cx);
            return true;
        }
        if !key.modifiers.alt && !key.modifiers.platform
            && ((key.modifiers.control && key.key.eq_ignore_ascii_case("c")
                && (key.modifiers.shift || normal))
                || (normal && !key.modifiers.control && !key.modifiers.shift && key.key == "y"))
        {
            self.copy(cx);
            return true;
        }
        if key.modifiers.control && key.modifiers.shift
            && !key.modifiers.alt && !key.modifiers.platform
            && key.key.eq_ignore_ascii_case("a")
        {
            let screen = self.session.read(cx).process.screen.lock().unwrap();
            self.selection = Some(((0, 0), (screen.term.screen_lines() - 1, screen.term.columns() - 1)));
            drop(screen);
            cx.notify();
            return true;
        }
        if *cx.global::<Mode>() != Mode::Insert {
            return false;
        }
        if (key.modifiers.control && key.modifiers.shift && key.key.eq_ignore_ascii_case("v"))
            || (key.modifiers.shift && key.key == "insert")
        {
            if let Some(item) = cx.read_from_clipboard() {
                self.paste(item, window, cx);
            }
            return true;
        }
        if key.modifiers.shift && matches!(key.key.as_str(), "pageup" | "pagedown") {
            let rows = self
                .session
                .read(cx)
                .process
                .screen
                .lock()
                .unwrap()
                .size
                .rows as i32;
            self.scroll_by(if key.key == "pageup" { rows } else { -rows }, cx);
            return true;
        }
        // Let the native IME handle editing keys until it commits its composition.
        if !self.preedit.is_empty() {
            return false;
        }
        if let Some(bytes) = keys::encode(key, self.terminal_mode(cx)) {
            self.send(bytes, window, cx);
            true
        } else {
            // Printable input goes through EntityInputHandler, not key_char;
            // otherwise IME input and keyboard-layout translation get duplicated.
            false
        }
    }

    pub(crate) fn scroll_to_edge(&mut self, bottom: bool, cx: &mut Context<Self>) {
        self.scroll = if bottom { 0 } else {
            self.session.read(cx).process.screen.lock().unwrap().term.history_size()
        };
        self.selection = None;
        cx.notify();
    }

    fn scroll_by(&mut self, lines: i32, cx: &mut Context<Self>) {
        let screen = self.session.read(cx).process.screen.lock().unwrap();
        let scroll = self
            .scroll
            .saturating_add_signed(lines as isize)
            .min(screen.term.history_size());
        drop(screen);
        if scroll != self.scroll || self.selection.is_some() {
            self.scroll = scroll;
            self.selection = None;
            cx.notify();
        }
    }

    fn position(&self, position: Point<Pixels>, cx: &App) -> (usize, usize) {
        let screen = self.session.read(cx).process.screen.lock().unwrap();
        let row = ((position.y - self.bounds.top()) / self.cell.height).max(0.) as usize;
        let col = ((position.x - self.bounds.left()) / self.cell.width).max(0.) as usize;
        (
            row.min(screen.term.screen_lines() - 1),
            col.min(screen.term.columns() - 1),
        )
    }

    fn copy(&self, cx: &mut App) {
        let text = {
            let screen = self.session.read(cx).process.screen.lock().unwrap();
            copy_text(&screen, self.selection, self.scroll)
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn mouse_report(
        &mut self,
        code: u8,
        released: bool,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mode = self.terminal_mode(cx);
        if *cx.global::<Mode>() != Mode::Insert || !mode.intersects(TermMode::MOUSE_MODE) {
            return false;
        }
        let (row, col) = self.position(position, cx);
        let bytes = if mode.contains(TermMode::SGR_MOUSE) {
            format!(
                "\x1b[<{code};{};{}{}",
                col + 1,
                row + 1,
                if released { 'm' } else { 'M' }
            )
            .into_bytes()
        } else if row < 223 && col < 223 {
            vec![
                27,
                b'[',
                b'M',
                if released { 35 } else { 32 + code },
                33 + col as u8,
                33 + row as u8,
            ]
        } else {
            return true;
        };
        self.send(bytes, window, cx);
        true
    }
}

/// Use the terminal's own extraction to preserve soft wraps, wide characters,
/// and combining marks. With no selection, copy the retained output/history.
fn copy_text(
    screen: &super::screen::Screen,
    selection: Option<((usize, usize), (usize, usize))>,
    scroll: usize,
) -> String {
    let term = &screen.term;
    if let Some((a, b)) = selection {
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        let offset = scroll.min(term.history_size()) as i32;
        let to_point = |(r, c): (usize, usize)| TermPoint::new(
            Line(r.min(term.screen_lines() - 1) as i32 - offset),
            Column(c.min(term.columns() - 1)),
        );
        term.bounds_to_string(to_point(start), to_point(end))
    } else {
        term.bounds_to_string(
            TermPoint::new(Line(-(term.history_size() as i32)), Column(0)),
            TermPoint::new(Line(term.screen_lines() as i32 - 1), Column(term.columns() - 1)),
        ).trim_end_matches('\n').to_owned()
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for TerminalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let session = self.session.read(cx);
        let label = session.label();
        let screen = session.process.screen.lock().unwrap();
        self.scroll = self.scroll.min(screen.term.history_size());
        self.cache.sync(
            &screen,
            self.scroll,
            cx.theme().foreground,
            cx.theme().background,
        );
        let text = self.cache.text.clone();
        let status = screen.exit.clone().unwrap_or_else(|| {
            if *cx.global::<Mode>() == Mode::Insert {
                "INSERT · Esc: Normal".into()
            } else {
                "NORMAL · gg/G: start/end · Ctrl+U/D: half page · Ctrl+B/F: page · i: input".into()
            }
        });
        drop(screen);
        let layout_view = cx.entity();
        let paint_view = cx.entity();
        div()
            .id("terminal")
            .role(Role::Group)
            .aria_label(label)
            .track_focus(&self.focus)
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(self.cache.background())
            .text_color(self.cache.foreground())
            .child(
                div()
                    .id("terminal-screen")
                    .role(Role::TextInput)
                    .aria_label("Terminal screen")
                    .aria_value(text)
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .p_1()
                    .overflow_hidden()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &gpui_kit::MouseDownEvent, window, cx| {
                            this.focus.focus(window, cx);
                            if event.modifiers.shift
                                || !this.mouse_report(0, false, event.position, window, cx)
                            {
                                let p = this.position(event.position, cx);
                                this.selection = Some((p, p));
                            }
                            cx.notify();
                        }),
                    )
                    .on_mouse_move(cx.listener(
                        |this, event: &gpui_kit::MouseMoveEvent, window, cx| {
                            if event.pressed_button == Some(MouseButton::Left) {
                                if let Some((start, _)) = this.selection {
                                    let selection =
                                        Some((start, this.position(event.position, cx)));
                                    if this.selection != selection {
                                        this.selection = selection;
                                        cx.notify();
                                    }
                                } else if this
                                    .terminal_mode(cx)
                                    .intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION)
                                {
                                    this.mouse_report(32, false, event.position, window, cx);
                                }
                            }
                        },
                    ))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, event: &gpui_kit::MouseUpEvent, window, cx| {
                            if this.selection.is_none() {
                                this.mouse_report(0, true, event.position, window, cx);
                            }
                        }),
                    )
                    .on_scroll(
                        cx.listener(|this, event: &gpui_kit::ScrollEvent, window, cx| {
                            let delta = event.delta.pixel_delta(this.cell.height).y;
                            if !event.modifiers.shift
                                && this.mouse_report(
                                    if delta > px(0.) { 64 } else { 65 },
                                    false,
                                    window.mouse_position(),
                                    window,
                                    cx,
                                )
                            {
                                cx.stop_propagation();
                                return;
                            }
                            let lines =
                                (f32::from(delta) / f32::from(this.cell.height)).round() as i32;
                            if lines != 0 {
                                this.scroll_by(lines, cx);
                            }
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        canvas(
                            move |bounds, window, cx| {
                                layout_view.update(cx, |this, cx| this.layout(bounds, window, cx));
                            },
                            move |bounds, _, window, cx| {
                                paint_view.update(cx, |this, cx| this.paint(bounds, window, cx));
                            },
                        )
                        .size_full(),
                    ),
            )
            .child(
                div()
                    .id("terminal-status")
                    .role(Role::Status)
                    .aria_label(status.clone())
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1()
                    .text_xs()
                    .bg(cx.theme().muted)
                    .text_color(cx.theme().muted_foreground)
                    .child(div().flex_1().min_w_0().truncate().child(format!(
                        "{status} · Shift+drag: select · Ctrl+Shift+C: copy"
                    )))
                    .child(Button::new("terminal-copy")
                        .label(if self.selection.is_some() { "Copy selection" } else { "Copy output" })
                        .on_click(cx.listener(|this, _, _, cx| this.copy(cx)))),

            )
    }
}

impl TerminalView {
    fn font(cx: &App) -> Font {
        Font {
            family: cx.theme().mono_font_family.clone(),
            ..Default::default()
        }
    }
    fn layout(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        self.cache
            .prepare(Self::font(cx), cx.theme().mono_font_size, window);
        self.cell = self.cache.cell;
        let size = Size {
            columns: ((bounds.size.width / self.cell.width).floor() as u16).clamp(2, 1000),
            rows: ((bounds.size.height / self.cell.height).floor() as u16).clamp(1, 1000),
            cell_width: f32::from(self.cell.width).round().max(1.) as u16,
            cell_height: f32::from(self.cell.height).round().max(1.) as u16,
        };
        self.bounds = bounds;
        if self.focus.is_focused(window) {
            self.session.update(cx, |session, _| session.resize(size));
        }
        let cursor = self.cache.cursor;
        let cursor_size = if self.cache.cursor_is_wide() {
            gpui_kit::size(self.cell.width * 2., self.cell.height)
        } else {
            self.cell
        };
        let next = Bounds::new(
            point(
                bounds.left() + self.cell.width * cursor.column.0 as f32,
                bounds.top() + self.cell.height * (cursor.line.0 + self.scroll as i32) as f32,
            ),
            cursor_size,
        );
        if self.cursor != next {
            self.cursor = next;
            if self.focus.is_focused(window) {
                window.invalidate_character_coordinates();
            }
        }
    }

    fn paint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        if *cx.global::<Mode>() == Mode::Insert {
            window.handle_input(
                &self.focus,
                ElementInputHandler::new(bounds, cx.entity()),
                cx,
            );
        }
        let selected = self
            .selection
            .map(|(a, b)| if a <= b { (a, b) } else { (b, a) });
        self.cache
            .paint(bounds, selected, cx.theme().selection, window, cx);
        let mode = self.cache.mode;
        let cursor_shape = self.cache.cursor_shape;
        let active_focus = self.focus.is_focused(window) && window.is_window_active();
        if self.scroll == 0
            && mode.contains(TermMode::SHOW_CURSOR)
            && cursor_shape != CursorShape::Hidden
        {
            let cursor = match cursor_shape {
                CursorShape::Beam => {
                    Bounds::new(self.cursor.origin, size(px(2.), self.cell.height))
                }
                CursorShape::Underline => Bounds::new(
                    point(self.cursor.left(), self.cursor.bottom() - px(2.)),
                    size(self.cursor.size.width, px(2.)),
                ),
                _ => self.cursor,
            };
            if active_focus && cursor_shape != CursorShape::HollowBlock {
                window.paint_quad(fill(cursor, self.cache.foreground()));
                if cursor_shape == CursorShape::Block {
                    self.cache.paint_cursor_glyph(
                        self.cursor.origin,
                        Self::font(cx),
                        cx.theme().mono_font_size,
                        window,
                        cx,
                    );
                }
            } else {
                window.paint_quad(
                    outline(cursor, self.cache.foreground(), Default::default())
                        .border_widths(px(1.)),
                );
            }
        }
        if !self.preedit.is_empty() {
            let run = TextRun {
                len: self.preedit.len(),
                font: Self::font(cx),
                color: self.cache.foreground(),
                background_color: Some(cx.theme().muted),
                underline: Some(UnderlineStyle {
                    color: None,
                    thickness: px(1.),
                    wavy: false,
                }),
                strikethrough: None,
            };
            let line = window.text_system().shape_line(
                self.preedit.clone().into(),
                cx.theme().mono_font_size,
                &[run],
                None,
            );
            let _ = line.paint(
                self.cursor.origin,
                self.cell.height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    }
}
impl EntityInputHandler for TerminalView {
    fn accepts_text_input(&self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        *cx.global::<Mode>() == Mode::Insert
    }
    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let chars = self.preedit.encode_utf16().collect::<Vec<_>>();
        let range = range.start.min(chars.len())..range.end.min(chars.len());
        *actual = Some(range.clone());
        Some(String::from_utf16_lossy(&chars[range]))
    }
    fn selected_text_range(
        &mut self,
        _: bool,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        (*cx.global::<Mode>() == Mode::Insert).then(|| UTF16Selection {
            range: self.preedit_selection.clone(),
            reversed: false,
        })
    }
    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.preedit.is_empty()).then(|| 0..self.preedit.encode_utf16().count())
    }
    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.preedit.is_empty() && self.preedit_selection == (0..0) {
            return;
        }
        self.preedit.clear();
        self.preedit_selection = 0..0;
        window.notify_text_input_changed(&self.focus);
        cx.notify();
    }
    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if *cx.global::<Mode>() != Mode::Insert {
            return;
        }
        self.unmark_text(window, cx);
        self.send(text.as_bytes().to_vec(), window, cx);
    }
    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        if *cx.global::<Mode>() != Mode::Insert {
            return;
        }
        if let Some(text) = item.text() {
            self.send(
                keys::paste(
                    &text,
                    self.terminal_mode(cx).contains(TermMode::BRACKETED_PASTE),
                ),
                window,
                cx,
            );
        }
    }
    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        selected: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if *cx.global::<Mode>() != Mode::Insert {
            return;
        }
        self.preedit = text.to_owned();
        let len = text.encode_utf16().count();
        self.preedit_selection = selected.unwrap_or(len..len);
        window.notify_text_input_changed(&self.focus);
        window.invalidate_character_coordinates();
        cx.notify();
    }
    fn bounds_for_range(
        &mut self,
        _: Range<usize>,
        _: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(self.cursor)
    }
    fn character_index_for_point(
        &mut self,
        _: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        Some(0)
    }
    fn text_length_utf16(&mut self, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        Some(self.preedit.encode_utf16().count())
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, Bounds, Quad, ScaledPixels, TestAppContext, VisualTestContext};

    use super::{TerminalSession, TerminalView};
    use crate::{
        mode::Mode,
        terminal::{TerminalKind, TerminalProcess},
    };

    fn same_bounds(a: Bounds<ScaledPixels>, b: Bounds<ScaledPixels>) -> bool {
        (a.origin.x.0 - b.origin.x.0).abs() < 0.5
            && (a.origin.y.0 - b.origin.y.0).abs() < 0.5
            && (a.size.width.0 - b.size.width.0).abs() < 0.5
            && (a.size.height.0 - b.size.height.0).abs() < 0.5
    }

    fn is_hollow_quad(quad: &Quad) -> bool {
        quad.background.is_transparent()
            && quad.border_color.a > 0.
            && quad.border_widths.top.0 > 0.
    }

    fn is_solid_quad(quad: &Quad) -> bool {
        !quad.background.is_transparent()
    }

    fn is_cell_sized(quad: &Quad) -> bool {
        let w = quad.bounds.size.width.0;
        let h = quad.bounds.size.height.0;
        w > 2. && w < 40. && h > 4. && h < 60.
    }

    #[gpui_kit::test]
    fn cursor_switches_between_hollow_and_solid_with_focus(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(Mode::Normal);
        });

        let process = TerminalProcess::from_bytes_for_test(b"hello\r");

        let (view, vcx) = cx.add_window_view(|window, cx| {
            let session =
                cx.new(|cx| TerminalSession::new(1, TerminalKind::Shell, process, window, cx));
            TerminalView::new(session, window, cx)
        });

        // 1. Unfocused pane in an active window: cursor is painted hollow (outline only).
        VisualTestContext::update(vcx, |window, cx| {
            window.activate_window();
            window.blur(cx);
        });
        vcx.run_until_parked();
        let cursor_bounds = VisualTestContext::update(vcx, |window, cx| {
            assert!(window.is_window_active());
            window.draw(cx).clear(cx);
            let mut hollow_bounds = Vec::new();
            for q in window
                .painted_quads()
                .into_iter()
                .filter(|q| is_hollow_quad(q) && is_cell_sized(q))
            {
                if !hollow_bounds.iter().any(|b| same_bounds(*b, q.bounds)) {
                    hollow_bounds.push(q.bounds);
                }
            }
            assert_eq!(
                hollow_bounds.len(),
                1,
                "expected one hollow cursor region when unfocused, got: {hollow_bounds:?}"
            );
            hollow_bounds[0]
        });

        // 2. Focused in an active window: the same cursor becomes solid and is no longer hollow.
        VisualTestContext::update(vcx, |window, cx| {
            let focus = view.read(cx).focus.clone();
            focus.focus(window, cx);
        });
        vcx.run_until_parked();
        VisualTestContext::update(vcx, |window, cx| {
            assert!(window.is_window_active());
            window.draw(cx).clear(cx);
            let at_cursor: Vec<_> = window
                .painted_quads()
                .into_iter()
                .filter(|q| same_bounds(q.bounds, cursor_bounds))
                .collect();
            assert!(
                at_cursor.iter().any(is_solid_quad),
                "expected a solid cursor quad when focused, got: {at_cursor:?}"
            );
            assert!(
                !at_cursor.iter().any(is_hollow_quad),
                "focused cursor must not remain hollow, got: {at_cursor:?}"
            );
        });

        // 3. Inactive window: the same cursor returns to hollow.
        vcx.deactivate_window();
        VisualTestContext::update(vcx, |window, cx| {
            assert!(!window.is_window_active());
            window.draw(cx).clear(cx);
            let at_cursor: Vec<_> = window
                .painted_quads()
                .into_iter()
                .filter(|q| same_bounds(q.bounds, cursor_bounds))
                .collect();
            assert!(
                at_cursor.iter().any(is_hollow_quad),
                "expected a hollow cursor quad when window is inactive, got: {at_cursor:?}"
            );
            assert!(
                !at_cursor.iter().any(is_solid_quad),
                "inactive window cursor must not stay solid, got: {at_cursor:?}"
            );
        });
    }
}
