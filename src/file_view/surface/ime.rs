//! Native IME / text-input integration directly on FileView.
use std::ops::Range;

use gpui_kit::{
    Bounds, ClipboardItem, Context, EntityInputHandler, Pixels, Point, UTF16Selection, Window,
};

use crate::file_view::FileView;

impl EntityInputHandler for FileView {
    fn accepts_text_input(&self, _: &mut Window, _: &mut Context<Self>) -> bool {
        self.vim.mode.is_insert()
            && !self.search_open
            && !self.preview_active()
            && !self.lsp_ui.has_popup()
            && self.lsp_ui.documentation.is_none()
    }

    fn text_for_range(
        &mut self,
        range: Range<usize>,
        actual: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let chars = self.surface.preedit.encode_utf16().collect::<Vec<_>>();
        let range = range.start.min(chars.len())..range.end.min(chars.len());
        *actual = Some(range.clone());
        Some(String::from_utf16_lossy(&chars[range]))
    }

    fn selected_text_range(
        &mut self,
        _: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        self.accepts_text_input(window, cx)
            .then(|| UTF16Selection {
                range: self.surface.preedit_selection.clone(),
                reversed: false,
            })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        (!self.surface.preedit.is_empty())
            .then(|| 0..self.surface.preedit.encode_utf16().count())
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.surface.preedit.is_empty() && self.surface.preedit_selection == (0..0) {
            return;
        }
        self.surface.preedit.clear();
        self.surface.preedit_selection = 0..0;
        window.notify_text_input_changed(&self.focus);
        self.sync_lsp(cx);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.accepts_text_input(window, cx) {
            return;
        }
        let was_composing = !self.surface.preedit.is_empty();
        self.surface.preedit.clear();
        self.surface.preedit_selection = 0..0;
        if was_composing {
            window.notify_text_input_changed(&self.focus);
        }
        if text.is_empty() {
            cx.notify();
            return;
        }
        self.record_committed_text(text, cx);
        self.type_text(text, window, cx);
        self.maybe_trigger_completion(text, window, cx);
    }

    fn paste(&mut self, item: ClipboardItem, window: &mut Window, cx: &mut Context<Self>) {
        if !self.accepts_text_input(window, cx) {
            return;
        }
        if let Some(text) = item.text() {
            let text = text.replace("\r\n", "\n");
            self.record_committed_text(&text, cx);
            self.type_text(&text, window, cx);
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
        if !self.accepts_text_input(window, cx) {
            return;
        }
        self.surface.preedit = text.to_owned();
        let len = text.encode_utf16().count();
        self.surface.preedit_selection = selected.unwrap_or(len..len);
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
        self.surface.cursor_bounds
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
        Some(self.surface.preedit.encode_utf16().count())
    }
}
