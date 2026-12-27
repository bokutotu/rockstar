use super::super::{
    surface::highlight::{CodeLensItem, DiagnosticSpan, InlineHint},
    *,
};
use gpui_kit::component::highlighter::DiagnosticSeverity;
use lsp_types::{DocumentHighlight, InlayHintLabel};

impl FileView {
    pub(super) fn show_lsp_annotations(&mut self, cx: &mut Context<Self>) {
        if self.lsp_ui.annotation_tasks.is_some() || self.diff_side().is_some() {
            return;
        }
        let Some(doc) = self.buffer.read(cx).lsp.clone() else {
            return;
        };
        self.lsp_ui.annotation_tasks = Some(doc.update(cx, |doc, cx| doc.request_annotations(cx)));
        // Reuse results for the current version while fresh requests are pending.
        self.sync_lsp_annotations(cx);
        cx.notify();
    }

    pub(in crate::file_view) fn hide_lsp_annotations(&mut self, cx: &mut Context<Self>) {
        if self.lsp_ui.annotation_tasks.take().is_none() {
            return;
        }
        self.lsp_ui.lens_snapshot = None;
        self.lsp_ui.lenses.clear();
        let buffer = self.buffer.read(cx);
        self.surface.set_lsp_annotations(
            buffer.line_count(),
            buffer.line_of(self.vim.cursor),
            Vec::new(),
            Vec::new(),
        );
        cx.notify();
    }

    pub(in crate::file_view) fn sync_lsp(&mut self, cx: &mut Context<Self>) {
        // Server positions refer to committed text, not the temporary IME preedit.
        if self.surface.is_composing() {
            return;
        }
        let Some(doc) = self.buffer.read(cx).lsp.clone() else {
            return;
        };
        let doc = doc.read(cx);
        let Ok(snap) = doc.snapshot(cx) else {
            return;
        };
        let encoding = doc.session.encoding();
        if self.lsp_ui.cursor_task.is_none() && doc.session.supports("documentHighlightProvider") {
            self.lsp_ui.cursor_stamp = None;
        }
        let analysis = &doc.analysis;
        let starts = &snap.line_starts;
        let mut diagnostics = Vec::new();
        if analysis.diagnostics.version == snap.version {
            for diagnostic in &analysis.diagnostics.value {
                if let Ok(range) = encoding.range_with_starts(&snap.text, starts, diagnostic.range)
                    && !range.is_empty()
                {
                    let severity = match diagnostic.severity {
                        Some(lsp_types::DiagnosticSeverity::ERROR) | None => {
                            DiagnosticSeverity::Error
                        }
                        Some(lsp_types::DiagnosticSeverity::WARNING) => DiagnosticSeverity::Warning,
                        Some(lsp_types::DiagnosticSeverity::INFORMATION) => {
                            DiagnosticSeverity::Info
                        }
                        Some(_) => DiagnosticSeverity::Hint,
                    };
                    diagnostics.push(DiagnosticSpan {
                        range,
                        severity,
                        message: diagnostic.message.clone(),
                    });
                }
            }
        }
        self.surface.set_diagnostics(diagnostics);
        if self.lsp_ui.annotation_tasks.is_some() {
            self.sync_lsp_annotations(cx);
        }
        cx.notify();
    }

    fn sync_lsp_annotations(&mut self, cx: &App) {
        let buffer = self.buffer.read(cx);
        let Some(doc) = &buffer.lsp else {
            return;
        };
        let doc = doc.read(cx);
        let Ok(snap) = doc.snapshot(cx) else {
            return;
        };
        let encoding = doc.session.encoding();
        let starts = &snap.line_starts;
        let analysis = &doc.analysis;
        let mut inline_hints = Vec::new();
        if analysis.inlay_hints.version == snap.version {
            for hint in &analysis.inlay_hints.value {
                let Ok(offset) = encoding.offset_with_starts(&snap.text, starts, hint.position)
                else {
                    continue;
                };
                let label = match &hint.label {
                    InlayHintLabel::String(label) => label.clone(),
                    InlayHintLabel::LabelParts(parts) => {
                        parts.iter().map(|p| p.value.as_str()).collect()
                    }
                };
                let label = format!(
                    "{}{}{}",
                    if hint.padding_left == Some(true) {
                        " "
                    } else {
                        ""
                    },
                    label,
                    if hint.padding_right == Some(true) {
                        " "
                    } else {
                        ""
                    }
                )
                .replace(['\n', '\r'], " ");
                inline_hints.push(InlineHint {
                    offset,
                    label: label.into(),
                });
            }
        }
        self.lsp_ui.lenses.clear();
        let mut code_lenses = Vec::new();
        if analysis.code_lenses.version == snap.version {
            for lens in &analysis.code_lenses.value {
                let Some(command) = &lens.command else {
                    continue;
                };
                let Ok(offset) = encoding.offset_with_starts(&snap.text, starts, lens.range.start)
                else {
                    continue;
                };
                let id = self.lsp_ui.lenses.len();
                self.lsp_ui.lenses.push(lens.clone());
                code_lenses.push(CodeLensItem {
                    line: buffer.line_of(offset),
                    offset,
                    label: command.title.replace(['\n', '\r'], " ").into(),
                    action: id,
                });
            }
        }
        self.lsp_ui.lens_snapshot = Some(snap);
        self.surface.set_lsp_annotations(
            buffer.line_count(),
            buffer.line_of(self.vim.cursor),
            inline_hints,
            code_lenses,
        );
    }

    pub(in crate::file_view) fn schedule_lsp_cursor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let composing = self.surface.is_composing();
        let was_composing = std::mem::replace(&mut self.lsp_ui.composing, composing);
        if composing {
            self.lsp_ui.cursor_task = None;
            return;
        }
        if was_composing {
            self.sync_lsp(cx);
            self.lsp_ui.cursor_stamp = None;
        }
        let Some(doc) = self.buffer.read(cx).lsp.clone() else {
            return;
        };
        let Ok(snap) = doc.read(cx).snapshot(cx) else {
            return;
        };
        let pos = self.vim.cursor;
        let stamp = (snap.version, pos);
        if self
            .lsp_ui
            .documentation
            .as_ref()
            .is_some_and(|panel| panel.version != snap.version || panel.position != pos)
        {
            self.close_documentation(window, cx);
        }
        if self
            .lsp_ui
            .cursor_stamp
            .is_some_and(|previous| previous != stamp)
            && self.lsp_ui.popup.is_none()
        {
            self.cancel_lsp_request();
        }
        if self.lsp_ui.cursor_stamp == Some(stamp) {
            return;
        }
        self.lsp_ui.cursor_stamp = Some(stamp);
        self.lsp_ui.cursor_task = None;
        if !self.surface.document_highlights.is_empty() {
            self.surface.document_highlights.clear();
            cx.notify();
        }
        if self
            .lsp_ui
            .popup
            .as_ref()
            .is_some_and(|p| p.snap.version != snap.version)
        {
            self.close_lsp_popup(window, cx);
        }
        if !doc.read(cx).session.supports("documentHighlightProvider") {
            return;
        }
        self.lsp_ui.cursor_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let Ok(response) = doc.update(cx, |doc, cx| {
                doc.request_at("textDocument/documentHighlight", &snap, pos, cx)
            }) else {
                return;
            };
            let Ok(value) = response.recv().await else {
                return;
            };
            let Ok(highlights) = serde_json::from_value::<Option<Vec<DocumentHighlight>>>(value)
            else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.lsp_ui.cursor_stamp != Some(stamp) || !doc.read(cx).is_current(&snap, cx) {
                    return;
                }
                let encoding = doc.read(cx).session.encoding();
                let mut ranges: Vec<Range<usize>> = highlights
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|h| encoding.range(&snap.text, h.range).ok())
                    .filter(|r| !r.is_empty())
                    .collect();
                ranges.sort_unstable_by_key(|r| (r.start, r.end));
                this.surface.document_highlights = ranges;
                cx.notify();
            });
        }));
    }
}
