use super::{
    DiffSession, ReviewToPi, git,
    model::*,
    presentation::DiffRows,
    review,
    review::Side,
    review_ui,
    tree::{DiffTree, TreeAction},
};
use crate::{
    file_buffer::DiskState,
    file_view::{VimEvent, VimSharedState},
    mode::{Mode, text_key},
    workspace::Tab,
};
mod editors;
use editors::Editors;
use gpui_kit::{
    App, AppContext as _, Bounds, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, Keystroke, MouseButton, ParentElement as _, Pixels,
    Render, Role, ScrollStrategy, StatefulInteractiveElement as _, Styled as _,
    UniformListScrollHandle, WeakEntity, Window,
    base::{Disableable as _, ElementExt as _, TestSupportExt as _},
    component::{ActiveTheme as _, button::Button},
    div,
    prelude::FluentBuilder as _,
    px, relative, rgb, uniform_list,
};
use std::{cell::Cell, ops::Range, rc::Rc, sync::Arc};

pub(crate) struct DiffView {
    pub(crate) session: Entity<DiffSession>,
    tab: WeakEntity<Tab>,
    vim: Entity<VimSharedState>,
    // Remember the target while the command palette temporarily owns focus.
    active_side: Cell<Option<Side>>,
    editors: Option<Editors>,
    focus: FocusHandle,
    tree_focus: FocusHandle,
    pub(crate) body_focus: FocusHandle,
    pub(crate) tree_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub(crate) body_bounds: Rc<Cell<Bounds<Pixels>>>,
    tree: DiffTree,
    // The displayed file is independent of tree navigation/folder selection.
    selected_entry: Option<DiffEntry>,
    revision: u64,
    entries_revision: u64,
    request: u64,
    loading: bool,
    error: Option<String>,
    document: Option<Arc<DiffDocument>>,
    files_scroll: UniformListScrollHandle,
}

impl DiffView {
    pub(crate) fn new(
        session: Entity<DiffSession>,
        tab: WeakEntity<Tab>,
        vim: Entity<VimSharedState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe_in(&session, window, |this, _, window, cx| {
            if this.revision != this.session.read(cx).revision {
                this.sync(window, cx);
            }
            cx.notify();
        })
        .detach();
        let id = cx.entity_id();
        cx.on_release(move |this, cx| {
            this.session
                .update(cx, |session, cx| session.set_visible(id, false, cx));
        })
        .detach();
        let state = session.read(cx);
        let revision = state.revision;
        let entries_revision = state.entries_revision;
        let tree = DiffTree::new(&state.snapshot.entries);
        let selected_entry = tree.selected_entry().cloned();
        let mut this = Self {
            session,
            tab,
            vim,
            editors: None,
            active_side: Cell::new(None),
            focus: cx.focus_handle(),
            tree_focus: cx.focus_handle(),
            body_focus: cx.focus_handle(),
            tree_bounds: Rc::default(),
            body_bounds: Rc::default(),
            tree,
            selected_entry,
            revision,
            entries_revision,
            request: 0,
            loading: false,
            error: None,
            document: None,
            files_scroll: UniformListScrollHandle::new(),
        };
        this.load_selected(true, window, cx);
        this
    }

    pub(crate) fn focus(&self, window: &mut Window, cx: &mut App) {
        if self.active_side.get().is_some() {
            self.focus_body(window, cx);
        } else {
            self.focus_tree(window, cx);
        }
    }

    pub(crate) fn focus_tree(&self, window: &mut Window, cx: &mut App) {
        if !cx.global::<Mode>().is_overlay() {
            self.active_side.set(None);
            self.focus_region(&self.tree_focus, window, cx);
        }
    }

    pub(crate) fn focus_body(&self, window: &mut Window, cx: &mut App) {
        if cx.global::<Mode>().is_overlay() {
            return;
        }
        let side = self.active_side.get().unwrap_or_else(|| {
            if self
                .selected_entry
                .as_ref()
                .is_some_and(|e| e.new_path.is_none())
            {
                Side::Left
            } else {
                Side::Right
            }
        });
        self.active_side.set(Some(side));
        if let Some(file) = self.active_editor() {
            file.update(cx, |file, cx| file.focus(window, cx));
        } else {
            self.focus_region(&self.body_focus, window, cx);
        }
    }

    fn focus_region(&self, focus: &FocusHandle, window: &mut Window, cx: &mut App) {
        if !cx.global::<Mode>().is_overlay() {
            if *cx.global::<Mode>() != Mode::Normal {
                cx.set_global(Mode::Normal);
            }
            focus.focus(window, cx);
        }
    }

    pub(crate) fn set_visible(&self, visible: bool, cx: &mut Context<Self>) {
        let id = cx.entity_id();
        self.session
            .update(cx, |session, cx| session.set_visible(id, visible, cx));
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.session.read(cx);
        self.revision = state.revision;
        let mut reset_scroll = false;
        if self.entries_revision != state.entries_revision {
            self.entries_revision = state.entries_revision;
            let entries = &state.snapshot.entries;
            self.tree.refresh(entries);
            let retained = self
                .selected_entry
                .as_ref()
                .and_then(|selected| entries.iter().find(|entry| entry.same_file(selected)))
                .cloned();
            reset_scroll = retained.is_none();
            self.selected_entry = retained.or_else(|| {
                self.tree
                    .selected_entry()
                    .or_else(|| self.tree.first_entry())
                    .cloned()
            });
            self.scroll_to_selection();
        }
        self.load_selected(reset_scroll, window, cx);
    }

    fn load_selected(&mut self, reset_scroll: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.request += 1;
        self.error = None;
        let snapshot = self.session.read(cx).snapshot.clone();
        if reset_scroll {
            self.document = None;
            if self.body_focus.contains_focused(window, cx) {
                self.focus_region(&self.body_focus, window, cx);
            }
            self.editors = None;
        }
        let Some(entry) = self.selected_entry.clone() else {
            self.document = None;
            self.loading = false;
            cx.notify();
            return;
        };
        self.loading = true;
        let request = self.request;
        let revision = self.revision;
        let stamp = self.editors.as_ref().map(|editors| editors.stamp(cx));
        let loading = cx.background_spawn(async move { git::load_document(&snapshot, &entry) });
        cx.spawn_in(window, async move |this, cx| {
            let result = loading.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.request != request || this.session.read(cx).revision != revision {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(document) => this.show_document(document, stamp, window, cx),
                    Err(error) => {
                        this.editors = None;
                        this.document = None;
                        this.error = Some(format!("{error:#}"));
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn scroll_to_selection(&self) {
        if self.tree.len() > 0 {
            self.files_scroll
                .scroll_to_item(self.tree.selected, ScrollStrategy::Nearest);
        }
    }

    fn tree_action(&mut self, action: TreeAction, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(entry) = self.tree.apply(action)
            && self.selected_entry.as_ref() != Some(&entry)
        {
            self.selected_entry = Some(entry);
            self.load_selected(true, window, cx);
        }
        self.scroll_to_selection();
        cx.notify();
    }

    pub(crate) fn update_index(
        &mut self,
        action: IndexAction,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let entry = self
            .selected_entry
            .clone()
            .ok_or_else(|| anyhow::anyhow!("Select a changed file first"))?;
        if matches!(action, IndexAction::Stage)
            && let Some(editors) = &self.editors
        {
            let buffer = editors.right.read(cx).buffer.read(cx);
            anyhow::ensure!(
                !buffer.dirty() && !buffer.saving,
                "Save the file with :w before staging"
            );
        }
        self.session
            .update(cx, |session, cx| session.update_index(entry, action, cx))
    }

    pub(crate) fn scroll_to_edge(&self, bottom: bool, cx: &mut Context<Self>) {
        if let Some(editors) = &self.editors {
            editors.right.update(cx, |file, cx| {
                let surface = &mut file.surface;
                surface.scroll.y = if bottom {
                    -surface.max_scroll_y(surface.text_bounds.size.height)
                } else {
                    px(0.)
                };
                cx.notify();
            });
        }
    }

    pub(crate) fn key(
        &mut self,
        key: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::keymap::{ScrollNav, ScrollOpts};

        if *cx.global::<Mode>() != Mode::Normal || key.modifiers.alt || key.modifiers.platform {
            return false;
        }
        if let Some(file) = self.active_editor() {
            if key.key == "tab" && !key.modifiers.control && !file.read(cx).pending() {
                self.active_side.set(Some(match self.active_side.get() {
                    Some(Side::Left) => Side::Right,
                    _ => Side::Left,
                }));
                self.focus_body(window, cx);
                return true;
            }
            return false;
        }
        let body_focused = self.body_focus.contains_focused(window, cx);
        if let Some(nav) = ScrollNav::from_keystroke(
            key,
            ScrollOpts {
                jk: body_focused,
                arrows: body_focused,
                ctrl_udbf: true,
                pages: true,
                home_end: false,
                shift_g: false,
            },
        ) {
            if let Some(editors) = &self.editors {
                editors.right.update(cx, |file, cx| {
                    let surface = &mut file.surface;
                    let height = surface.text_bounds.size.height;
                    surface.scroll.y += match nav {
                        ScrollNav::LineUp => surface.line_height,
                        ScrollNav::LineDown => -surface.line_height,
                        ScrollNav::HalfUp => height * 0.5,
                        ScrollNav::HalfDown => -(height * 0.5),
                        ScrollNav::PageUp => height * 0.9,
                        ScrollNav::PageDown => -(height * 0.9),
                        ScrollNav::Top | ScrollNav::Bottom => return,
                    };
                    surface.clamp_scroll(surface.text_bounds.size);
                    cx.notify();
                });
            }
            return true;
        }
        if key.modifiers.control || key.modifiers.shift {
            return false;
        }
        match text_key(key) {
            "j" | "down" if !body_focused => self.tree_action(TreeAction::Down, window, cx),
            "k" | "up" if !body_focused => self.tree_action(TreeAction::Up, window, cx),
            "enter" if !body_focused => self.tree_action(TreeAction::Open, window, cx),
            "h" | "left" if !body_focused => self.tree_action(TreeAction::Collapse, window, cx),
            "l" | "right" if !body_focused => self.tree_action(TreeAction::Expand, window, cx),
            "r" => self.session.update(cx, |session, cx| session.refresh(cx)),
            _ => return false,
        }
        true
    }

    fn comment_line(&self, line: usize, side: Side, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(entry), Some(editors)) = (&self.selected_entry, &self.editors) else {
            return;
        };
        let buffer = editors.get(side).read(cx).buffer.read(cx);
        // Use the actual selected source, even while a new alignment is pending.
        let live = buffer.dirty().then(|| buffer.serialized());
        let text = live.as_deref().unwrap_or_else(|| buffer.saved_text());
        let target = review::Target::new(entry.clone(), side, line, text);
        let id = self
            .session
            .read(cx)
            .comments
            .iter()
            .find(|comment| comment.target == target)
            .map(|comment| comment.id);
        review_ui::edit(self.session.clone(), target, id, window, cx);
    }

    fn render_review(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.session.read(cx);
        let disabled = state.comments.is_empty() || state.submitting_review;
        let comments = state.comments.clone();
        div().flex_shrink_0().border_t_1().border_color(cx.theme().border)
            .child(div().id("review-comments").max_h(px(160.)).overflow_y_scroll()
                .children(comments.into_iter().map(|comment| {
                    let id = comment.id;
                    let target = comment.target.clone();
                    div().px_2().py_1().flex().items_center().gap_2()
                        .child(div().flex_1().min_w_0().truncate()
                            .child(format!("{} — {}", target.label(), comment.body)))
                        .child(Button::new(("edit-comment", id as usize)).label("Edit")
                            .disabled(state.submitting_review)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                review_ui::edit(this.session.clone(), target.clone(), Some(id), window, cx);
                            })))
                        .child(Button::new(("delete-comment", id as usize)).label("Remove")
                            .disabled(state.submitting_review)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.session.update(cx, |session, cx| {
                                    if !session.submitting_review {
                                        session.comments.retain(|comment| comment.id != id);
                                        cx.notify();
                                    }
                                });
                            })))
                })))
            .child(div().px_2().py_1().flex().items_center().gap_2()
                .child(div().flex_1().child(format!("{} comments · Click a line number to comment", state.comments.len())))
                .child(Button::new("review-to-pi").label("Send to pi").disabled(disabled)
                    .on_click(cx.listener(|this, _, _, cx| {
                        let state = this.session.read(cx);
                        if !state.comments.is_empty() && !state.submitting_review {
                            let text = format!("Please address these code review comments. Paths are relative to {}. Line numbers refer to the reviewed snapshots; verify the current source before making changes.\n\n{}", state.snapshot.root.display(), review::markdown(&state.comments));
                            cx.emit(ReviewToPi(text));
                        }
                    })))
                .child(Button::new("review-to-github").label(if state.submitting_review { "Submitting…" } else { "GitHub review…" }).disabled(disabled)
                    .on_click(cx.listener(|this, _, window, cx| review_ui::confirm_submit(this.session.clone(), window, cx)))))
    }

    fn render_files(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let bounds = self.tree_bounds.clone();
        div()
            .id("diff-file-tree")
            .role(Role::Tree)
            .aria_label("Changed files")
            .track_focus(&self.tree_focus)
            .on_prepaint(move |rect, _, _| bounds.set(rect))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.focus_tree(window, cx);
                    cx.notify();
                }),
            )
            .w(px(260.))
            .max_w(relative(0.35))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(cx.theme().border)
            .child(div().px_2().py_2().child("Changes"))
            .child(
                uniform_list(
                    "diff-files",
                    self.tree.len(),
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        range
                            .map(|index| {
                                let item = this.tree.item(index);
                                let expanded = this.tree.is_expanded(item);
                                let icon = if item.is_folder() {
                                    if expanded { "▾ " } else { "▸ " }
                                } else {
                                    "  "
                                };
                                div()
                                    .id(("diff-file", index))
                                    .role(Role::TreeItem)
                                    .aria_label(item.description())
                                    .aria_selected(index == this.tree.selected)
                                    .test_support()
                                    .when(item.is_folder(), |row| row.aria_expanded(expanded))
                                    .h(px(24.))
                                    .w_full()
                                    .pl(px(8. + item.depth() as f32 * 14.))
                                    .pr_2()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .overflow_hidden()
                                    .cursor_pointer()
                                    .when(index == this.tree.selected, |row| {
                                        row.bg(cx.theme().accent)
                                            .text_color(cx.theme().accent_foreground)
                                    })
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .child(format!("{icon}{}", item.label())),
                                    )
                                    .when_some(item.entry(), |row, entry| {
                                        row.child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .child(entry.kind.label()),
                                        )
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if cx.global::<Mode>().is_overlay() {
                                            return;
                                        }
                                        this.focus_tree(window, cx);
                                        this.tree.select(index);
                                        this.tree_action(TreeAction::Open, window, cx);
                                    }))
                            })
                            .collect::<Vec<_>>()
                    }),
                )
                .track_scroll(&self.files_scroll)
                .flex_1()
                .min_h_0(),
            )
    }

    fn render_document(&self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        if let Some(error) = &self.error {
            return div().p_4().child(error.clone()).into_any_element();
        }
        let Some(doc) = &self.document else {
            let message = if self.loading {
                "Loading file…"
            } else if self.selected_entry.is_none() {
                "No changes in this comparison"
            } else {
                "Select a file"
            };
            return div()
                .p_4()
                .text_color(cx.theme().muted_foreground)
                .child(message)
                .into_any_element();
        };
        let section = self.selected_entry.as_ref().map(|e| e.section);
        let state = self.session.read(cx);
        let (before_label, mut after_label) = match &state.snapshot.source {
            DiffSource::PullRequest { merge_base_oid, .. } => (
                format!("Merge base {}", &merge_base_oid[..8]),
                "Working tree".to_owned(),
            ),
            _ if section == Some(DiffSection::Staged) => ("HEAD".into(), "Index".into()),
            _ => ("Index".into(), "Working tree".into()),
        };
        if let Some(editors) = &self.editors {
            let right = editors.right.read(cx);
            let buffer = right.buffer.read(cx);
            after_label.push_str(if right.read_only() {
                " · Read-only"
            } else if buffer.saving {
                " · Saving…"
            } else if buffer.disk_state != DiskState::Current {
                " · Changed on disk"
            } else if buffer.dirty() {
                " · Modified"
            } else {
                " · Saved"
            });
        }
        let header = |label: String, version: &FileVersion| {
            div()
                .w_1_2()
                .min_w_0()
                .px_2()
                .py_1()
                .child(div().text_sm().truncate().child(label))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(version.description()),
                )
        };
        let mut content = div().size_full().flex().flex_col().child(
            div()
                .flex()
                .flex_shrink_0()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(header(format!("{before_label} · Read-only"), &doc.before))
                .child(header(after_label, &doc.after)),
        );
        if let Some(editors) = &self.editors {
            content = content.child(
                div()
                    .id("diff-lines")
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        div()
                            .w_1_2()
                            .min_w_0()
                            .h_full()
                            .border_r_1()
                            .border_color(cx.theme().border)
                            .child(editors.left.clone()),
                    )
                    .child(
                        div()
                            .w_1_2()
                            .min_w_0()
                            .h_full()
                            .child(editors.right.clone()),
                    ),
            );
        } else {
            content = content.child(
                div()
                    .p_4()
                    .text_color(cx.theme().muted_foreground)
                    .child("Non-text content — metadata shown above"),
            );
        }
        content.into_any_element()
    }
}

impl EventEmitter<ReviewToPi> for DiffView {}
impl EventEmitter<VimEvent> for DiffView {}

impl Focusable for DiffView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for DiffView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body_bounds = self.body_bounds.clone();
        let state = self.session.read(cx);
        let label = state.label();
        let pending = state.pending.or(self.loading.then_some("Loading file…"));
        let error = state.error.clone();
        let source = match &state.snapshot.source {
            DiffSource::Local(_) => state.snapshot.root.display().to_string(),
            DiffSource::PullRequest { merge_base_oid, .. } => format!(
                "{} · merge base {} · working tree",
                state.snapshot.root.display(),
                &merge_base_oid[..8]
            ),
        };
        let path = self
            .selected_entry
            .as_ref()
            .map(DiffEntry::label)
            .unwrap_or_default();
        div().id("diff-view").role(Role::Group).aria_label(label.clone()).track_focus(&self.focus)
            .size_full().min_w_0().min_h_0().flex().flex_col().overflow_hidden()
            .bg(cx.theme().background).text_color(cx.theme().foreground)
            .font_family(cx.theme().mono_font_family.clone()).text_size(px(12.))
            .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| this.focus(window, cx)))
            .child(div().px_2().py_1().flex_shrink_0().border_b_1().border_color(cx.theme().border)
                .child(format!("{label}{}", pending.map_or(String::new(), |s| format!(" · {s}"))))
                .child(div().text_xs().text_color(cx.theme().muted_foreground).truncate().child(source)))
            .when_some(error, |view, error| view.child(div().p_2().text_color(rgb(0xcf3636)).child(error)))
            .child(div().flex_1().min_h_0().w_full().flex()
                .child(self.render_files(cx))
                .child(div().id("diff-body").role(Role::Group).aria_label("Diff content")
                    .track_focus(&self.body_focus)
                    .on_prepaint(move |rect, _, _| body_bounds.set(rect))
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _, window, cx| {
                        this.focus_body(window, cx);
                        cx.notify();
                    }))
                    .flex_1().min_w_0().h_full().flex().flex_col()
                    .child(div().px_2().py_1().flex_shrink_0().truncate().child(path))
                    .child(div().flex_1().min_h_0().child(self.render_document(cx)))))
            .child(self.render_review(cx))
            .child(div().px_2().py_1().flex_shrink_0().border_t_1().border_color(cx.theme().border)
                .text_xs().text_color(cx.theme().muted_foreground).truncate()
                .child(if let Some(file) = self.active_editor() {
                    let file = file.read(cx);
                    let edits = if file.read_only() { "" } else { " · Ctrl+V paste · :w save" };
                    format!("{} · Tab switch side · sh tree · Ctrl+C copy{edits} · :stage / :unstage", file.mode().label())
                } else {
                    "j/k select · Enter open · h/l tree · sl focus diff · r refresh · :stage / :unstage".into()
                }))
    }
}
