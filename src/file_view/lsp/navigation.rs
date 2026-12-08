use super::{
    Navigate,
    popup::{CallNode, Content, Direction, Popup},
};
use super::super::{documentation::hover_markdown, *};
use crate::lsp::{DocumentSnapshot, ServerState, language::Encoding};
use lsp_types::{CallHierarchyItem, Hover, Location, LocationLink, Position, Uri};
use serde_json::{Value, json};

impl FileView {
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

    pub(in crate::file_view) fn start_lsp_request(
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
                Popup::new(
                    snap.clone(),
                    encoding,
                    "Call hierarchy".into(),
                    "Loading…".into(),
                    Content::Calls {
                        direction: Direction::Incoming,
                        roots: Vec::new(),
                    },
                ),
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
                                    .map(|i| CallNode::new(i, 0))
                                    .collect::<Vec<_>>();
                                p.message = if roots.is_empty() {
                                    "No call hierarchy at this position".into()
                                } else {
                                    String::new()
                                };
                                p.set_content(Content::Calls {
                                    direction: Direction::Incoming,
                                    roots,
                                });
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

    pub(super) fn show_locations(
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
                Popup::new(
                    snap,
                    encoding,
                    title.into(),
                    String::new(),
                    Content::Locations(locations),
                ),
                window,
                cx,
            );
        }
    }

    pub(in crate::file_view) fn invoke_lens(
        &mut self,
        id: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
