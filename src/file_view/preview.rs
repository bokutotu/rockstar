use super::*;
use crate::markdown::MarkdownContent;
use gpui_kit::{ScrollHandle, component::button::Button};

pub(super) struct MarkdownPreview {
    pub content: MarkdownContent,
    pub scroll: ScrollHandle,
    pub active: bool,
}

impl FileView {
    pub(crate) fn toggle_markdown(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        anyhow::ensure!(
            language_settings(&self.buffer.read(cx).path).0 == "markdown",
            "Select a Markdown file first"
        );
        if self.vim.mode.is_insert() {
            self.finish_insert(window, cx);
        }
        if self.search_open {
            self.end_search(false, window, cx);
        }
        self.close_lsp_popup(window, cx);
        if let Some(panel) = self.lsp_ui.documentation.take() {
            panel.content.shutdown(cx);
        }
        self.search_open = false;
        self.set_mode(Mode::Normal, cx);
        if let Some(preview) = &mut self.preview {
            preview.active = !preview.active;
            preview.content.set_visible(preview.active, cx);
        } else {
            let buffer = self.buffer.read(cx);
            let text = buffer.text.clone();
            let base = buffer.path.parent().unwrap().to_path_buf();
            self.preview = Some(MarkdownPreview {
                content: MarkdownContent::new(&text, &base, cx),
                scroll: ScrollHandle::new(),
                active: true,
            });
        }
        self.focus(window, cx);
        cx.notify();
        Ok(())
    }

    pub(crate) fn preview_active(&self) -> bool {
        self.preview.as_ref().is_some_and(|preview| preview.active)
    }

    pub(crate) fn scroll_preview_to_edge(&self, bottom: bool, cx: &mut Context<Self>) {
        let Some(preview) = self.preview.as_ref().filter(|preview| preview.active) else {
            return;
        };
        let mut offset = preview.scroll.offset();
        offset.y = if bottom {
            -preview.scroll.max_offset().y
        } else {
            px(0.)
        };
        preview.scroll.set_offset(offset);
        cx.notify();
    }

    pub(super) fn preview_key(
        &mut self,
        key: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::keymap::{Key, ScrollNav, ScrollOpts};

        let parsed = Key::from_keystroke(key);
        if parsed.alt || parsed.platform {
            return false;
        }
        if parsed.is_vim_cancel() || parsed.plain_char() == Some('i') {
            let enter_insert = parsed.plain_char() == Some('i');
            let _ = self.toggle_markdown(window, cx);
            if enter_insert {
                self.begin_insert("i", 1, window, cx);
            }
            return true;
        }
        let Some(preview) = self.preview.as_ref() else {
            return false;
        };
        let Some(nav) = ScrollNav::from_keystroke(
            key,
            ScrollOpts {
                jk: true,
                arrows: true,
                ctrl_udbf: true,
                pages: true,
                home_end: true,
                shift_g: true,
            },
        ) else {
            return false;
        };
        let height = preview.scroll.bounds().size.height.max(px(24.));
        let mut offset = preview.scroll.offset();
        match nav {
            ScrollNav::LineDown => offset.y -= px(24.),
            ScrollNav::LineUp => offset.y += px(24.),
            ScrollNav::PageUp => offset.y += height * 0.9,
            ScrollNav::PageDown => offset.y -= height * 0.9,
            ScrollNav::HalfUp => offset.y += height * 0.5,
            ScrollNav::HalfDown => offset.y -= height * 0.5,
            ScrollNav::Top => {
                self.scroll_preview_to_edge(false, cx);
                return true;
            }
            ScrollNav::Bottom => {
                self.scroll_preview_to_edge(true, cx);
                return true;
            }
        }
        offset.y = offset.y.clamp(-preview.scroll.max_offset().y, px(0.));
        preview.scroll.set_offset(offset);
        cx.notify();
        true
    }

    pub(super) fn render_preview(&self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let preview = self.preview.as_ref().unwrap();
        let buffer = self.buffer.read(cx);
        div()
            .id("markdown-preview")
            .role(Role::Group)
            .aria_label(format!("Markdown preview {}", buffer.path.display()))
            .size_full()
            .flex()
            .flex_col()
            .min_w_0()
            .min_h_0()
            .child(
                div()
                    .px_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .bg(cx.theme().muted)
                    .child(div().flex_1().child(if buffer.dirty() {
                        "Markdown preview · unsaved changes"
                    } else {
                        "Markdown preview"
                    }))
                    .child(
                        Button::new("markdown-source")
                            .label("Source (Esc)")
                            .on_click(cx.listener(|this, _, window, cx| {
                                let _ = this.toggle_markdown(window, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .id("markdown-preview-content")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&preview.scroll)
                    .p_6()
                    .child(preview.content.view(Some(self.link_handler(cx))))
                    .test_support(),
            )
            .child(
                div().px_2().py_1().flex_shrink_0().text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("gg/G start/end · Ctrl+U/D half page · Ctrl+B/F page · j/k scroll · Esc source"),
            )
            .into_any_element()
    }
}
