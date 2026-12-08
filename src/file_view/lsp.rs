use super::documentation::{DocumentationPanel, hover_markdown};
use super::{
    surface::highlight::{CodeLensItem, DiagnosticSpan, InlineHint, SemanticSpan},
    *,
};
use crate::lsp::{
    DocumentSnapshot, ServerState,
    language::{self, Encoding},
};
use gpui_kit::{
    EventEmitter, MouseButton, Pixels, Point, SharedString,
    component::{button::Button, highlighter::DiagnosticSeverity},
};
use lsp_types::{
    CallHierarchyIncomingCall, CallHierarchyItem, CallHierarchyOutgoingCall, CodeLens,
    CompletionItem, CompletionResponse, CompletionTextEdit, DocumentHighlight, Hover,
    InlayHintLabel, Location, LocationLink, Position, SemanticTokens, SemanticTokensLegend,
    TextEdit as LspTextEdit, Uri,
};
use serde_json::{Value, json};

#[derive(Clone)]
pub(crate) struct Navigate {
    pub uri: Uri,
    pub position: Position,
    pub encoding: Encoding,
}
impl EventEmitter<Navigate> for FileView {}

struct CompletionMenu {
    snap: DocumentSnapshot,
    encoding: Encoding,
    cursor: usize,
    items: Vec<CompletionItem>,
    selected: usize,
}

struct HoverTooltip {
    position: Point<Pixels>,
    text: String,
}

pub(super) struct LspViewState {
    pub(super) focus: FocusHandle,
    pub(super) documentation: Option<DocumentationPanel>,
    cursor_stamp: Option<(i32, usize)>,
    composing: bool,
    cursor_task: Option<Task<()>>,
    task: Option<Task<()>>,
    completion_task: Option<Task<()>>,
    completion: Option<CompletionMenu>,
    hover_task: Option<Task<()>>,
    hover_tooltip: Option<HoverTooltip>,
    call_tasks: Vec<Task<()>>,
    popup: Option<Popup>,
    generation: u64,
    completion_generation: u64,
    tag_origin: Option<BufferLocation>,
    lens_snapshot: Option<DocumentSnapshot>,
    lenses: Vec<CodeLens>,
}
impl LspViewState {
    pub(super) fn new(cx: &mut Context<FileView>) -> Self {
        Self {
            focus: cx.focus_handle(),
            documentation: None,
            cursor_stamp: None,
            composing: false,
            cursor_task: None,
            task: None,
            completion_task: None,
            completion: None,
            hover_task: None,
            hover_tooltip: None,
            call_tasks: Vec::new(),
            popup: None,
            generation: 0,
            completion_generation: 0,
            tag_origin: None,
            lens_snapshot: None,
            lenses: Vec::new(),
        }
    }
    pub(super) fn has_popup(&self) -> bool {
        self.popup.is_some()
    }
}
#[derive(Clone, Copy, PartialEq)]
enum Direction {
    Incoming,
    Outgoing,
}
impl Direction {
    fn method(self) -> &'static str {
        match self {
            Self::Incoming => "callHierarchy/incomingCalls",
            Self::Outgoing => "callHierarchy/outgoingCalls",
        }
    }
}
struct CallNode {
    item: CallHierarchyItem,
    sites: Vec<Location>,
    children: Option<Vec<CallNode>>,
    expanded: bool,
    loading: bool,
}
impl CallNode {
    fn new(item: CallHierarchyItem, sites: Vec<Location>) -> Self {
        Self {
            item,
            sites,
            children: None,
            expanded: false,
            loading: false,
        }
    }
}
struct Popup {
    snap: DocumentSnapshot,
    encoding: Encoding,
    title: String,
    message: String,
    selected: usize,
    content: Content,
}
enum Content {
    Locations(Vec<Location>),
    Calls {
        direction: Direction,
        roots: Vec<CallNode>,
    },
}
#[derive(Clone)]
struct Row {
    label: String,
    location: Location,
    path: Vec<usize>,
    depth: usize,
    expanded: bool,
    loading: bool,
}
fn rows(content: &Content) -> Vec<Row> {
    fn visit(nodes: &[CallNode], prefix: &[usize], out: &mut Vec<Row>) {
        for (i, node) in nodes.iter().enumerate() {
            let mut path = prefix.to_vec();
            path.push(i);
            let label = format!(
                "{}{}",
                node.item.name,
                if node.sites.is_empty() {
                    String::new()
                } else {
                    format!(" · {} call site(s)", node.sites.len())
                }
            );
            out.push(Row {
                label,
                location: Location::new(node.item.uri.clone(), node.item.selection_range),
                path: path.clone(),
                depth: prefix.len(),
                expanded: node.expanded,
                loading: node.loading,
            });
            if node.expanded
                && let Some(children) = &node.children
            {
                visit(children, &path, out);
            }
        }
    }
    match content {
        Content::Locations(locations) => locations
            .iter()
            .map(|location| Row {
                label: format!(
                    "{}:{}:{}",
                    language::path(&location.uri)
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|_| location.uri.to_string()),
                    location.range.start.line + 1,
                    location.range.start.character + 1
                ),
                location: location.clone(),
                path: Vec::new(),
                depth: 0,
                expanded: false,
                loading: false,
            })
            .collect(),
        Content::Calls { roots, .. } => {
            let mut out = Vec::new();
            visit(roots, &[], &mut out);
            out
        }
    }
}
fn node_mut<'a>(nodes: &'a mut [CallNode], path: &[usize]) -> Option<&'a mut CallNode> {
    let (&index, rest) = path.split_first()?;
    let node = nodes.get_mut(index)?;
    if rest.is_empty() {
        Some(node)
    } else {
        node_mut(node.children.as_mut()?, rest)
    }
}

impl FileView {
    pub(super) fn focus_lsp_popup(&self, window: &mut Window, cx: &mut App) -> bool {
        if let Some(panel) = &self.lsp_ui.documentation {
            cx.set_global(Mode::LspPopup);
            panel.content.focus_handle(cx).focus(window, cx);
            return true;
        }
        if self.lsp_ui.popup.is_none() {
            return false;
        }
        cx.set_global(Mode::LspPopup);
        self.lsp_ui.focus.focus(window, cx);
        true
    }
    pub(super) fn cancel_lsp_request(&mut self) {
        self.lsp_ui.generation += 1;
        self.lsp_ui.task = None;
        self.lsp_ui.tag_origin = None;
    }
    pub(super) fn dismiss_completion(&mut self, cx: &mut Context<Self>) {
        self.lsp_ui.completion_generation += 1;
        self.lsp_ui.completion_task = None;
        if self.lsp_ui.completion.take().is_some() {
            cx.notify();
        }
    }
    pub(super) fn dismiss_hover_popup(&mut self, cx: &mut Context<Self>) {
        self.lsp_ui.hover_task = None;
        if self.lsp_ui.hover_tooltip.take().is_some() {
            cx.notify();
        }
    }
    pub(super) fn init_lsp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(doc) = self.buffer.read(cx).lsp.clone() else {
            return;
        };
        cx.on_focus_out(&self.lsp_ui.focus, window, |this, _, window, cx| {
            if this.lsp_ui.documentation.is_some() {
                this.close_documentation(window, cx);
            }
        })
        .detach();
        cx.observe_in(&doc, window, |this, _, window, cx| {
            this.sync_lsp(cx);
            this.schedule_lsp_cursor(window, cx);
        })
        .detach();
        self.sync_lsp(cx);
    }
    pub(super) fn lsp_status(&self, cx: &App) -> String {
        let Some(doc) = &self.buffer.read(cx).lsp else {
            return String::new();
        };
        let doc = doc.read(cx);
        let label = match doc.session.state() {
            ServerState::Starting => "starting",
            ServerState::Ready { .. } => "ready",
            ServerState::Failed(_) => "error",
            ServerState::Stopped => "stopped",
        };
        format!(" · {}: {label}", doc.session.kind.command().0)
    }
    pub(super) fn sync_lsp(&mut self, cx: &mut Context<Self>) {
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
            let buffer = self.buffer.read(cx);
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
        self.lsp_ui.lens_snapshot = Some(snap.clone());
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
        let line_count = self.buffer.read(cx).line_count();
        self.surface.set_lsp_overlays(
            line_count,
            diagnostics,
            semantic_tokens,
            inline_hints,
            code_lenses,
        );
        cx.notify();
    }
    pub(super) fn schedule_lsp_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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
    pub(crate) fn suspend(&mut self, cx: &mut Context<Self>) {
        self.cancel_lsp_request();
        self.lsp_ui.cursor_task = None;
        self.lsp_ui.completion_task = None;
        self.lsp_ui.completion = None;
        self.lsp_ui.hover_task = None;
        self.lsp_ui.hover_tooltip = None;
        self.lsp_ui.call_tasks.clear();
        self.lsp_ui.popup = None;
        if let Some(panel) = self.lsp_ui.documentation.take() {
            panel.content.shutdown(cx);
        }
        self.vim.pending.clear();
        self.insert = None;
        self.buffer.update(cx, |buffer, _| buffer.end_insert());
        cx.notify();
    }

    pub(crate) fn jump_to(
        &mut self,
        position: Position,
        encoding: Encoding,
        linewise: bool,
        activate: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match encoding.offset(&self.buffer.read(cx).text, position) {
            Ok(offset) => {
                let offset = if linewise {
                    first_nonblank(&self.buffer.read(cx).text, offset)
                } else {
                    normal_cursor(&self.buffer.read(cx).text, offset)
                };
                if let Some(preview) = &mut self.preview
                    && preview.active
                {
                    preview.active = false;
                    preview.content.set_visible(false, cx);
                }
                self.vim.cursor = offset;
                self.vim.mode = Mode::Normal;
                self.vim.pending.clear();
                self.insert = None;
                self.change = None;
                self.buffer.update(cx, |buffer, _| buffer.end_insert());
                self.reveal_folds(offset, false, cx);
                self.select_and_notify_lsp(window, cx);
                if activate {
                    self.set_mode(Mode::Normal, cx);
                    self.focus(window, cx);
                }
            }
            Err(error) => self.vim_error(error, window, cx),
        }
    }
    fn lsp_error(error: impl std::fmt::Display, window: &mut Window, cx: &mut App) {
        window.push_notification(Notification::error(format!("LSP: {error}")), cx);
    }
    pub(super) fn start_lsp_request(
        &mut self,
        method: &'static str,
        capability: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(doc) = self.buffer.read(cx).lsp.clone() else {
            self.vim_error("No language server for this file", window, cx);
            return;
        };
        let session = doc.read(cx).session.clone();
        if !session.supports(capability) {
            self.vim_error(
                match session.state() {
                    ServerState::Failed(e) => e,
                    ServerState::Starting => "Language server is starting".into(),
                    _ => format!("{} does not support {method}", session.kind.command().0),
                },
                window,
                cx,
            );
            return;
        }
        let Ok(snap) = doc.read(cx).snapshot(cx) else {
            return;
        };
        let pos = self.vim.cursor;
        let response = doc.update(cx, |doc, cx| {
            if method == "textDocument/references" {
                let position = doc.session.encoding().position(&snap.text, pos)?;
                doc.request(
                    method,
                    &snap,
                    json!({"position":position,"context":{"includeDeclaration":true}}),
                    cx,
                )
            } else if method == "textDocument/documentSymbol" {
                doc.request(method, &snap, json!({}), cx)
            } else {
                doc.request_at(method, &snap, pos, cx)
            }
        });
        let Ok(response) = response else {
            self.vim_error(response.err().unwrap(), window, cx);
            return;
        };
        self.lsp_ui.generation += 1;
        let generation = self.lsp_ui.generation;
        let encoding = session.encoding();
        self.lsp_ui.tag_origin = (method == "textDocument/definition").then(|| self.location(cx));
        if method == "textDocument/prepareCallHierarchy" {
            self.show_popup(
                Popup {
                    snap: snap.clone(),
                    encoding,
                    title: "Call hierarchy".into(),
                    message: "Loading…".into(),
                    selected: 0,
                    content: Content::Calls {
                        direction: Direction::Incoming,
                        roots: Vec::new(),
                    },
                },
                window,
                cx,
            );
        }
        self.shared.update(cx, |vim, _| {
            if vim.macros.running {
                vim.macros.waiting = true;
            }
        });
        self.lsp_ui.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = response.recv().await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.shared.update(cx, |vim, _| vim.macros.waiting = false);
                if this.lsp_ui.generation != generation
                    || !doc.read(cx).is_current(&snap, cx)
                    || this.vim.cursor != pos
                    || (method == "textDocument/hover" && this.vim.mode != Mode::Normal)
                    || (!this.focus.is_focused(window)
                        && !this.lsp_ui.focus.is_focused(window))
                {
                    return;
                }
                let value = match result {
                    Ok(v) => v,
                    Err(e) => {
                        this.vim_error(e, window, cx);
                        if let Some(p) = &mut this.lsp_ui.popup {
                            p.message = "Request failed".into();
                        }
                        cx.notify();
                        return;
                    }
                };
                match method {
                    "textDocument/definition"
                    | "textDocument/typeDefinition"
                    | "textDocument/implementation"
                    | "textDocument/references" => match lsp_locations(value) {
                        Ok(locations) => this.show_locations(
                            locations
                                .into_iter()
                                .map(|l| Location::new(l.target_uri, l.target_selection_range))
                                .collect(),
                            snap,
                            encoding,
                            match method {
                                "textDocument/references" => "References",
                                "textDocument/implementation" => "Implementations",
                                "textDocument/typeDefinition" => "Type definitions",
                                _ => "Definitions",
                            },
                            window,
                            cx,
                        ),
                        Err(e) => Self::lsp_error(e, window, cx),
                    },
                    "textDocument/documentSymbol" => {
                        let result = serde_json::from_value::<
                            Option<lsp_types::DocumentSymbolResponse>,
                        >(value);
                        match result {
                            Ok(symbols) => {
                                fn add(
                                    symbol: lsp_types::DocumentSymbol,
                                    uri: &Uri,
                                    out: &mut Vec<Location>,
                                ) {
                                    out.push(Location::new(uri.clone(), symbol.selection_range));
                                    for child in symbol.children.unwrap_or_default() {
                                        add(child, uri, out);
                                    }
                                }
                                let mut locations = Vec::new();
                                match symbols {
                                    Some(lsp_types::DocumentSymbolResponse::Nested(symbols)) => {
                                        for symbol in symbols {
                                            add(symbol, &snap.uri, &mut locations);
                                        }
                                    }
                                    Some(lsp_types::DocumentSymbolResponse::Flat(symbols)) => {
                                        locations.extend(symbols.into_iter().map(|s| s.location))
                                    }
                                    None => {}
                                }
                                this.show_locations(
                                    locations, snap, encoding, "Symbols", window, cx,
                                );
                            }
                            Err(error) => Self::lsp_error(error, window, cx),
                        }
                    }
                    "textDocument/signatureHelp" => {
                        match serde_json::from_value::<Option<lsp_types::SignatureHelp>>(value) {
                            Ok(Some(help)) if !help.signatures.is_empty() => {
                                let signature = &help.signatures
                                    [(help.active_signature.unwrap_or(0) as usize)
                                        .min(help.signatures.len() - 1)];
                                this.show_documentation(
                                    format!("```\n{}\n```", signature.label),
                                    snap.version,
                                    pos,
                                    window,
                                    cx,
                                );
                            }
                            Ok(_) => window
                                .push_notification(Notification::info("No signature help"), cx),
                            Err(error) => Self::lsp_error(error, window, cx),
                        }
                    }
                    "textDocument/hover" => match serde_json::from_value::<Option<Hover>>(value) {
                        Ok(hover) => {
                            match hover.and_then(|hover| hover_markdown(&hover.contents)) {
                                Some(markdown) => {
                                    this.show_documentation(markdown, snap.version, pos, window, cx)
                                }
                                None => window.push_notification(
                                    Notification::info("No documentation at this position"),
                                    cx,
                                ),
                            }
                        }
                        Err(error) => Self::lsp_error(error, window, cx),
                    },
                    _ => match serde_json::from_value::<Option<Vec<CallHierarchyItem>>>(value) {
                        Ok(items) => {
                            if let Some(p) = &mut this.lsp_ui.popup {
                                let roots = items
                                    .unwrap_or_default()
                                    .into_iter()
                                    .map(|i| CallNode::new(i, Vec::new()))
                                    .collect::<Vec<_>>();
                                p.message = if roots.is_empty() {
                                    "No call hierarchy at this position".into()
                                } else {
                                    String::new()
                                };
                                p.content = Content::Calls {
                                    direction: Direction::Incoming,
                                    roots,
                                };
                            }
                            this.expand_call(window, cx);
                        }
                        Err(e) => Self::lsp_error(e, window, cx),
                    },
                }
                cx.notify();
            });
        }));
    }
    fn show_locations(
        &mut self,
        locations: Vec<Location>,
        snap: DocumentSnapshot,
        encoding: Encoding,
        title: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if locations.len() == 1 {
            if let Some(origin) = self.lsp_ui.tag_origin.take() {
                self.jumps.update(cx, |jumps, _| jumps.push_tag(origin));
            }
            self.remember_jump(cx);
            let l = &locations[0];
            cx.emit(Navigate {
                uri: l.uri.clone(),
                position: l.range.start,
                encoding,
            });
        } else if locations.is_empty() {
            self.vim_error(format!("{title}: no results"), window, cx);
        } else {
            self.show_popup(
                Popup {
                    snap,
                    encoding,
                    title: title.into(),
                    message: String::new(),
                    selected: 0,
                    content: Content::Locations(locations),
                },
                window,
                cx,
            );
        }
    }
    fn show_popup(&mut self, popup: Popup, window: &mut Window, cx: &mut Context<Self>) {
        if self.lsp_ui.documentation.is_some() {
            self.close_documentation(window, cx);
        }
        self.lsp_ui.popup = Some(popup);
        cx.set_global(Mode::LspPopup);
        self.lsp_ui.focus.focus(window, cx);
        cx.notify();
    }
    pub(super) fn close_lsp_popup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let documentation = self.lsp_ui.documentation.take();
        if let Some(panel) = &documentation {
            panel.content.shutdown(cx);
        }
        let focused = self.lsp_ui.focus.contains_focused(window, cx)
            || documentation
                .as_ref()
                .is_some_and(|panel| panel.content.focus_handle(cx).is_focused(window));
        self.lsp_ui.popup = None;
        self.cancel_lsp_request();
        self.lsp_ui.call_tasks.clear();
        if focused || (documentation.is_some() && *cx.global::<Mode>() == Mode::LspPopup) {
            cx.set_global(self.vim.mode);
        }
        // Focus may already belong to a different pane. Closing stale content
        // there must not steal it back.
        if focused {
            self.focus.focus(window, cx);
        }
        cx.notify();
    }
    fn switch_calls(&mut self, direction: Direction, window: &mut Window, cx: &mut Context<Self>) {
        let Some(popup) = &mut self.lsp_ui.popup else {
            return;
        };
        let Content::Calls {
            direction: current,
            roots,
        } = &mut popup.content
        else {
            return;
        };
        if *current == direction {
            return;
        }
        *current = direction;
        popup.selected = 0;
        popup.message = String::new();
        for node in roots {
            node.children = None;
            node.expanded = false;
            node.loading = false;
        }
        self.lsp_ui.generation += 1;
        self.lsp_ui.call_tasks.clear();
        self.expand_call(window, cx);
        cx.notify();
    }
    fn expand_call(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(popup) = &mut self.lsp_ui.popup else {
            return;
        };
        let Some(row) = rows(&popup.content).get(popup.selected).cloned() else {
            return;
        };
        let Content::Calls { direction, roots } = &mut popup.content else {
            return;
        };
        let direction = *direction;
        let Some(node) = node_mut(roots, &row.path) else {
            return;
        };
        node.expanded = true;
        if node.children.is_some() || node.loading {
            cx.notify();
            return;
        }
        let Some(doc) = self.buffer.read(cx).lsp.clone() else {
            return;
        };
        if !doc.read(cx).is_current(&popup.snap, cx) {
            return;
        }
        node.loading = true;
        let item = node.item.clone();
        let snap = popup.snap.clone();
        let generation = self.lsp_ui.generation;
        let response = doc
            .read(cx)
            .session
            .request(direction.method(), json!({"item":item}));
        self.lsp_ui
            .call_tasks
            .push(cx.spawn_in(window, async move |this, cx| {
                let result = response.recv().await.and_then(|value| {
                    if direction == Direction::Incoming {
                        let calls: Option<Vec<CallHierarchyIncomingCall>> =
                            serde_json::from_value(value)?;
                        Ok(calls
                            .unwrap_or_default()
                            .into_iter()
                            .map(|c| {
                                let sites = c
                                    .from_ranges
                                    .into_iter()
                                    .map(|r| Location::new(c.from.uri.clone(), r))
                                    .collect();
                                CallNode::new(c.from, sites)
                            })
                            .collect())
                    } else {
                        let calls: Option<Vec<CallHierarchyOutgoingCall>> =
                            serde_json::from_value(value)?;
                        Ok(calls
                            .unwrap_or_default()
                            .into_iter()
                            .map(|c| {
                                let sites = c
                                    .from_ranges
                                    .into_iter()
                                    .map(|r| Location::new(item.uri.clone(), r))
                                    .collect();
                                CallNode::new(c.to, sites)
                            })
                            .collect())
                    }
                });
                let _ = this.update_in(cx, |this, window, cx| {
                    if this.lsp_ui.generation != generation || !doc.read(cx).is_current(&snap, cx) {
                        return;
                    }
                    let Some(popup) = &mut this.lsp_ui.popup else {
                        return;
                    };
                    let Content::Calls { roots, .. } = &mut popup.content else {
                        return;
                    };
                    let Some(node) = node_mut(roots, &row.path) else {
                        return;
                    };
                    node.loading = false;
                    match result {
                        Ok(children) => node.children = Some(children),
                        Err(e) => {
                            node.expanded = false;
                            Self::lsp_error(e, window, cx);
                        }
                    }
                    cx.notify();
                });
            }));
        cx.notify();
    }
    fn accept_lsp_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = &self.lsp_ui.popup else {
            return;
        };
        let Some(row) = rows(&p.content).get(p.selected).cloned() else {
            return;
        };
        let encoding = p.encoding;
        if let Some(origin) = self.lsp_ui.tag_origin.take() {
            self.jumps.update(cx, |jumps, _| jumps.push_tag(origin));
        }
        self.remember_jump(cx);
        self.close_lsp_popup(window, cx);
        cx.emit(Navigate {
            uri: row.location.uri,
            position: row.location.range.start,
            encoding,
        });
    }
    pub(super) fn lsp_key(
        &mut self,
        key: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let parsed = crate::keymap::Key::from_keystroke(key);
        if self.lsp_ui.popup.is_some() && self.lsp_ui.focus.contains_focused(window, cx) {
            if parsed.is_cancel_alias() || key.key == "f11" {
                self.close_lsp_popup(window, cx);
                cx.notify();
                return true;
            }
            match text_key(key) {
                "enter" => self.accept_lsp_row(window, cx),
                "tab" => {
                    let direction = match self.lsp_ui.popup.as_ref().map(|p| &p.content) {
                        Some(Content::Calls {
                            direction: Direction::Incoming,
                            ..
                        }) => Direction::Outgoing,
                        _ => Direction::Incoming,
                    };
                    self.switch_calls(direction, window, cx);
                }
                "down" | "j" | "n" => {
                    let p = self.lsp_ui.popup.as_mut().unwrap();
                    let len = rows(&p.content).len();
                    if len > 0 {
                        p.selected = (p.selected + 1).min(len - 1);
                    }
                }
                "up" | "k" | "p" => {
                    let p = self.lsp_ui.popup.as_mut().unwrap();
                    p.selected = p.selected.saturating_sub(1);
                }
                "right" | "l" => self.expand_call(window, cx),
                "left" | "h" => {
                    let p = self.lsp_ui.popup.as_mut().unwrap();
                    let all = rows(&p.content);
                    if let Some(row) = all.get(p.selected)
                        && let Content::Calls { roots, .. } = &mut p.content
                        && let Some(node) = node_mut(roots, &row.path)
                    {
                        if node.expanded {
                            node.expanded = false;
                        } else if row.path.len() > 1 {
                            let parent = &row.path[..row.path.len() - 1];
                            p.selected = all.iter().position(|r| r.path == parent).unwrap_or(0);
                        }
                    }
                }
                _ => {}
            }
            cx.notify();
            return true;
        }
        if !self.focus.is_focused(window) || self.search_open {
            return false;
        }
        // Completion menu key handling while open in Insert mode.
        if self.vim.mode.is_insert() && self.lsp_ui.completion.is_some() {
            if parsed.is_vim_cancel() {
                self.dismiss_completion(cx);
                return true;
            }
            match key.key.as_str() {
                "enter" | "tab" => {
                    self.accept_completion(window, cx);
                    return true;
                }
                "down" => {
                    if let Some(menu) = &mut self.lsp_ui.completion
                        && !menu.items.is_empty()
                    {
                        menu.selected = (menu.selected + 1) % menu.items.len();
                        cx.notify();
                    }
                    return true;
                }
                "up" => {
                    if let Some(menu) = &mut self.lsp_ui.completion
                        && !menu.items.is_empty()
                    {
                        menu.selected = menu
                            .selected
                            .checked_sub(1)
                            .unwrap_or(menu.items.len() - 1);
                        cx.notify();
                    }
                    return true;
                }
                "n" if key.modifiers.control => {
                    if let Some(menu) = &mut self.lsp_ui.completion
                        && !menu.items.is_empty()
                    {
                        menu.selected = (menu.selected + 1) % menu.items.len();
                        cx.notify();
                    }
                    return true;
                }
                "p" if key.modifiers.control => {
                    if let Some(menu) = &mut self.lsp_ui.completion
                        && !menu.items.is_empty()
                    {
                        menu.selected = menu
                            .selected
                            .checked_sub(1)
                            .unwrap_or(menu.items.len() - 1);
                        cx.notify();
                    }
                    return true;
                }
                _ => {}
            }
        }
        match key.key.as_str() {
            "f12" => {
                self.start_lsp_request("textDocument/definition", "definitionProvider", window, cx)
            }
            "f11" => self.start_lsp_request(
                "textDocument/prepareCallHierarchy",
                "callHierarchyProvider",
                window,
                cx,
            ),
            _ if text_key(key) == "K" && self.vim.mode == Mode::Normal => {
                self.start_lsp_request("textDocument/hover", "hoverProvider", window, cx)
            }
            "space" if key.modifiers.control && self.vim.mode.is_insert() => {
                if self
                    .buffer
                    .read(cx)
                    .lsp
                    .as_ref()
                    .is_some_and(|doc| doc.read(cx).session.supports("completionProvider"))
                {
                    self.request_completions(None, window, cx);
                } else {
                    Self::lsp_error(
                        "Completion unavailable; check the language-server status and project devShell",
                        window,
                        cx,
                    );
                }
            }
            _ if parsed.is_cancel_alias() => {
                self.cancel_lsp_request();
                self.dismiss_completion(cx);
                self.dismiss_hover_popup(cx);
                return false;
            }
            _ => return false,
        }
        true
    }
    pub(super) fn render_lsp_popup(&self, cx: &mut Context<Self>) -> Option<gpui_kit::Div> {
        let popup = self.lsp_ui.popup.as_ref()?;
        let all = rows(&popup.content);
        let first = popup.selected.saturating_sub(7);
        let is_calls = matches!(popup.content, Content::Calls { .. });
        let direction = match popup.content {
            Content::Calls { direction, .. } => direction,
            _ => Direction::Incoming,
        };
        let heading = div()
            .flex()
            .gap_2()
            .child(popup.title.clone())
            .when(is_calls, |heading| {
                heading
                    .child(
                        Button::new("incoming-calls")
                            .label(if direction == Direction::Incoming {
                                "● Incoming calls"
                            } else {
                                "Incoming calls"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.switch_calls(Direction::Incoming, window, cx)
                            })),
                    )
                    .child(
                        Button::new("outgoing-calls")
                            .label(if direction == Direction::Outgoing {
                                "● Outgoing calls"
                            } else {
                                "Outgoing calls"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.switch_calls(Direction::Outgoing, window, cx)
                            })),
                    )
            });
        let body = div()
            .id("lsp-popup")
            .role(Role::Group)
            .aria_label(popup.title.clone())
            .track_focus(&self.lsp_ui.focus)
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .child(heading)
            .when(!popup.message.is_empty(), |body| {
                body.child(popup.message.clone())
            })
            .children(
                all.iter()
                    .enumerate()
                    .skip(first)
                    .take(9)
                    .map(|(index, row)| {
                        let prefix = if !is_calls {
                            ""
                        } else if row.loading {
                            "… "
                        } else if row.expanded {
                            "▾ "
                        } else {
                            "▸ "
                        };
                        div()
                            .id(("lsp-result", index))
                            .role(Role::ListBoxOption)
                            .aria_label(row.label.clone())
                            .aria_selected(index == popup.selected)
                            .pl(px(8. + row.depth as f32 * 16.))
                            .py_1()
                            .cursor_pointer()
                            .when(index == popup.selected, |row| row.bg(cx.theme().accent))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(
                                    move |this, event: &gpui_kit::MouseDownEvent, window, cx| {
                                        if let Some(popup) = &mut this.lsp_ui.popup {
                                            popup.selected = index;
                                        }
                                        if event.click_count == 2 {
                                            this.accept_lsp_row(window, cx);
                                        } else {
                                            this.lsp_ui.focus.focus(window, cx);
                                            cx.notify();
                                        }
                                    },
                                ),
                            )
                            .child(format!("{prefix}{}", row.label))
                    }),
            )
            .child(
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child("↑/↓ Select · ←/→ Expand · Tab Direction · Enter Open · Esc Close"),
            );
        Some(
            div()
                .w_full()
                .flex()
                .flex_col()
                .border_t_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().popover)
                .text_color(cx.theme().popover_foreground)
                .child(body),
        )
    }
    pub(super) fn invoke_lens(&mut self, id: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(doc) = self.buffer.read(cx).lsp.clone() else {
            return;
        };
        let Some(snap) = self.lsp_ui.lens_snapshot.clone() else {
            return;
        };
        if !doc.read(cx).is_current(&snap, cx) {
            return;
        }
        let Some(command) = self.lsp_ui.lenses.get(id).and_then(|l| l.command.clone()) else {
            return;
        };
        let encoding = doc.read(cx).session.encoding();
        let args = command.arguments.clone().unwrap_or_default();
        if command.command.ends_with("showReferences")
            && let Some(value) = args.get(2)
            && let Ok(locations) = serde_json::from_value::<Vec<Location>>(value.clone())
        {
            self.show_locations(locations, snap, encoding, "References", window, cx);
            return;
        }
        if command.command.ends_with("gotoLocation")
            && let Some(value) = args.first()
            && let Ok(locations) = lsp_locations(value.clone())
        {
            self.show_locations(
                locations
                    .into_iter()
                    .map(|l| Location::new(l.target_uri, l.target_selection_range))
                    .collect(),
                snap,
                encoding,
                "Location",
                window,
                cx,
            );
            return;
        }
        let supported = doc.read(cx).session.capabilities()["executeCommandProvider"]["commands"]
            .as_array()
            .is_some_and(|list| list.iter().any(|v| v.as_str() == Some(&command.command)));
        if !supported {
            Self::lsp_error(
                format!("Unsupported Code lens command: {}", command.command),
                window,
                cx,
            );
            return;
        }
        let response = doc.read(cx).session.request(
            "workspace/executeCommand",
            json!({"command":command.command,"arguments":args}),
        );
        self.lsp_ui.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = response.recv().await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Err(e) => Self::lsp_error(e, window, cx),
                Ok(value) => {
                    if doc.read(cx).is_current(&snap, cx)
                        && !value.is_null()
                        && let Ok(locations) = lsp_locations(value)
                    {
                        this.show_locations(
                            locations
                                .into_iter()
                                .map(|l| Location::new(l.target_uri, l.target_selection_range))
                                .collect(),
                            snap,
                            encoding,
                            "Code lens",
                            window,
                            cx,
                        );
                    }
                }
            });
        }));
    }
    pub(super) fn maybe_trigger_completion(
        &mut self,
        typed: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(doc) = self.buffer.read(cx).lsp.clone() else {
            return;
        };
        if !doc.read(cx).session.supports("completionProvider") {
            return;
        }
        let is_trigger_char = doc.read(cx).session.capabilities()["completionProvider"]
            ["triggerCharacters"]
            .as_array()
            .is_some_and(|chars| chars.iter().any(|c| c.as_str() == Some(typed)));
        if is_trigger_char {
            self.request_completions(Some(typed.to_owned()), window, cx);
        } else if typed
            .chars()
            .last()
            .is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            self.request_completions(None, window, cx);
        } else {
            self.dismiss_completion(cx);
        }
    }

    pub(super) fn request_completions(
        &mut self,
        trigger_char: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(doc) = self.buffer.read(cx).lsp.clone() else {
            return;
        };
        let Ok(snap) = doc.read(cx).snapshot(cx) else {
            return;
        };
        let pos = self.vim.cursor;
        let encoding = doc.read(cx).session.encoding();
        let Ok(position) = encoding.position(&snap.text, pos) else {
            return;
        };
        let context = if let Some(ch) = trigger_char {
            json!({"triggerKind": 2, "triggerCharacter": ch})
        } else {
            json!({"triggerKind": 1})
        };
        let Ok(response) = doc.update(cx, |doc, cx| {
            doc.request(
                "textDocument/completion",
                &snap,
                json!({"position": position, "context": context}),
                cx,
            )
        }) else {
            return;
        };
        self.lsp_ui.completion_generation += 1;
        let generation = self.lsp_ui.completion_generation;
        self.lsp_ui.completion_task = Some(cx.spawn_in(window, async move |this, cx| {
            let Ok(value) = response.recv().await else {
                return;
            };
            let parsed = serde_json::from_value::<CompletionResponse>(if value.is_null() {
                json!([])
            } else {
                value
            });
            let Ok(resp) = parsed else {
                return;
            };
            let items = match resp {
                CompletionResponse::Array(items) => items,
                CompletionResponse::List(list) => list.items,
            };
            let _ = this.update(cx, |this, cx| {
                if this.lsp_ui.completion_generation != generation
                    || !this.vim.mode.is_insert()
                    || this.vim.cursor != pos
                    || !doc.read(cx).is_current(&snap, cx)
                {
                    return;
                }
                if items.is_empty() {
                    this.lsp_ui.completion = None;
                } else {
                    this.lsp_ui.completion = Some(CompletionMenu {
                        snap,
                        encoding,
                        cursor: pos,
                        items,
                        selected: 0,
                    });
                }
                cx.notify();
            });
        }));
    }

    fn accept_completion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.lsp_ui.completion.take() else {
            return;
        };
        let Some(item) = menu.items.get(menu.selected).cloned() else {
            cx.notify();
            return;
        };
        let mut edits: Vec<LspTextEdit> = Vec::new();
        if let Some(additional) = item.additional_text_edits {
            edits.extend(additional);
        }
        let primary = match item.text_edit {
            Some(CompletionTextEdit::Edit(edit)) => edit,
            Some(CompletionTextEdit::InsertAndReplace(edit)) => {
                LspTextEdit::new(edit.replace, edit.new_text)
            }
            None => {
                let start = menu.snap.text[..menu.cursor]
                    .char_indices()
                    .rev()
                    .take_while(|(_, c)| c.is_alphanumeric() || *c == '_')
                    .last()
                    .map_or(menu.cursor, |(i, _)| i);
                let Ok(start_pos) = menu.encoding.position(&menu.snap.text, start) else {
                    cx.notify();
                    return;
                };
                let Ok(end_pos) = menu.encoding.position(&menu.snap.text, menu.cursor) else {
                    cx.notify();
                    return;
                };
                LspTextEdit::new(
                    lsp_types::Range::new(start_pos, end_pos),
                    item.insert_text.unwrap_or(item.label),
                )
            }
        };
        edits.push(primary.clone());
        let Ok(new_text) = language::apply_edits(&menu.snap.text, &edits, menu.encoding) else {
            cx.notify();
            return;
        };
        let edit = editing::difference(&menu.snap.text, &new_text);
        let cursor_after = edit.range.start + edit.replacement.len();
        self.commit_transaction(
            EditTransaction {
                edits: vec![edit],
                cursor_before: self.vim.cursor,
                cursor_after,
            },
            window,
            cx,
        );
    }

    pub(super) fn render_completion_popup(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let menu = self.lsp_ui.completion.as_ref()?;
        let cursor = self.surface.cursor_bounds?;
        let area = self.surface.surface_bounds;
        let top = (cursor.bottom() - area.top() + px(2.)).max(px(0.));
        let left = (cursor.left() - area.left()).clamp(px(0.), (area.size.width - px(260.)).max(px(0.)));
        let first = menu.selected.saturating_sub(5);
        Some(
            div()
                .id("lsp-completion-menu")
                .absolute()
                .top(top)
                .left(left)
                .w(px(260.))
                .max_h(px(220.))
                .overflow_hidden()
                .border_1()
                .border_color(cx.theme().border)
                .bg(cx.theme().popover)
                .text_color(cx.theme().popover_foreground)
                .p_1()
                .flex()
                .flex_col()
                .children(
                    menu.items
                        .iter()
                        .enumerate()
                        .skip(first)
                        .take(8)
                        .map(|(index, item)| {
                            let label = item.label.clone();
                            let detail = item.detail.clone().unwrap_or_default();
                            div()
                                .id(("completion-item", index))
                                .px_2()
                                .py_1()
                                .flex()
                                .justify_between()
                                .gap_2()
                                .cursor_pointer()
                                .when(index == menu.selected, |row| row.bg(cx.theme().accent))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, window, cx| {
                                        if let Some(menu) = &mut this.lsp_ui.completion {
                                            menu.selected = index;
                                        }
                                        this.accept_completion(window, cx);
                                        cx.stop_propagation();
                                    }),
                                )
                                .child(label)
                                .when(!detail.is_empty(), |row| {
                                    row.child(
                                        div()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(detail),
                                    )
                                })
                        }),
                )
                .into_any_element(),
        )
    }

    pub(super) fn request_mouse_hover(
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

    pub(super) fn render_hover_popup(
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

fn lsp_locations(value: Value) -> anyhow::Result<Vec<LocationLink>> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    let values = if let Value::Array(values) = value {
        values
    } else {
        vec![value]
    };
    values
        .into_iter()
        .map(|value| {
            if value.get("targetUri").is_some() {
                Ok(serde_json::from_value(value)?)
            } else {
                let location: lsp_types::Location = serde_json::from_value(value)
                    .map_err(|e| anyhow::anyhow!("Invalid definition response: {e}"))?;
                Ok(LocationLink {
                    origin_selection_range: None,
                    target_uri: location.uri,
                    target_range: location.range,
                    target_selection_range: location.range,
                })
            }
        })
        .collect()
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
