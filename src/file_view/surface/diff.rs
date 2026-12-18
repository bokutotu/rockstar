//! Diff decorations share the editor's exact row geometry and clipping. Only
//! the gutter is interactive here; the source surface owns all text input.
use crate::{
    diff::{DiffSide, RowKind},
    file_view::{CommentLine, FileView},
};
use gpui_kit::{
    AnyElement, App, Bounds, ContentMask, Entity, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Pixels, StatefulInteractiveElement as _, Styled as _, Window,
    base::TestSupportExt as _, component::ActiveTheme as _, div, fill, point,
    prelude::FluentBuilder as _, px, rgb, size,
};
use std::ops::Range;

#[derive(Default)]
pub(super) struct DiffOverlay {
    backgrounds: Vec<(Bounds<Pixels>, Hsla)>,
    buttons: Vec<(Pixels, AnyElement)>,
}

impl DiffOverlay {
    pub(super) fn prepare(
        editor: &Entity<FileView>,
        view: &FileView,
        rows: Range<usize>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let mut overlay = Self::default();
        let surface = &view.surface;
        let Some(diff) = &surface.projection.diff else {
            return overlay;
        };
        let buffer = view.buffer.read(cx);
        let added = diff.side != DiffSide::Before;
        let id = if added {
            "diff-new-line"
        } else {
            "diff-old-line"
        };
        let sign = if added { "+" } else { "−" };
        let changed: Hsla = rgb(if added { 0x238636 } else { 0xcf3636 })
            .opacity(0.14)
            .into();
        let gutter = surface.gutter_bounds;
        let height = surface.line_height;
        let width = surface.surface_bounds.size.width;
        let origin = gutter.top() + surface.scroll.y;
        for row in rows {
            let y = origin + height * row as f32;
            let kind = diff.kind(row);
            if kind != RowKind::Context {
                let color = if kind == RowKind::Gap {
                    cx.theme().muted
                } else {
                    changed
                };
                let top = y.max(gutter.top());
                let bottom = (y + height).min(gutter.bottom());
                if bottom > top {
                    overlay.backgrounds.push((
                        Bounds::new(point(gutter.left(), top), size(width, bottom - top)),
                        color,
                    ));
                }
            }
            let line = diff.line(row);
            let gap = kind == RowKind::Gap;
            if !gap && buffer.line_start(line) >= buffer.text.len() {
                continue;
            }
            let editor = editor.downgrade();
            let prefix = if kind == RowKind::Changed { sign } else { "" };
            let text = if gap { "" } else { buffer.line_str(line) };
            let button = div()
                .id((id, row))
                .aria_value(text.to_owned())
                .test_support()
                .w(gutter.size.width)
                .h(height)
                .line_height(height)
                .pr(px(8.))
                .text_right()
                .text_color(cx.theme().muted_foreground)
                .when(!gap, |button| {
                    button
                        .cursor_pointer()
                        .child(format!("{prefix}{}", line + 1))
                        .on_click(move |_, _, cx| {
                            let _ = editor.update(cx, |_, cx| cx.emit(CommentLine(line)));
                        })
                });
            overlay.buttons.push((y, button.into_any_element()));
        }
        window.with_content_mask(Some(ContentMask { bounds: gutter }), |window| {
            for (y, button) in &mut overlay.buttons {
                button.prepaint_as_root(
                    point(gutter.left(), *y),
                    size(gutter.size.width, height).into(),
                    window,
                    cx,
                );
            }
        });
        overlay
    }

    pub(super) fn paint(&mut self, gutter: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        for (bounds, color) in &self.backgrounds {
            window.paint_quad(fill(*bounds, *color));
        }
        window.with_content_mask(Some(ContentMask { bounds: gutter }), |window| {
            for (_, button) in &mut self.buttons {
                button.paint(window, cx);
            }
        });
    }
}
