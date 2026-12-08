use super::super::*;
use crate::lsp::{
    DocumentSnapshot,
    language::{self, Encoding},
};
use gpui_kit::MouseButton;
use lsp_types::{CompletionItem, CompletionResponse, CompletionTextEdit, TextEdit as LspTextEdit};
use serde_json::json;

pub(super) struct CompletionMenu {
    pub(super) snap: DocumentSnapshot,
    pub(super) encoding: Encoding,
    pub(super) cursor: usize,
    pub(super) items: Vec<CompletionItem>,
    pub(super) selected: usize,
}

impl FileView {
    pub(in crate::file_view) fn dismiss_completion(&mut self, cx: &mut Context<Self>) {
        self.lsp_ui.completion_generation += 1;
        self.lsp_ui.completion_task = None;
        if self.lsp_ui.completion.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn move_completion_selection(&mut self, down: bool, cx: &mut Context<Self>) {
        if let Some(menu) = &mut self.lsp_ui.completion
            && !menu.items.is_empty()
        {
            menu.selected = if down {
                (menu.selected + 1) % menu.items.len()
            } else {
                menu.selected
                    .checked_sub(1)
                    .unwrap_or(menu.items.len() - 1)
            };
            cx.notify();
        }
    }

    pub(in crate::file_view) fn maybe_trigger_completion(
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

    pub(in crate::file_view) fn request_completions(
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

    pub(super) fn accept_completion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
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

    pub(in crate::file_view) fn render_completion_popup(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui_kit::AnyElement> {
        let menu = self.lsp_ui.completion.as_ref()?;
        let cursor = self.surface.cursor_bounds?;
        let area = self.surface.surface_bounds;
        let top = (cursor.bottom() - area.top() + px(2.)).max(px(0.));
        let left = (cursor.left() - area.left())
            .clamp(px(0.), (area.size.width - px(260.)).max(px(0.)));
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
}
