use std::{ops::Range, time::Duration};

use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, Keystroke, ParentElement as _, Render, Role,
    StatefulInteractiveElement as _, Styled as _, Task, Window,
    base::TestSupportExt as _,
    component::{
        ActiveTheme as _, WindowExt as _,
        input::{Enter, Input, InputEvent, InputState, Redo, Undo},
        notification::Notification,
    },
    div,
    prelude::FluentBuilder as _,
    px,
};

use crate::{
    diff::{DiffRows, DiffSide},
    file_buffer::{self, FileBuffer},
    mode::{Mode, text_key},
    syntax::language_settings,
};
mod documentation;
mod editing;
pub(crate) mod git_gutter;
mod integrations;
mod keys;
mod lsp;
mod lsp_actions;
mod navigation;
mod preview;
mod replay;
mod searching;
pub(crate) mod surface;
#[cfg(test)]
mod tests;
mod vim;
use editing::InsertSession;
use lsp::LspViewState;
pub(crate) use lsp::Navigate;
pub(crate) use navigation::VimEvent;
pub(crate) use replay::key_input;
use surface::{SurfaceState, element::SourceSurfaceElement, highlight::parse_in_background};
use vim::*;
pub(crate) use vim::{BufferLocation, JumpList, ReplayInput, VimSharedState};

const HIGHLIGHT_DEBOUNCE: Duration = Duration::from_millis(80);

pub(crate) struct FileView {
    pub(crate) buffer: Entity<FileBuffer>,
    pub(super) focus: FocusHandle,
    pub(super) surface: SurfaceState,
    last_buffer_version: i32,
    vim: VimViewState,
    shared: Entity<VimSharedState>,
    insert: Option<InsertSession>,
    search: Entity<InputState>,
    search_open: bool,
    search_session: Option<searching::SearchSession>,
    search_cache: Option<searching::SearchCache>,
    jumps: Entity<JumpList>,
    change: Option<RepeatableChange>,
    change_dirty: bool,
    change_index: Option<usize>,
    command_error: Option<String>,
    folds: Vec<(Range<usize>, bool)>,
    fold_enabled: bool,
    indent: usize,
    lsp_ui: LspViewState,
    preview: Option<preview::MarkdownPreview>,
    git_gutter: git_gutter::GitGutterState,
}

pub(crate) struct CommentLine(pub usize);
impl gpui_kit::EventEmitter<CommentLine> for FileView {}
impl gpui_kit::EventEmitter<crate::markdown::OpenLink> for FileView {}

impl FileView {
    pub(super) fn link_handler(&self, cx: &Context<Self>) -> crate::markdown::LinkHandler {
        let view = cx.entity().downgrade();
        std::sync::Arc::new(move |link, _, cx| {
            let _ = view.update(cx, |_, cx| cx.emit(link));
        })
    }

    pub(crate) fn new(
        buffer: Entity<FileBuffer>,
        shared: Entity<VimSharedState>,
        jumps: Entity<JumpList>,
        diff: Option<DiffRows>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.on_release(|this, cx| {
            if let Some(preview) = &this.preview {
                preview.content.shutdown(cx);
            }
            if let Some(panel) = &this.lsp_ui.documentation {
                panel.content.shutdown(cx);
            }
        })
        .detach();
        cx.observe(&shared, |_, _, cx| cx.notify()).detach();
        let (language, indent, line_count, version) = {
            let document = buffer.read(cx);
            let (language, indent) = language_settings(&document.path);
            (language, indent, document.line_count(), document.version)
        };
        let focus = cx.focus_handle();
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search…"));
        let mut surface = SurfaceState::new(language, line_count);
        surface.projection.diff = diff;

        cx.on_focus(&focus, window, |_, _, cx| cx.notify()).detach();
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.hide_lsp_annotations(cx);
            } else if this.diff_side().is_none() {
                this.recheck_git_baseline(window, cx);
            }
            cx.notify();
        })
        .detach();
        cx.on_blur(&focus, window, |this, _, cx| {
            this.vim.pending.clear();
            if let Some(insert) = &mut this.insert {
                insert.count = 1;
                insert.block = None;
            }
            this.surface.mouse_selecting = false;
            this.surface.scrollbar_drag = None;
            this.hide_lsp_annotations(cx);
            this.dismiss_completion(cx);
            this.dismiss_hover_popup(cx);
            if !this.lsp_ui.has_popup() && this.lsp_ui.documentation.is_none() {
                this.cancel_lsp_request();
            }
            this.buffer.update(cx, |buffer, _| buffer.end_insert());
            cx.notify();
        })
        .detach();

        cx.observe_in(&buffer, window, |this, _, window, cx| {
            let (version, line_count, has_preview) = {
                let buf = this.buffer.read(cx);
                (buf.version, buf.line_count(), this.preview.is_some())
            };
            if version != this.last_buffer_version {
                this.last_buffer_version = version;
                if has_preview {
                    let text = this.buffer.read(cx).text.clone();
                    if let Some(preview) = &mut this.preview {
                        preview.content.set_text(&text, cx);
                    }
                }
                let text = &this.buffer.read(cx).text;
                this.vim.cursor = boundary(text, this.vim.cursor);
                this.vim.anchor = boundary(text, this.vim.anchor);
                if !this.vim.mode.is_insert() {
                    this.vim.cursor = normal_cursor(text, this.vim.cursor);
                }
                this.surface.rebuild_projection(line_count);
                this.sync_selections(cx);
                this.schedule_highlight(window, cx);
                this.update_git_gutter(window, cx);
            }
            cx.notify();
        })
        .detach();

        cx.subscribe_in(&search, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.update_search(cx);
            }
        })
        .detach();

        let lsp_ui = LspViewState::new(cx);
        let mut view = Self {
            buffer,
            focus,
            surface,
            last_buffer_version: version,
            vim: VimViewState::default(),
            shared,
            insert: None,
            search,
            search_open: false,
            search_session: None,
            search_cache: None,
            jumps,
            change: None,
            change_dirty: false,
            change_index: None,
            command_error: None,
            folds: Vec::new(),
            fold_enabled: true,
            indent,
            lsp_ui,
            preview: None,
            git_gutter: git_gutter::GitGutterState::default(),
        };
        if view.diff_side().is_none() {
            view.init_lsp(window, cx);
            view.refresh_git_baseline(window, cx);
        }
        view.schedule_highlight(window, cx);
        view
    }

    pub(super) fn schedule_highlight(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (version, text_len) = {
            let buf = self.buffer.read(cx);
            (buf.version, buf.text.len())
        };
        let language = self.surface.highlighter.language();
        if language == "plain" || language == "text" {
            return;
        }
        if text_len == 0 {
            self.surface.highlighter.clear(version);
            self.surface.highlight_task = None;
            return;
        }
        let generation = self.surface.highlighter.next_generation();
        let synced = {
            let buf = self.buffer.read(cx);
            self.surface.highlighter.try_sync_parse(&buf.text, version)
        };
        if synced {
            self.surface.highlight_task = None;
            return;
        }
        let text = self.buffer.read(cx).text.clone();
        let bg = cx.background_executor().clone();
        self.surface.highlight_task = Some(cx.spawn_in(window, async move |this, cx| {
            bg.timer(HIGHLIGHT_DEBOUNCE).await;
            let still_current = this
                .read_with(cx, |this, cx| {
                    this.surface.highlighter.generation() == generation
                        && this.buffer.read(cx).version == version
                })
                .unwrap_or(false);
            if !still_current {
                return;
            }
            let parsed = bg
                .spawn(async move { parse_in_background(language, text) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let live_version = this.buffer.read(cx).version;
                if this
                    .surface
                    .highlighter
                    .apply_parsed(generation, version, live_version, parsed)
                {
                    cx.notify();
                }
            });
        }));
    }

    fn diff_side(&self) -> Option<DiffSide> {
        self.surface.projection.diff.as_ref().map(|d| d.side)
    }

    pub(crate) fn read_only(&self) -> bool {
        matches!(self.diff_side(), Some(DiffSide::Before | DiffSide::After))
    }

    pub(crate) fn mode(&self) -> Mode {
        self.vim.mode
    }
    pub(crate) fn pending(&self) -> bool {
        !self.vim.pending.is_empty()
    }
    pub(crate) fn focus(&self, window: &mut Window, cx: &mut App) {
        if let Some(preview) = &self.preview
            && preview.active
        {
            if *cx.global::<Mode>() != Mode::Normal {
                cx.set_global(Mode::Normal);
            }
            preview.content.focus_handle(cx).focus(window, cx);
            return;
        }
        if self.focus_lsp_popup(window, cx) {
            return;
        }
        let mode = if self.search_open {
            Mode::Search
        } else {
            self.vim.mode
        };
        if *cx.global::<Mode>() != mode {
            cx.set_global(mode);
        }
        if self.search_open {
            self.search.focus_handle(cx).focus(window, cx);
        } else {
            self.focus.focus(window, cx);
        }
    }
    fn remember_visual(&mut self) {
        if self.vim.mode.is_visual() {
            self.vim.last_visual = Some(VisualSelection {
                kind: match self.vim.mode {
                    Mode::VisualLine => SelectionKind::Line,
                    Mode::VisualBlock => SelectionKind::Block,
                    _ => SelectionKind::Character,
                },
                anchor: self.vim.anchor,
                cursor: self.vim.cursor,
                columns: self.vim.block_columns,
                eol: self.vim.block_eol,
            });
        }
    }
    fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        if !mode.is_visual() {
            self.remember_visual();
        }
        self.vim.mode = mode;
        self.vim.pending.clear();
        if !mode.is_insert() {
            self.surface.preedit.clear();
            self.surface.preedit_selection = 0..0;
            self.dismiss_completion(cx);
            self.buffer.update(cx, |buffer, _| buffer.end_insert());
        }
        cx.set_global(mode);
        cx.notify();
    }
    pub(super) fn sync_selections(&mut self, cx: &Context<Self>) {
        if self.vim.mode.is_visual() {
            let text = &self.buffer.read(cx).text;
            let mut ranges = visual_target(text, &self.vim, self.indent).ranges;
            ranges.sort_unstable_by_key(|r| (r.start, r.end));
            self.surface.selections = ranges;
        } else {
            self.surface.selections.clear();
        }
    }
    pub(super) fn select(&mut self, cx: &mut Context<Self>) {
        self.sync_selections(cx);
        self.surface.request_reveal_cursor();
        cx.notify();
    }
    pub(super) fn select_and_notify_lsp(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.select(cx);
        self.schedule_lsp_cursor(window, cx);
        if self.focus.is_focused(window) {
            window.invalidate_character_coordinates();
        }
    }
    fn geometry(&self, cx: &App) -> ViewGeometry {
        let cell = f32::from(self.surface.cell_width).max(1.);
        let width = f32::from(self.surface.text_bounds.size.width) / cell;
        let left = (-f32::from(self.surface.scroll.x) / cell).max(0.);
        let _ = cx;
        ViewGeometry {
            rows: self.surface.visible_row_range.clone(),
            left_column: left as usize,
            columns: (width as usize).max(1),
            tab: self.indent,
        }
    }
    pub(crate) fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let buffer = self.buffer.clone();
        let state = buffer.read(cx);
        if self.read_only() || state.saving {
            return;
        }
        let (path, expected, contents) = (
            state.path.clone(),
            state.saved_text().to_owned(),
            state.serialized(),
        );
        buffer.update(cx, |buffer, cx| {
            buffer.saving = true;
            buffer.disk_epoch += 1;
            cx.notify();
        });
        let saving = cx.background_spawn(async move {
            let result = file_buffer::save(&path, &expected, &contents);
            (contents, result)
        });
        cx.spawn_in(window, async move |_, cx| {
            let (contents, result) = saving.await;
            let _ = cx.update(|window, cx| match result {
                Ok(()) => buffer.update(cx, |buffer, cx| buffer.finish_save(contents, cx)),
                Err(error) => {
                    buffer.update(cx, |buffer, cx| buffer.fail_save(cx));
                    window.push_notification(
                        Notification::error(format!("{error:#}")),
                        cx,
                    );
                }
            });
        })
        .detach();
    }
    fn undo(&mut self, redo: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.insert = None;
        self.change = None;
        let result = self
            .buffer
            .update(cx, |buffer, cx| buffer.undo(self.vim.cursor, redo, cx));
        if let Some((cursor, change)) = result {
            self.restore_view(&change, cursor, window, cx);
        }
    }
}

impl Focusable for FileView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if let Some(preview) = &self.preview
            && preview.active
        {
            preview.content.focus_handle(cx)
        } else {
            self.focus.clone()
        }
    }
}

impl Render for FileView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.preview_active() {
            return self.render_preview(cx);
        }
        let lsp_popup = self.render_lsp_popup(cx);
        let documentation = self.render_documentation(cx);
        let completion_popup = self.render_completion_popup(cx);
        let hover_popup = self.render_hover_popup(cx);
        let lsp_status = self.lsp_status(cx);
        let buffer = self.buffer.read(cx);
        let cursor_line = buffer.line_of(self.vim.cursor);
        let line_start = buffer.line_start(cursor_line);
        let cursor_col = column_in_line(&buffer.text, line_start, self.vim.cursor);
        let status = format!(
            "{} · {}:{}{}{}{}",
            self.vim.mode.label(),
            cursor_line + 1,
            cursor_col + 1,
            if buffer.saving {
                " · Saving…"
            } else if buffer.dirty() {
                " · Modified"
            } else {
                " · Saved"
            },
            match &buffer.disk_state {
                file_buffer::DiskState::Current => "",
                file_buffer::DiskState::Changed => " · Changed on disk (:e! to reload)",
                file_buffer::DiskState::Unavailable(_) => " · File unavailable on disk",
            },
            lsp_status
        );
        let status = if let Some((register, _)) = &self.shared.read(cx).macros.recording {
            format!("{status} · recording @{register}")
        } else {
            status
        };
        let aria_label = format!("File {}", buffer.path.display());
        let diff = self.diff_side();
        let is_markdown = diff.is_none() && language_settings(&buffer.path).0 == "markdown";
        let entity = cx.entity();

        div()
            .id(match diff {
                Some(DiffSide::Before) => "diff-old-editor",
                Some(_) => "diff-new-editor",
                None => "fileview",
            })
            .role(Role::Group)
            .aria_label(aria_label)
            .test_support()
            .track_focus(&self.focus)
            .on_key_up(cx.listener(|this, event: &gpui_kit::KeyUpEvent, _, cx| {
                if event.keystroke.key == "f10" {
                    this.hide_lsp_annotations(cx);
                }
            }))
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .capture_action(cx.listener(|this, _: &Undo, window, cx| {
                if this.lsp_ui.documentation.is_none() {
                    this.undo(false, window, cx);
                }
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &Redo, window, cx| {
                if this.lsp_ui.documentation.is_none() {
                    this.undo(true, window, cx);
                }
                cx.stop_propagation();
            }))
            .child(
                div()
                    .id("source-area")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .relative()
                    .overflow_hidden()
                    .child(SourceSurfaceElement::new(entity))
                    .children(completion_popup)
                    .children(hover_popup)
                    .children(documentation),
            )
            .when(self.search_open, |this| {
                this.child(
                    div()
                        .id("file-search")
                        .capture_action(cx.listener(|this, _: &Enter, window, cx| {
                            if !this.search.read(cx).is_composing() {
                                this.end_search(true, window, cx);
                                cx.stop_propagation();
                            }
                        }))
                        .child(
                            Input::new(&self.search)
                                .prefix(div().child(
                                    if self.search_session.as_ref().is_none_or(|s| s.forward) {
                                        "/"
                                    } else {
                                        "?"
                                    },
                                ))
                                .aria_label("Search source"),
                        ),
                )
            })
            .children(lsp_popup)
            .when(is_markdown, |view| {
                view.child(
                    gpui_kit::component::button::Button::new("open-markdown-preview")
                        .label("Markdown preview (:markdown)")
                        .on_click(cx.listener(|this, _, window, cx| {
                            let _ = this.toggle_markdown(window, cx);
                        })),
                )
            })
            .when(diff.is_none(), |view| {
                view.child(
                    div()
                        .id("file-status")
                        .role(Role::Status)
                        .aria_label(status.clone())
                        .px_2()
                        .py_1()
                        .bg(cx.theme().muted)
                        .child(status)
                        .test_support(),
                )
            })
            .into_any_element()
    }
}

fn column_in_line(text: &str, line_start: usize, cursor: usize) -> usize {
    use unicode_segmentation::UnicodeSegmentation as _;
    let at = boundary(text, cursor).max(line_start);
    text[line_start..at].graphemes(true).count()
}
