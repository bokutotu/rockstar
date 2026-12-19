use super::Navigate;
use super::super::*;
use crate::lsp::{
    DocumentSnapshot,
    language::{self, Encoding},
};
use gpui_kit::{MouseButton, component::button::Button};
use lsp_types::{
    CallHierarchyIncomingCall, CallHierarchyItem, CallHierarchyOutgoingCall, Location,
};
use serde_json::json;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Direction {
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

pub(super) struct CallNode {
    item: CallHierarchyItem,
    site_count: usize,
    children: Option<Vec<CallNode>>,
    expanded: bool,
    loading: bool,
}

impl CallNode {
    pub(super) fn new(item: CallHierarchyItem, site_count: usize) -> Self {
        Self {
            item,
            site_count,
            children: None,
            expanded: false,
            loading: false,
        }
    }
}

pub(super) struct Popup {
    pub(super) snap: DocumentSnapshot,
    pub(super) encoding: Encoding,
    pub(super) title: String,
    pub(super) message: String,
    pub(super) selected: usize,
    pub(super) content: Content,
    pub(super) rows: Vec<Row>,
}

impl Popup {
    pub(super) fn new(
        snap: DocumentSnapshot,
        encoding: Encoding,
        title: String,
        message: String,
        content: Content,
    ) -> Self {
        let rows = flatten_rows(&content);
        Self {
            snap,
            encoding,
            title,
            message,
            selected: 0,
            content,
            rows,
        }
    }

    pub(super) fn set_content(&mut self, content: Content) {
        self.content = content;
        self.rebuild_rows();
    }

    pub(super) fn rebuild_rows(&mut self) {
        self.rows = flatten_rows(&self.content);
        if self.rows.is_empty() {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(self.rows.len() - 1);
        }
    }
}

pub(super) enum Content {
    Locations(Vec<Location>),
    References(Vec<Location>),
    Calls {
        direction: Direction,
        roots: Vec<CallNode>,
    },
}

#[derive(Clone)]
pub(super) struct Row {
    pub(super) label: String,
    pub(super) location: Location,
    pub(super) path: Vec<usize>,
    pub(super) depth: usize,
    pub(super) expanded: bool,
    pub(super) loading: bool,
}

fn flatten_rows(content: &Content) -> Vec<Row> {
    fn visit(nodes: &[CallNode], prefix: &[usize], out: &mut Vec<Row>) {
        for (i, node) in nodes.iter().enumerate() {
            let mut path = prefix.to_vec();
            path.push(i);
            let label = if node.site_count == 0 {
                node.item.name.clone()
            } else {
                format!("{} · {} call site(s)", node.item.name, node.site_count)
            };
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
        Content::Locations(locations) | Content::References(locations) => locations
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
    pub(in crate::file_view) fn focus_lsp_popup(&self, window: &mut Window, cx: &mut App) -> bool {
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

    pub(super) fn show_popup(&mut self, popup: Popup, window: &mut Window, cx: &mut Context<Self>) {
        if self.lsp_ui.documentation.is_some() {
            self.close_documentation(window, cx);
        }
        self.lsp_ui.popup = Some(popup);
        cx.set_global(Mode::LspPopup);
        self.lsp_ui.focus.focus(window, cx);
        cx.notify();
    }

    pub(in crate::file_view) fn close_lsp_popup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    pub(super) fn switch_calls(
        &mut self,
        direction: Direction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        popup.rebuild_rows();
        self.lsp_ui.generation += 1;
        self.lsp_ui.call_tasks.clear();
        self.expand_call(window, cx);
        cx.notify();
    }

    pub(super) fn expand_call(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(popup) = &mut self.lsp_ui.popup else {
            return;
        };
        let Some(path) = popup.rows.get(popup.selected).map(|row| row.path.clone()) else {
            return;
        };
        let Content::Calls { direction, roots } = &mut popup.content else {
            return;
        };
        let direction = *direction;
        let Some(node) = node_mut(roots, &path) else {
            return;
        };
        node.expanded = true;
        if node.children.is_some() || node.loading {
            popup.rebuild_rows();
            cx.notify();
            return;
        }
        let Some(doc) = self.buffer.read(cx).lsp.clone() else {
            popup.rebuild_rows();
            return;
        };
        if !doc.read(cx).is_current(&popup.snap, cx) {
            popup.rebuild_rows();
            return;
        }
        node.loading = true;
        let item = node.item.clone();
        let snap = popup.snap.clone();
        popup.rebuild_rows();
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
                            .map(|c| CallNode::new(c.from, c.from_ranges.len()))
                            .collect())
                    } else {
                        let calls: Option<Vec<CallHierarchyOutgoingCall>> =
                            serde_json::from_value(value)?;
                        Ok(calls
                            .unwrap_or_default()
                            .into_iter()
                            .map(|c| CallNode::new(c.to, c.from_ranges.len()))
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
                    let Some(node) = node_mut(roots, &path) else {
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
                    popup.rebuild_rows();
                    cx.notify();
                });
            }));
        cx.notify();
    }

    pub(super) fn collapse_or_parent(&mut self) {
        let Some(p) = &mut self.lsp_ui.popup else {
            return;
        };
        let Some(path) = p.rows.get(p.selected).map(|row| row.path.clone()) else {
            return;
        };
        let Content::Calls { roots, .. } = &mut p.content else {
            return;
        };
        if let Some(node) = node_mut(roots, &path) {
            if node.expanded {
                node.expanded = false;
                p.rebuild_rows();
            } else if path.len() > 1 {
                let parent = &path[..path.len() - 1];
                p.selected = p.rows.iter().position(|r| r.path == parent).unwrap_or(0);
            }
        }
    }

    pub(super) fn accept_lsp_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(p) = &self.lsp_ui.popup else {
            return;
        };
        let Some(location) = p.rows.get(p.selected).map(|row| row.location.clone()) else {
            return;
        };
        let encoding = p.encoding;
        if let Some(origin) = self.lsp_ui.tag_origin.take() {
            self.jumps.update(cx, |jumps, _| jumps.push_tag(origin));
        }
        self.remember_jump(cx);
        self.close_lsp_popup(window, cx);
        cx.emit(Navigate {
            uri: location.uri,
            position: location.range.start,
            encoding,
        });
    }

    pub(in crate::file_view) fn render_lsp_popup(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::Div> {
        let popup = self.lsp_ui.popup.as_ref()?;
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
            .test_support()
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
                popup
                    .rows
                    .iter()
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
                    .child(if is_calls {
                        "↑/↓ Select · ←/→ Expand · Tab Direction · Enter Open · Esc Close"
                    } else {
                        "↑/↓ Select · Enter Open · Esc Close"
                    }),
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
}
