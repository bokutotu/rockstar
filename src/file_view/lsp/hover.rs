use super::super::{documentation::hover_markdown, *};
use gpui_kit::{Pixels, Point};
use lsp_types::Hover;

pub(super) struct HoverTooltip {
    position: Point<Pixels>,
    text: String,
}

impl FileView {
    pub(in crate::file_view) fn dismiss_hover_popup(&mut self, cx: &mut Context<Self>) {
        self.lsp_ui.hover_task = None;
        if self.lsp_ui.hover_tooltip.take().is_some() {
            cx.notify();
        }
    }

    pub(in crate::file_view) fn request_mouse_hover(
        &mut self,
        offset: usize,
        pos: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // First show any diagnostic covering the hovered offset immediately.
        let diag_idx = self
            .surface
            .diagnostics
            .partition_point(|d| d.range.end <= offset);
        let mut messages: Vec<String> = Vec::new();
        for diag in &self.surface.diagnostics[diag_idx..] {
            if diag.range.start > offset {
                break;
            }
            if diag.range.start <= offset && offset < diag.range.end {
                messages.push(diag.message.clone());
            }
        }
        if !messages.is_empty() {
            self.lsp_ui.hover_tooltip = Some(HoverTooltip {
                position: pos,
                text: messages.join("\n"),
            });
            cx.notify();
            return;
        }

        let Some(doc) = self.buffer.read(cx).lsp.clone() else {
            return;
        };
        if !doc.read(cx).session.supports("hoverProvider") {
            return;
        }
        let Ok(snap) = doc.read(cx).snapshot(cx) else {
            return;
        };
        let Ok(response) = doc.update(cx, |doc, cx| {
            doc.request_at("textDocument/hover", &snap, offset, cx)
        }) else {
            return;
        };
        self.lsp_ui.hover_task = Some(cx.spawn_in(window, async move |this, cx| {
            let Ok(value) = response.recv().await else {
                return;
            };
            let Ok(Some(hover)) = serde_json::from_value::<Option<Hover>>(value) else {
                return;
            };
            let Some(markdown) = hover_markdown(&hover.contents) else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.surface.hover_offset == Some(offset) && doc.read(cx).is_current(&snap, cx) {
                    this.lsp_ui.hover_tooltip = Some(HoverTooltip {
                        position: pos,
                        text: markdown,
                    });
                    cx.notify();
                }
            });
        }));
    }

    pub(in crate::file_view) fn render_hover_popup(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let tooltip = self.lsp_ui.hover_tooltip.as_ref()?;
        let area = self.surface.surface_bounds;
        let top = (tooltip.position.y - area.top() + self.surface.line_height)
            .clamp(px(0.), (area.size.height - px(48.)).max(px(0.)));
        let left = (tooltip.position.x - area.left())
            .clamp(px(0.), (area.size.width - px(320.)).max(px(0.)));
        Some(
            div()
                .id("lsp-hover-tooltip")
                .absolute()
                .top(top)
                .left(left)
                .max_w(px(420.))
                .max_h(px(180.))
                .overflow_hidden()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().popover)
                .text_color(cx.theme().popover_foreground)
                .px_2()
                .py_1()
                .child(tooltip.text.clone())
                .into_any_element(),
        )
    }
}
