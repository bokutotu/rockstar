use super::super::{
    surface::highlight::{CodeLensItem, DiagnosticSpan, InlineHint, SemanticSpan},
    *,
};
use crate::lsp::language::Encoding;
use gpui_kit::{SharedString, component::highlighter::DiagnosticSeverity};
use lsp_types::{DocumentHighlight, InlayHintLabel, SemanticTokens, SemanticTokensLegend};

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
        let semantic_tokens = if analysis.semantic_tokens.version == snap.version
            && let Some(tokens) = analysis.semantic_tokens.value.as_ref()
        {
            let mut legend: SemanticTokensLegend = serde_json::from_value(
                doc.session.capabilities()["semanticTokensProvider"]["legend"].clone(),
            )
            .unwrap_or_default();
            legend.token_types = legend
                .token_types
                .into_iter()
                .map(|name| match name.as_str() {
                    "parameter" => "variable.parameter".into(),
                    "typeParameter" => "type".into(),
                    "enumMember" => "constant".into(),
                    "method" => "function.method".into(),
                    "decorator" => "attribute".into(),
                    _ => name,
                })
                .collect();
            decode_semantic_spans(tokens, &legend, &snap.text, starts, encoding).unwrap_or_default()
        } else {
            Vec::new()
        };
        self.surface
            .set_lsp_highlights(diagnostics, semantic_tokens);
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

fn advance_line_col(
    line_str: &str,
    line_is_ascii: bool,
    encoding: Encoding,
    mut byte_pos: usize,
    mut units: usize,
    target: usize,
) -> Option<usize> {
    if line_is_ascii {
        return (target <= line_str.len()).then_some(target);
    }
    if target < units {
        byte_pos = 0;
        units = 0;
    }
    for (rel, c) in line_str[byte_pos..].char_indices() {
        if units == target {
            return Some(byte_pos + rel);
        }
        if units > target {
            return None;
        }
        units += encoding.width(c);
    }
    (units == target).then_some(line_str.len())
}

fn decode_semantic_spans(
    tokens: &SemanticTokens,
    legend: &SemanticTokensLegend,
    text: &str,
    line_starts: &[usize],
    encoding: Encoding,
) -> anyhow::Result<Vec<SemanticSpan>> {
    let names: Vec<SharedString> = legend
        .token_types
        .iter()
        .map(|t| SharedString::from(t.as_str().to_owned()))
        .collect();
    let mut out = Vec::with_capacity(tokens.data.len());
    let (mut line, mut col) = (0u32, 0u32);
    // Track the running (byte_offset, unit_col) and ASCII flag per line so
    // decoding stays strictly O(line_len) across all tokens on a line.
    let mut cursor_line = usize::MAX;
    let mut cursor_line_start = 0usize;
    let mut cursor_line_str = "";
    let mut cursor_line_ascii = true;
    let mut cursor_byte = 0usize;
    let mut cursor_units = 0usize;
    for t in &tokens.data {
        line = line
            .checked_add(t.delta_line)
            .ok_or_else(|| anyhow::anyhow!("Invalid semantic token"))?;
        col = if t.delta_line == 0 {
            col.checked_add(t.delta_start)
                .ok_or_else(|| anyhow::anyhow!("Invalid semantic token"))?
        } else {
            t.delta_start
        };
        let line_idx = line as usize;
        if line_idx != cursor_line {
            cursor_line = line_idx;
            cursor_byte = 0;
            cursor_units = 0;
            if let Some(&ls) = line_starts.get(line_idx) {
                let le = line_starts
                    .get(line_idx + 1)
                    .map_or(text.len(), |&next_s| next_s.saturating_sub(1));
                cursor_line_start = ls;
                cursor_line_str = text[ls..le.max(ls)].trim_end_matches('\r');
                cursor_line_ascii = cursor_line_str.is_ascii();
            } else {
                cursor_line_start = 0;
                cursor_line_str = "";
                cursor_line_ascii = true;
            }
        }
        let Some(name) = names.get(t.token_type as usize) else {
            continue;
        };
        if line_starts.get(line_idx).is_none() {
            continue;
        }
        let start_col = col as usize;
        let Some(s) = advance_line_col(
            cursor_line_str,
            cursor_line_ascii,
            encoding,
            cursor_byte,
            cursor_units,
            start_col,
        ) else {
            continue;
        };
        // Advance the running cursor to this token's start (independent of end).
        cursor_byte = s;
        cursor_units = start_col;
        let end_col = start_col.saturating_add(t.length as usize);
        let Some(e) = advance_line_col(
            cursor_line_str,
            cursor_line_ascii,
            encoding,
            s,
            start_col,
            end_col,
        ) else {
            continue;
        };
        if s < e {
            out.push(SemanticSpan {
                range: (cursor_line_start + s)..(cursor_line_start + e),
                name: name.clone(),
            });
        }
    }
    Ok(out)
}
