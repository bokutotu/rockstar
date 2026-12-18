//! Pointer selection, wheel scrolling, scrollbar dragging, CodeLens clicks, and hover.
use std::time::Duration;

use gpui_kit::{
    Bounds, Context, MouseDownEvent, MouseMoveEvent, Pixels, Point, ScrollEvent, Window, px,
};

use super::{ScrollbarDrag, ScrollbarDragAxis, TEXT_PADDING_LEFT};
use crate::{
    file_view::{
        FileView,
        vim::{boundary, next, normal_cursor, prev},
    },
    mode::Mode,
};

impl FileView {
    pub(super) fn point_to_offset(&self, pos: Point<Pixels>, cx: &Context<Self>) -> usize {
        let buffer = self.buffer.read(cx);
        let text_bounds = self.surface.text_bounds;
        let line_h = f32::from(self.surface.line_height).max(1.);
        let rel_y = f32::from(pos.y - text_bounds.top() - self.surface.scroll.y);
        let total_rows = self.surface.projection.display_row_count().max(1);
        let display_row = if rel_y <= 0. {
            0
        } else {
            ((rel_y / line_h).floor() as usize).min(total_rows - 1)
        };
        if let Some(diff) = &self.surface.projection.diff
            && diff.kind(display_row) == crate::diff::RowKind::Gap
        {
            return buffer.line_start(diff.line(display_row));
        }
        let line = self.surface.projection.display_row_to_line(display_row);
        let line_start = buffer.line_start(line);
        let line_end = buffer.line_end(line);
        let rel_x = (pos.x - text_bounds.left() - TEXT_PADDING_LEFT - self.surface.scroll.x)
            .max(px(0.));
        let local = if let Some(cached) = self.surface.cache.get(line) {
            cached.source_offset_for_x(rel_x)
        } else {
            let approx = (f32::from(rel_x) / f32::from(self.surface.cell_width).max(1.)).round()
                as usize;
            buffer
                .line_str(line)
                .char_indices()
                .nth(approx)
                .map_or(line_end - line_start, |(i, _)| i)
        };
        boundary(&buffer.text, (line_start + local).min(line_end))
    }

    pub(crate) fn handle_surface_scroll(
        &mut self,
        event: &ScrollEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut delta = event.delta.pixel_delta(self.surface.line_height);
        if event.modifiers.shift && delta.x == px(0.) {
            delta.x = delta.y;
            delta.y = px(0.);
        }
        let old = self.surface.scroll;
        self.surface.scroll.x += delta.x;
        self.surface.scroll.y += delta.y;
        self.surface.clamp_scroll(self.surface.text_bounds.size);
        if self.surface.scroll != old {
            self.dismiss_hover_popup(cx);
            cx.stop_propagation();
            cx.notify();
        }
    }

    pub(crate) fn handle_surface_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        lens_hitboxes: &[(Bounds<Pixels>, usize)],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.diff_side().is_some() && self.surface.gutter_bounds.contains(&event.position) {
            // Diff line numbers are separate review-comment buttons.
            return;
        }
        self.focus.focus(window, cx);
        self.dismiss_completion(cx);
        self.dismiss_hover_popup(cx);

        // 1. Vertical scrollbar click / drag.
        if let Some(track) = self.surface.v_track_bounds
            && track.contains(&event.position)
        {
            let max_y = self.surface.max_scroll_y(self.surface.text_bounds.size.height);
            if let Some(thumb) = self.surface.v_thumb_bounds {
                if thumb.contains(&event.position) {
                    self.surface.scrollbar_drag = Some(ScrollbarDrag {
                        axis: ScrollbarDragAxis::Vertical,
                        grab_offset: event.position.y - thumb.top(),
                    });
                } else {
                    let travel = (track.size.height - thumb.size.height).max(px(1.));
                    let target = (event.position.y - track.top() - thumb.size.height * 0.5)
                        .clamp(px(0.), travel);
                    self.surface.scroll.y = -(max_y * (f32::from(target) / f32::from(travel)));
                    self.surface.clamp_scroll(self.surface.text_bounds.size);
                    self.surface.scrollbar_drag = Some(ScrollbarDrag {
                        axis: ScrollbarDragAxis::Vertical,
                        grab_offset: thumb.size.height * 0.5,
                    });
                }
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }

        // 2. Horizontal scrollbar click / drag.
        if let Some(track) = self.surface.h_track_bounds
            && track.contains(&event.position)
        {
            let max_x = self.surface.max_scroll_x(self.surface.text_bounds.size.width);
            if let Some(thumb) = self.surface.h_thumb_bounds {
                if thumb.contains(&event.position) {
                    self.surface.scrollbar_drag = Some(ScrollbarDrag {
                        axis: ScrollbarDragAxis::Horizontal,
                        grab_offset: event.position.x - thumb.left(),
                    });
                } else {
                    let travel = (track.size.width - thumb.size.width).max(px(1.));
                    let target = (event.position.x - track.left() - thumb.size.width * 0.5)
                        .clamp(px(0.), travel);
                    self.surface.scroll.x = -(max_x * (f32::from(target) / f32::from(travel)));
                    self.surface.clamp_scroll(self.surface.text_bounds.size);
                    self.surface.scrollbar_drag = Some(ScrollbarDrag {
                        axis: ScrollbarDragAxis::Horizontal,
                        grab_offset: thumb.size.width * 0.5,
                    });
                }
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }

        // 3. CodeLens click.
        for &(hb, action_id) in lens_hitboxes {
            if hb.contains(&event.position) {
                self.invoke_lens(action_id, window, cx);
                cx.stop_propagation();
                return;
            }
        }

        let offset = self.point_to_offset(event.position, cx);

        // 4. Ctrl/Cmd + Click -> Go to Definition.
        if event.modifiers.control || event.modifiers.platform {
            self.vim.cursor = normal_cursor(&self.buffer.read(cx).text, offset);
            self.sync_selections(cx);
            self.start_lsp_request("textDocument/definition", "definitionProvider", window, cx);
            cx.stop_propagation();
            return;
        }

        // 5. Double-click word select / Triple-click line select.
        if event.click_count == 2 {
            let text = &self.buffer.read(cx).text;
            let key = |c: char| c.is_alphanumeric() || c == '_';
            let mut a = offset;
            let mut b = offset;
            while a > 0 && text[..a].chars().next_back().is_some_and(key) {
                a = prev(text, a);
            }
            while b < text.len() && text[b..].chars().next().is_some_and(key) {
                b = next(text, b);
            }
            if b > a {
                self.vim.anchor = a;
                self.vim.cursor = prev(text, b);
                self.set_mode(Mode::Visual, cx);
                self.sync_selections(cx);
                cx.stop_propagation();
                return;
            }
        } else if event.click_count >= 3 {
            let buffer = self.buffer.read(cx);
            let line = buffer.line_of(offset);
            self.vim.anchor = buffer.line_start(line);
            self.vim.cursor = normal_cursor(&buffer.text, buffer.line_end(line));
            self.set_mode(Mode::VisualLine, cx);
            self.sync_selections(cx);
            cx.stop_propagation();
            return;
        }

        // 6. Single click: move cursor and start drag selection.
        let cursor = if self.vim.mode.is_insert() {
            offset
        } else {
            normal_cursor(&self.buffer.read(cx).text, offset)
        };
        if self.vim.mode.is_visual() {
            self.set_mode(Mode::Normal, cx);
        }
        self.vim.cursor = cursor;
        self.vim.anchor = cursor;
        self.vim.column = None;
        self.surface.mouse_selecting = true;
        self.surface.mouse_anchor = if self.diff_side().is_some() {
            offset
        } else {
            cursor
        };
        self.sync_selections(cx);
        self.schedule_lsp_cursor(window, cx);
        window.invalidate_character_coordinates();
        cx.stop_propagation();
        cx.notify();
    }

    pub(crate) fn handle_surface_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        hovered: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(drag) = self.surface.scrollbar_drag {
            match drag.axis {
                ScrollbarDragAxis::Vertical => {
                    if let (Some(track), Some(thumb)) =
                        (self.surface.v_track_bounds, self.surface.v_thumb_bounds)
                    {
                        let max_y = self.surface.max_scroll_y(self.surface.text_bounds.size.height);
                        let travel = (track.size.height - thumb.size.height).max(px(1.));
                        let pos = (event.position.y - track.top() - drag.grab_offset)
                            .clamp(px(0.), travel);
                        self.surface.scroll.y = -(max_y * (f32::from(pos) / f32::from(travel)));
                        self.surface.clamp_scroll(self.surface.text_bounds.size);
                        cx.notify();
                    }
                }
                ScrollbarDragAxis::Horizontal => {
                    if let (Some(track), Some(thumb)) =
                        (self.surface.h_track_bounds, self.surface.h_thumb_bounds)
                    {
                        let max_x = self.surface.max_scroll_x(self.surface.text_bounds.size.width);
                        let travel = (track.size.width - thumb.size.width).max(px(1.));
                        let pos = (event.position.x - track.left() - drag.grab_offset)
                            .clamp(px(0.), travel);
                        self.surface.scroll.x = -(max_x * (f32::from(pos) / f32::from(travel)));
                        self.surface.clamp_scroll(self.surface.text_bounds.size);
                        cx.notify();
                    }
                }
            }
            return;
        }

        if self.surface.mouse_selecting {
            let offset = self.point_to_offset(event.position, cx);
            if self.diff_side().is_some() {
                // A mouse drag selects the half-open interval between two caret
                // positions. Vim Visual mode uses inclusive grapheme endpoints.
                let anchor = self.surface.mouse_anchor;
                if offset == anchor {
                    if self.vim.mode.is_visual() {
                        self.set_mode(Mode::Normal, cx);
                        self.vim.cursor = normal_cursor(&self.buffer.read(cx).text, offset);
                        self.sync_selections(cx);
                    }
                    return;
                }
                if self.vim.mode.is_insert() {
                    self.finish_insert(window, cx);
                }
                if self.vim.mode != Mode::Visual {
                    self.set_mode(Mode::Visual, cx);
                }
                let text = &self.buffer.read(cx).text;
                (self.vim.anchor, self.vim.cursor) = if offset > anchor {
                    (anchor, prev(text, offset))
                } else {
                    (prev(text, anchor), offset)
                };
                self.sync_selections(cx);
                cx.notify();
                return;
            }
            let cursor = if self.vim.mode.is_insert() {
                offset
            } else {
                normal_cursor(&self.buffer.read(cx).text, offset)
            };
            if cursor != self.surface.mouse_anchor {
                if self.vim.mode == Mode::Normal {
                    self.set_mode(Mode::Visual, cx);
                }
                self.vim.anchor = self.surface.mouse_anchor;
                self.vim.cursor = cursor;
                self.sync_selections(cx);
                cx.notify();
            } else if self.vim.mode.is_visual() {
                self.vim.cursor = cursor;
                self.sync_selections(cx);
                cx.notify();
            }
            return;
        }

        if !hovered || !self.surface.text_bounds.contains(&event.position) {
            self.surface.hover_task = None;
            self.surface.hover_offset = None;
            self.dismiss_hover_popup(cx);
            return;
        }

        let offset = self.point_to_offset(event.position, cx);
        if self.surface.hover_offset == Some(offset) {
            return;
        }
        self.surface.hover_offset = Some(offset);
        self.surface.hover_position = Some(event.position);
        self.dismiss_hover_popup(cx);

        let pos = event.position;
        self.surface.hover_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(300))
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.surface.hover_offset == Some(offset) {
                    this.request_mouse_hover(offset, pos, window, cx);
                }
            });
        }));
    }

    pub(crate) fn handle_surface_mouse_up(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.surface.mouse_selecting || self.surface.scrollbar_drag.is_some() {
            self.surface.mouse_selecting = false;
            self.surface.scrollbar_drag = None;
            cx.notify();
        }
    }
}
