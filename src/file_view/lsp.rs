mod completion;
mod hover;
mod navigation;
mod overlays;
mod popup;

use super::documentation::DocumentationPanel;
use super::*;
use crate::{
    keymap::KeyCode,
    lsp::{DocumentSnapshot, RefreshAnnotations, ServerState, language::Encoding},
};
use gpui_kit::EventEmitter;
use lsp_types::{CodeLens, Position, Uri};

pub(super) use self::navigation::LspRequest;
use completion::CompletionMenu;
use hover::HoverTooltip;
use popup::{Content, Direction, Popup};

#[derive(Clone)]
pub(crate) struct Navigate {
    pub uri: Uri,
    pub position: Position,
    pub encoding: Encoding,
}
impl EventEmitter<Navigate> for FileView {}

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
    /// Present only while this view is peeking, even if a server has no providers.
    annotation_tasks: Option<Vec<Task<()>>>,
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
            annotation_tasks: None,
            lens_snapshot: None,
            lenses: Vec::new(),
        }
    }

    pub(super) fn has_popup(&self) -> bool {
        self.popup.is_some()
    }
}

impl FileView {
    pub(super) fn cancel_lsp_request(&mut self) {
        self.lsp_ui.generation += 1;
        self.lsp_ui.task = None;
        self.lsp_ui.tag_origin = None;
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
        cx.subscribe(&doc, |this, doc, _: &RefreshAnnotations, cx| {
            if let Some(tasks) = &mut this.lsp_ui.annotation_tasks {
                *tasks = doc.update(cx, |doc, cx| doc.request_annotations(cx));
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

    pub(crate) fn suspend(&mut self, cx: &mut Context<Self>) {
        self.hide_lsp_annotations(cx);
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

    pub(super) fn lsp_error(error: impl std::fmt::Display, window: &mut Window, cx: &mut App) {
        window.push_notification(Notification::error(format!("LSP: {error}")), cx);
    }

    pub(super) fn lsp_key(
        &mut self,
        key: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let parsed = crate::keymap::Key::from_keystroke(key);
        let plain = parsed.is_plain() && !parsed.shift;
        if let Some(popup) = &self.lsp_ui.popup
            && self.lsp_ui.focus.contains_focused(window, cx)
        {
            let toggle = plain
                && matches!(
                    (parsed.code, &popup.content),
                    (KeyCode::F8, Content::References(_)) | (KeyCode::F9, Content::Calls { .. })
                );
            if parsed.is_cancel_alias() || toggle {
                self.close_lsp_popup(window, cx);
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
                    let len = p.rows.len();
                    if len > 0 {
                        p.selected = (p.selected + 1).min(len - 1);
                    }
                }
                "up" | "k" | "p" => {
                    let p = self.lsp_ui.popup.as_mut().unwrap();
                    p.selected = p.selected.saturating_sub(1);
                }
                "right" | "l" => self.expand_call(window, cx),
                "left" | "h" => self.collapse_or_parent(),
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
                    self.move_completion_selection(true, cx);
                    return true;
                }
                "up" => {
                    self.move_completion_selection(false, cx);
                    return true;
                }
                "n" if key.modifiers.control => {
                    self.move_completion_selection(true, cx);
                    return true;
                }
                "p" if key.modifiers.control => {
                    self.move_completion_selection(false, cx);
                    return true;
                }
                _ => {}
            }
        }
        match parsed.code {
            KeyCode::F8 if plain => self.start_lsp_request(LspRequest::ReferenceList, window, cx),
            KeyCode::F9 if plain => self.start_lsp_request(LspRequest::CallHierarchy, window, cx),
            KeyCode::F10 if plain => {
                // Vim replay has no key-up events.
                if !self.shared.read(cx).macros.running {
                    self.show_lsp_annotations(cx);
                }
            }
            KeyCode::F12 => self.start_lsp_request(LspRequest::Definition, window, cx),
            _ if text_key(key) == "K" && self.vim.mode == Mode::Normal => {
                self.start_lsp_request(LspRequest::Hover, window, cx)
            }
            _ if key.key == "space" && key.modifiers.control && self.vim.mode.is_insert() => {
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
}
