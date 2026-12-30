use crate::{
    agent::{AgentError, AgentKind, ChatStart, OpenedChat},
    chat::ChatSession,
    diff::{DiffRequest, IndexAction, LocalFilter},
    file_browser::{self, FileTree, OpenFile},
    file_buffer::FileBuffer,
    mode::Mode,
    pane::{Pane, PaneActivated, PaneContent},
};
use gpui_kit::{
    App, AppContext as _, Axis, Bounds, Context, Entity, EntityId, EventEmitter, Focusable as _,
    InteractiveElement as _, IntoElement, Keystroke, ParentElement as _, Pixels, Render, Role,
    ScrollHandle, StatefulInteractiveElement as _, Styled as _, Window,
    base::Placement,
    canvas,
    component::{
        ActiveTheme as _, WindowExt as _,
        button::Button,
        dialog::DialogEntrance,
        dock::{
            DockArea, DockLayout, DockPlacement, InsertTarget, NodeId, PaneNode, PaneRef, PanelId,
            panel_handle,
        },
        notification::Notification,
    },
    div, outline,
    prelude::FluentBuilder as _,
    px, relative,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
mod dock;
mod edits;
mod focus;
mod items;
mod pane_picker;
mod model;
mod picker;
mod resume;
mod terminal;
mod vim;
mod window;
use focus::FocusTarget;
use items::OpenItem;
pub(crate) use items::WipeMode;
pub(crate) use resume::default_session_lister;
pub(crate) use window::WorkspaceWindow;

pub(crate) type AgentConnector = Arc<
    dyn Fn(
            AgentKind,
            &Path,
            &crate::devshell::WorkspaceEnv,
            ChatStart,
        ) -> Result<OpenedChat, AgentError>
        + Send
        + Sync,
>;

pub(crate) type SessionLister = Arc<
    dyn Fn(
            AgentKind,
            PathBuf,
            Arc<crate::devshell::WorkspaceEnv>,
            &mut App,
        ) -> gpui_kit::Task<anyhow::Result<Vec<crate::agent::SavedSession>>>
        + Send
        + Sync,
>;

/// One independent editing context inside a directory-scoped workspace.
pub(crate) struct Tab {
    root: PathBuf,
    devshell: Arc<crate::devshell::WorkspaceEnv>,
    visible: bool,
    watches: Entity<crate::file_watch::FileWatches>,
    lsp: Entity<crate::lsp::LspWorkspace>,
    vim: Entity<crate::file_view::VimSharedState>,
    items: Vec<OpenItem>,
    diff_previews: Vec<gpui_kit::WeakEntity<FileBuffer>>,
    item_scroll: ScrollHandle,
    panes: Vec<Entity<Pane>>,
    active: usize,
    dock: Entity<DockArea>,
    connect: AgentConnector,
    list_sessions: SessionLister,
    tree: Option<Entity<FileTree>>,
    tree_visible: bool,
    pane_picker: Option<pane_picker::PanePicker>,
    pending: crate::keymap::PendingKeys,
    pending_close: Option<gpui_kit::Subscription>,
    previous_pane: Option<EntityId>,
}

#[derive(Clone, Copy)]
enum WorkspaceCmd {
    SplitBottom,
    SplitRight,
    FocusLeft,
    FocusBottom,
    FocusTop,
    FocusRight,
    FileFinder,
    ToggleTree,
    Workspaces,
    Tabs,
    CloseWorkspace,
    CloseTab,
    DiffLocalAll,
    DiffPullRequest,
    DiffLocalStaged,
    DiffLocalUnstaged,
    DiffStage,
    DiffUnstage,
}

const WORKSPACE_CHORDS: &[(&[crate::keymap::Key], WorkspaceCmd)] = {
    use crate::keymap::Key;
    &[
        (&[Key::plain('s'), Key::plain('s')], WorkspaceCmd::SplitBottom),
        (&[Key::plain('s'), Key::plain('v')], WorkspaceCmd::SplitRight),
        (&[Key::plain('s'), Key::plain('h')], WorkspaceCmd::FocusLeft),
        (&[Key::plain('s'), Key::plain('j')], WorkspaceCmd::FocusBottom),
        (&[Key::plain('s'), Key::plain('k')], WorkspaceCmd::FocusTop),
        (&[Key::plain('s'), Key::plain('l')], WorkspaceCmd::FocusRight),
        (&[Key::plain('\\'), Key::plain('f'), Key::plain('f')], WorkspaceCmd::FileFinder),
        (&[Key::plain('\\'), Key::plain('f'), Key::plain('e')], WorkspaceCmd::ToggleTree),
        (&[Key::plain('\\'), Key::plain('w'), Key::plain('w')], WorkspaceCmd::Workspaces),
        (&[Key::plain('\\'), Key::plain('t'), Key::plain('t')], WorkspaceCmd::Tabs),
        (&[Key::plain('\\'), Key::plain('w'), Key::plain('d')], WorkspaceCmd::CloseWorkspace),
        (&[Key::plain('\\'), Key::plain('t'), Key::plain('d')], WorkspaceCmd::CloseTab),
        (&[Key::plain('\\'), Key::plain('g'), Key::plain('d')], WorkspaceCmd::DiffLocalAll),
        (&[Key::plain('\\'), Key::plain('g'), Key::plain('p')], WorkspaceCmd::DiffPullRequest),
        (&[Key::plain('\\'), Key::plain('g'), Key::plain('i')], WorkspaceCmd::DiffLocalStaged),
        (&[Key::plain('\\'), Key::plain('g'), Key::plain('w')], WorkspaceCmd::DiffLocalUnstaged),
        (&[Key::plain('\\'), Key::plain('g'), Key::plain('s')], WorkspaceCmd::DiffStage),
        (&[Key::plain('\\'), Key::plain('g'), Key::plain('u')], WorkspaceCmd::DiffUnstage),
    ]
};

#[derive(Clone)]
enum TabAction {
    Workspaces,
    Tabs,
    CloseWorkspace,
    CloseTab,
    OpenDiff(DiffRequest),
    Vim(crate::file_view::VimEvent),
}
impl EventEmitter<TabAction> for Tab {}

impl Tab {
    pub(crate) fn new(
        root: PathBuf,
        devshell: Arc<crate::devshell::WorkspaceEnv>,
        connect: AgentConnector,
        list_sessions: SessionLister,
        watches: Entity<crate::file_watch::FileWatches>,
        vim: Entity<crate::file_view::VimSharedState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe_global::<Mode>(|this, cx| {
            let mode = *cx.global::<Mode>();
            if mode != Mode::Normal {
                this.pending.clear();
            }
            if mode != Mode::PanePicker && this.pane_picker.take().is_some() {
                cx.notify();
            }
        })
        .detach();
        let dock = dock::new(window, cx);
        let lsp =
            cx.new(|cx| crate::lsp::LspWorkspace::new(root.clone(), devshell.clone(), window, cx));
        let mut workspace = Self {
            root,
            devshell,
            visible: false,
            watches,
            lsp,
            vim,
            items: Vec::new(),
            diff_previews: Vec::new(),
            item_scroll: ScrollHandle::new(),
            panes: Vec::new(),
            active: 0,
            dock,
            connect,
            list_sessions,
            tree: None,
            tree_visible: false,
            pane_picker: None,
            pending: crate::keymap::PendingKeys::default(),
            pending_close: None,
            previous_pane: None,
        };
        let pane = workspace.add_pane(window, cx);
        workspace.dock.update(cx, |dock, cx| {
            dock.set_center(
                DockLayout::tabs().panel_view(panel_handle(pane), cx),
                window,
                cx,
            );
        });
        workspace
    }

    fn add_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<Pane> {
        let pane = cx.new(Pane::new);
        let id = pane.entity_id();
        cx.on_focus_in(&pane.focus_handle(cx), window, move |this, _, cx| {
            this.activate_pane(id, cx)
        })
        .detach();
        cx.subscribe(&pane, |this, pane, _: &PaneActivated, cx| {
            this.activate_pane(pane.entity_id(), cx)
        })
        .detach();
        cx.subscribe_in(
            &pane,
            window,
            |this, pane, event: &crate::file_view::Navigate, window, cx| {
                if !this.visible || this.panes.get(this.active) != Some(pane) {
                    return;
                }
                match crate::lsp::language::path(&event.uri) {
                    Ok(path) => this.open_file_at(
                        pane.entity_id(),
                        path,
                        Some((event.position, event.encoding, false)),
                        true,
                        window,
                        cx,
                    ),
                    Err(error) => {
                        window.push_notification(Notification::error(format!("LSP: {error:#}")), cx)
                    }
                }
            },
        )
        .detach();
        cx.subscribe(
            &pane,
            |this, pane, event: &crate::file_view::VimEvent, cx| {
                if this.visible && this.panes.get(this.active) == Some(&pane) {
                    cx.emit(TabAction::Vim(event.clone()));
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &pane,
            window,
            |this, pane, event: &crate::diff::ReviewToPi, window, cx| {
                if this.visible && this.panes.get(this.active) == Some(&pane) {
                    this.start_chat(
                        pane.entity_id(),
                        AgentKind::Pi,
                        ChatStart::New,
                        Some(event.0.clone()),
                        true,
                        window,
                        cx,
                    );
                }
            },
        )
        .detach();
        cx.subscribe_in(
            &pane,
            window,
            |this, pane, event: &crate::markdown::OpenLink, window, cx| {
                if this.visible {
                    this.open_link(pane.entity_id(), event, window, cx);
                }
            },
        )
        .detach();
        self.panes.push(pane.clone());
        pane
    }

    fn activate_pane(&mut self, id: EntityId, cx: &mut Context<Self>) {
        if !self.visible {
            return;
        }
        if let Some(index) = self.panes.iter().position(|pane| pane.entity_id() == id) {
            self.pending.clear();
            if self.active != index {
                self.previous_pane = Some(self.panes[self.active].entity_id());
                self.active = index;
                if !cx.global::<Mode>().is_overlay() {
                    let mode = self.panes[index]
                        .read(cx)
                        .editor(cx)
                        .map_or(Mode::Normal, |view| view.read(cx).mode());
                    cx.set_global(mode);
                }
                self.reveal_active_item(cx);
            }
            cx.notify();
        }
    }

    pub(crate) fn focus_active(&self, window: &mut Window, cx: &mut App) {
        if !self.visible {
            return;
        }
        self.reveal_active_item(cx);
        self.panes[self.active].update(cx, |pane, cx| pane.focus_content(window, cx));
    }

    pub(crate) fn close_active_pane(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let id = self.panes[self.active].entity_id();
        self.close_pane_by_id(id, window, cx)
    }

    fn close_pane_by_id(
        &mut self,
        pane_id: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        if self.panes.len() == 1 {
            anyhow::bail!("Cannot close the last pane.");
        }
        let Some(index) = self
            .panes
            .iter()
            .position(|pane| pane.entity_id() == pane_id)
        else {
            return Ok(());
        };
        let pane = self.panes.remove(index);
        let closed_axis = self
            .dock
            .read(cx)
            .layout(DockPlacement::Center)
            .and_then(|tree| {
                let target = tree.find_panel_node(PanelId::from(pane.entity_id()))?;
                let mut parent_axis = None;
                tree.root().walk(&mut |node| {
                    if let PaneRef::Split { axis, children, .. } = node.kind()
                        && children.iter().any(|child| child.id() == target)
                    {
                        parent_axis = Some(axis);
                    }
                });
                parent_axis
            });
        pane.update(cx, |pane, cx| pane.set_content_visible(false, cx));
        if index < self.active {
            self.active -= 1;
        }
        self.active = self.active.min(self.panes.len() - 1);
        self.dock
            .update(cx, |dock, cx| dock.remove_panel(pane, window, cx));
        if let Some(axis) = closed_axis {
            self.equalize_splits(Some(axis), window, cx);
        }
        self.focus_active(window, cx);
        cx.notify();
        Ok(())
    }

    fn split(&mut self, placement: Placement, window: &mut Window, cx: &mut Context<Self>) {
        let source = &self.panes[self.active];
        let node = self
            .dock
            .read(cx)
            .layout(DockPlacement::Center)
            .and_then(|tree| tree.find_panel_node(PanelId::from(source.entity_id())));
        let Some(node) = node else {
            return;
        };
        let pane = self.add_pane(window, cx);
        self.dock.update(cx, |dock, cx| {
            dock.add_panel_view(
                panel_handle(pane.clone()),
                DockPlacement::Center,
                None,
                window,
                cx,
            );
            dock.move_panel(
                PanelId::from(pane.entity_id()),
                InsertTarget::Split {
                    node,
                    placement,
                    size: None,
                },
                window,
                cx,
            );
        });
        self.equalize_splits(Some(placement.axis()), window, cx);
        self.previous_pane = Some(self.panes[self.active].entity_id());
        self.active = self.panes.len() - 1;
        cx.set_global(Mode::Normal);
        self.focus_active(window, cx);
        cx.notify();
    }

    /// Match Neovim's `equalalways` sizing along `target_axis` (or both axes
    /// when `None`), weighting each split slot by its subtree leaf span.
    pub(super) fn equalize_splits(
        &mut self,
        target_axis: Option<Axis>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(tree), dock_size) = ({
            let dock = self.dock.read(cx);
            (
                dock.layout(DockPlacement::Center).cloned(),
                dock.bounds().size,
            )
        }) else {
            return;
        };
        let viewport = window.viewport_size();
        let root_width = if dock_size.width > px(0.) {
            f32::from(dock_size.width)
        } else {
            f32::from(viewport.width).max(240.)
        };
        let root_height = if dock_size.height > px(0.) {
            f32::from(dock_size.height)
        } else {
            f32::from(viewport.height).max(240.)
        };

        fn leaf_span(node: &PaneNode, target: Axis) -> usize {
            match node.kind() {
                PaneRef::Tabs { panels, .. } => usize::from(!panels.is_empty()),
                PaneRef::Split { axis, children, .. } => {
                    if axis == target {
                        children.iter().map(|child| leaf_span(child, target)).sum()
                    } else {
                        children
                            .iter()
                            .map(|child| leaf_span(child, target))
                            .max()
                            .unwrap_or(0)
                    }
                }
            }
        }

        fn collect(
            node: &PaneNode,
            width: f32,
            height: f32,
            target_axis: Option<Axis>,
            changes: &mut Vec<(NodeId, Vec<Pixels>)>,
        ) {
            let PaneRef::Split { axis, children, .. } = node.kind() else {
                return;
            };
            if children.is_empty() {
                return;
            }
            if children.len() == 1 {
                collect(&children[0], width, height, target_axis, changes);
                return;
            }
            if target_axis.is_none_or(|target| target == axis) {
                let total = if axis == Axis::Horizontal {
                    width
                } else {
                    height
                };
                let spans: Vec<f32> = children
                    .iter()
                    .map(|child| leaf_span(child, axis).max(1) as f32)
                    .collect();
                let span_sum: f32 = spans.iter().sum();
                let sizes: Vec<f32> = spans
                    .iter()
                    .map(|span| total * (*span / span_sum))
                    .collect();
                changes.push((node.id(), sizes.iter().copied().map(px).collect()));
                for (child, size) in children.iter().zip(sizes) {
                    let (child_w, child_h) = if axis == Axis::Horizontal {
                        (size, height)
                    } else {
                        (width, size)
                    };
                    collect(child, child_w, child_h, target_axis, changes);
                }
            } else {
                for child in children {
                    collect(child, width, height, target_axis, changes);
                }
            }
        }

        let mut changes = Vec::new();
        collect(
            tree.root(),
            root_width,
            root_height,
            target_axis,
            &mut changes,
        );
        if !changes.is_empty() {
            self.dock.update(cx, |dock, cx| {
                for (id, sizes) in changes {
                    dock.set_split_sizes(id, sizes, window, cx);
                }
            });
        }
    }

    pub(crate) fn show_chat(
        &mut self,
        kind: AgentKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.panes[self.active]
            .read(cx)
            .session(cx)
            .is_some_and(|session| session.read(cx).kind == kind)
        {
            return;
        }
        self.start_chat(
            self.panes[self.active].entity_id(),
            kind,
            ChatStart::New,
            None,
            false,
            window,
            cx,
        );
    }

    pub(crate) fn request_new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.panes[self.active]
            .read(cx)
            .session(cx)
            .filter(|session| session.read(cx).is_running())
        else {
            self.new_chat(window, cx);
            return;
        };
        let target = session.entity_id();
        let owner = cx.entity().downgrade();
        window.close_dialog(cx);
        cx.set_global(Mode::Confirm);
        window.open_alert_dialog(cx, move |dialog, _, _| {
            let owner = owner.clone();
            dialog
                .centered()
                .entrance(DialogEntrance::None)
                .confirm()
                .title("Start a new session?")
                .description(
                    "The current session is still running. Stop it and start a new session?",
                )
                .ok_text("Stop and start new")
                .on_close(|_, _, cx| cx.set_global(Mode::Normal))
                .on_ok(move |_, window, cx| {
                    let _ = owner.update(cx, |tab, cx| {
                        let current = tab.panes[tab.active].read(cx).item_id(cx);
                        if tab.visible && current == Some(target) {
                            tab.new_chat(window, cx);
                        }
                    });
                    true
                })
        });
    }

    pub(crate) fn new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let kind = self.panes[self.active]
            .read(cx)
            .session(cx)
            .map(|session| session.read(cx).kind)
            .unwrap_or(AgentKind::Pi);
        self.start_chat(
            self.panes[self.active].entity_id(),
            kind,
            ChatStart::New,
            None,
            true,
            window,
            cx,
        );
    }

    fn next_chat_number(&self, kind: AgentKind, excluding: Option<EntityId>, cx: &App) -> usize {
        self.items
            .iter()
            .filter_map(|item| match item {
                OpenItem::Chat(session)
                    if Some(session.entity_id()) != excluding && session.read(cx).kind == kind =>
                {
                    Some(session.read(cx).number)
                }
                _ => None,
            })
            .max()
            .unwrap_or(0)
            + 1
    }

    fn start_chat(
        &mut self,
        pane_id: EntityId,
        kind: AgentKind,
        start: ChatStart,
        prompt: Option<String>,
        replace_existing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self
            .panes
            .iter()
            .find(|pane| pane.entity_id() == pane_id)
            .cloned()
        else {
            return;
        };
        // A pending replacement must not keep a wiped session and its connection alive.
        let session = replace_existing
            .then(|| pane.read(cx).session(cx).map(|session| session.downgrade()))
            .flatten();
        let request = pane.update(cx, |pane, _| {
            pane.request += 1;
            pane.request
        });
        let root = self.root.clone();
        let devshell = self.devshell.clone();
        let connect = self.connect.clone();
        let new_session = matches!(start, ChatStart::New);
        let connecting = cx.background_spawn(async move { connect(kind, &root, &devshell, start) });
        cx.spawn_in(window, async move |this, cx| {
            let result = connecting.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(pane) = this
                    .panes
                    .iter()
                    .find(|pane| pane.entity_id() == pane_id && pane.read(cx).request == request)
                    .cloned()
                else {
                    return;
                };
                let prompt_sent = prompt.is_some();
                let result = result.and_then(|opened| {
                    if let Some(text) = prompt {
                        opened
                            .agent
                            .command_sender()
                            .try_send(crate::agent::AgentCommand::Prompt(
                                crate::agent::PromptRequest { text },
                            ))
                            .map_err(|_| anyhow::anyhow!(kind.disconnected_message()))?;
                    }
                    Ok(opened)
                });
                match (result, session) {
                    (Ok(opened), Some(session)) => {
                        if let Some(session) = session.upgrade() {
                            let number = if session.read(cx).kind == kind {
                                session.read(cx).number
                            } else {
                                this.next_chat_number(kind, Some(session.entity_id()), cx)
                            };
                            session.update(cx, |session, cx| {
                                session.replace(
                                    opened,
                                    kind,
                                    number,
                                    prompt_sent,
                                    new_session,
                                    window,
                                    cx,
                                )
                            });
                        }
                    }
                    (Ok(opened), None) => {
                        let number = this.next_chat_number(kind, None, cx);
                        let session = cx.new(|cx| {
                            ChatSession::new(
                                opened,
                                kind,
                                number,
                                prompt_sent,
                                new_session,
                                window,
                                cx,
                            )
                        });
                        let id = this.register_item(OpenItem::Chat(session), cx);
                        this.show_item(pane.entity_id(), id, window, cx);
                    }
                    (Err(error), _) => {
                        window.push_notification(Notification::error(format!("{error:#}")), cx)
                    }
                }
            });
        })
        .detach();
    }

    fn open_link(
        &mut self,
        source_pane: EntityId,
        link: &crate::markdown::OpenLink,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) =
            crate::markdown::resolve_workspace_link(&link.url, &link.base, &self.root)
        else {
            cx.open_url(&link.url);
            return;
        };
        if let Some(file) = self
            .panes
            .iter()
            .find(|pane| pane.entity_id() == source_pane)
            .and_then(|pane| pane.read(cx).file())
        {
            file.update(cx, |file, cx| file.close_documentation(window, cx));
        }
        let target_pane = self.link_target_pane(source_pane, window, cx);
        self.activate_pane(target_pane, cx);
        cx.set_global(Mode::Normal);
        let location = target
            .position
            .map(|position| (position, crate::lsp::language::Encoding::Utf32, false));
        self.open_file_at(target_pane, target.path, location, true, window, cx);
    }

    fn link_target_pane(
        &mut self,
        source_pane: EntityId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> EntityId {
        let is_chat = self
            .panes
            .iter()
            .find(|pane| pane.entity_id() == source_pane)
            .is_some_and(|pane| matches!(pane.read(cx).content, PaneContent::Chat(_)));
        if !is_chat {
            return source_pane;
        }
        if self.panes.len() == 1 {
            self.activate_pane(source_pane, cx);
            self.split(Placement::Right, window, cx);
            return self.panes[self.active].entity_id();
        }
        let is_document_slot = |pane: &Entity<Pane>| {
            matches!(
                pane.read(cx).content,
                PaneContent::File(_) | PaneContent::Plain | PaneContent::Media(_)
            )
        };
        if let Some(prev) = self.previous_pane
            && prev != source_pane
            && self
                .panes
                .iter()
                .find(|pane| pane.entity_id() == prev)
                .is_some_and(is_document_slot)
        {
            return prev;
        }
        if let Some(pane) = self
            .panes
            .iter()
            .find(|pane| pane.entity_id() != source_pane && is_document_slot(pane))
        {
            return pane.entity_id();
        }
        if let Some(prev) = self.previous_pane
            && prev != source_pane
            && self.panes.iter().any(|pane| pane.entity_id() == prev)
        {
            return prev;
        }
        self.panes
            .iter()
            .find(|pane| pane.entity_id() != source_pane)
            .map(|pane| pane.entity_id())
            .unwrap_or(source_pane)
    }

    fn open_file_at(
        &mut self,
        pane_id: EntityId,
        path: PathBuf,
        location: Option<(lsp_types::Position, crate::lsp::language::Encoding, bool)>,
        record_jump: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pane) = self
            .panes
            .iter()
            .find(|pane| pane.entity_id() == pane_id)
            .cloned()
        else {
            return;
        };
        if record_jump && let Some(file) = pane.read(cx).file() {
            file.update(cx, |file, cx| file.remember_jump(cx));
        }
        let request = pane.update(cx, |pane, _| {
            pane.request += 1;
            pane.request
        });
        if self.vim.read(cx).macros.running {
            self.vim.update(cx, |vim, _| vim.macros.waiting = true);
        }
        // Resolve aliases before looking up unsaved documents. Never reload an existing buffer.
        let canonical = match path.canonicalize() {
            Ok(path) => path,
            Err(error) => {
                self.vim.update(cx, |vim, _| vim.macros.stop());
                window.push_notification(
                    Notification::error(format!("Cannot open {}: {error}", path.display())),
                    cx,
                );
                return;
            }
        };
        if let Some(buffer) = self.find_buffer(&canonical, cx) {
            self.retain_file(&buffer, window, cx);
            self.vim.update(cx, |vim, _| vim.macros.waiting = false);
            self.show_item(pane_id, buffer.entity_id(), window, cx);
            let activate = self.visible
                && self.panes[self.active] == pane
                && !cx.global::<Mode>().is_overlay();
            pane.update(cx, |pane, cx| {
                if let Some((position, encoding, linewise)) = location
                    && let Some(file) = pane.file()
                {
                    file.update(cx, |file, cx| {
                        file.jump_to(position, encoding, linewise, activate, window, cx)
                    });
                }
            });
            return;
        }
        if location.is_none()
            && let Some(kind) = crate::media::classify_file(&path)
                .or_else(|| crate::media::classify_file(&canonical))
        {
            let source = crate::media::MediaSource::File(canonical);
            let existing = self.items.iter().find_map(|item| match item {
                OpenItem::Media(session) if session.read(cx).source == source => {
                    Some(session.clone())
                }
                _ => None,
            });
            let session = existing.unwrap_or_else(|| {
                let session = cx.new(|cx| crate::media::MediaSession::new(kind, source, cx));
                self.register_item(OpenItem::Media(session.clone()), cx);
                session
            });
            self.show_item(pane_id, session.entity_id(), window, cx);
            return;
        }
        let loading = cx.background_spawn(async move { FileBuffer::load(&canonical) });
        cx.spawn_in(window, async move |this, cx| {
            let result = loading.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.vim.update(cx, |vim, _| vim.macros.waiting = false);
                let Some(pane) = this
                    .panes
                    .iter()
                    .find(|pane| pane.entity_id() == pane_id && pane.read(cx).request == request)
                    .cloned()
                else {
                    return;
                };
                match result {
                    Ok(document) => {
                        let buffer = this
                            .find_buffer(&document.path, cx)
                            .unwrap_or_else(|| cx.new(|_| document));
                        this.retain_file(&buffer, window, cx);
                        this.show_item(pane_id, buffer.entity_id(), window, cx);
                        let activate = this.visible
                            && this.panes[this.active] == pane
                            && !cx.global::<Mode>().is_overlay();
                        pane.update(cx, |pane, cx| {
                            if let Some((position, encoding, linewise)) = location
                                && let Some(file) = pane.file()
                            {
                                file.update(cx, |file, cx| {
                                    file.jump_to(position, encoding, linewise, activate, window, cx)
                                });
                            }
                        });
                    }
                    Err(error) => {
                        this.vim.update(cx, |vim, _| vim.macros.stop());
                        window.push_notification(Notification::error(format!("{error:#}")), cx);
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn update_diff_index(
        &mut self,
        action: IndexAction,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let view = self.panes[self.active].read(cx).diff().ok_or_else(|| {
            anyhow::anyhow!("This pane has no diff; open :diff and select a file first")
        })?;
        view.update(cx, |view, cx| view.update_index(action, cx))
    }

    pub(crate) fn toggle_markdown(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let file = self.panes[self.active]
            .read(cx)
            .file()
            .ok_or_else(|| anyhow::anyhow!("Select a Markdown file first"))?;
        file.update(cx, |file, cx| file.toggle_markdown(window, cx))
    }

    pub(crate) fn save_active(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let Some(file) = self.panes[self.active].read(cx).writable_editor(cx) else {
            anyhow::bail!("This pane has no file to save.");
        };
        file.update(cx, |file, cx| file.save(window, cx));
        Ok(())
    }

    pub(crate) fn save_and_close_active(
        &mut self,
        only_if_dirty: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let pane_id = self.panes[self.active].entity_id();
        let Some(file) = self.panes[self.active].read(cx).writable_editor(cx) else {
            anyhow::bail!("This pane has no file to save.");
        };
        let buffer = file.read(cx).buffer.clone();
        if only_if_dirty && !buffer.read(cx).dirty() {
            return self.close_pane_by_id(pane_id, window, cx);
        }
        let item_id = self.panes[self.active].read(cx).item_id(cx);
        let buffer_id = buffer.entity_id();
        self.pending_close = Some(cx.subscribe_in(
            &buffer,
            window,
            move |this, buffer, event: &crate::file_buffer::BufferEvent, window, cx| match event {
                crate::file_buffer::BufferEvent::Saved(_) => {
                    this.pending_close = None;
                    let still_showing = this
                        .panes
                        .iter()
                        .find(|p| p.entity_id() == pane_id && p.read(cx).item_id(cx) == item_id)
                        .and_then(|p| p.read(cx).writable_editor(cx))
                        .is_some_and(|file| file.read(cx).buffer.entity_id() == buffer_id);
                    if still_showing
                        && !buffer.read(cx).dirty()
                        && let Err(error) = this.close_pane_by_id(pane_id, window, cx)
                    {
                        window.push_notification(Notification::error(error.to_string()), cx);
                    }
                }
                crate::file_buffer::BufferEvent::SaveFailed => {
                    this.pending_close = None;
                }
                crate::file_buffer::BufferEvent::TextChanged(_) => {}
            },
        ));
        file.update(cx, |file, cx| file.save(window, cx));
        Ok(())
    }

    pub(crate) fn jump_active_line(
        &mut self,
        line_1based: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let Some(file) = self.panes[self.active].read(cx).editor(cx) else {
            anyhow::bail!("This pane has no file to jump in.");
        };
        file.update(cx, |file, cx| {
            file.remember_jump(cx);
            let max_line = {
                let text = &file.buffer.read(cx).text;
                let trimmed = text.strip_suffix('\n').unwrap_or(text);
                trimmed.bytes().filter(|&b| b == b'\n').count()
            };
            let target = line_1based.saturating_sub(1).min(max_line);
            file.jump_to(
                lsp_types::Position::new(target as u32, 0),
                crate::lsp::language::Encoding::Utf8,
                true,
                true,
                window,
                cx,
            );
        });
        Ok(())
    }

    pub(crate) fn clear_active_search_highlights(
        &mut self,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        if let Some(file) = self.panes[self.active].read(cx).editor(cx) {
            file.update(cx, |file, cx| {
                file.clear_search_highlights();
                cx.notify();
            });
        }
        Ok(())
    }

    pub(crate) fn split_duplicate(
        &mut self,
        vertical: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.vim_workspace_command(
            if vertical { "ctrl-wv" } else { "ctrl-ws" },
            1,
            false,
            window,
            cx,
        );
    }

    pub(crate) fn open_finder(&self, window: &mut Window, cx: &mut Context<Self>) {
        file_browser::open_finder(
            cx.entity().downgrade(),
            self.panes[self.active].entity_id(),
            self.root.clone(),
            window,
            cx,
        );
    }

    fn toggle_tree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tree_visible = !self.tree_visible;
        if self.tree_visible {
            if self.tree.is_none() {
                let visible = self.visible;
                let tree = cx.new(|cx| FileTree::new(self.root.clone(), visible, window, cx));
                cx.subscribe_in(&tree, window, |this, _, event: &OpenFile, window, cx| {
                    let pane = this.panes[this.active].entity_id();
                    match event {
                        OpenFile::Selected(path) => {
                            this.open_from_browser(pane, path.clone(), window, cx)
                        }
                        OpenFile::Created(path) => {
                            this.open_file_at(pane, path.clone(), None, true, window, cx)
                        }
                    }
                })
                .detach();
                cx.on_focus_in(&tree.focus_handle(cx), window, |this, _, cx| {
                    this.pending.clear();
                    cx.notify();
                })
                .detach();
                self.tree = Some(tree);
            } else if let Some(tree) = &self.tree {
                let visible = self.visible;
                tree.update(cx, |tree, cx| tree.set_visible(visible, cx));
            }
            self.tree
                .as_ref()
                .unwrap()
                .update(cx, |tree, cx| tree.focus(window, cx));
        } else {
            if let Some(tree) = &self.tree {
                tree.update(cx, |tree, cx| tree.set_visible(false, cx));
            }
            self.focus_active(window, cx);
        }
        cx.notify();
    }

    fn execute_workspace_cmd(
        &mut self,
        cmd: WorkspaceCmd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match cmd {
            WorkspaceCmd::SplitBottom => self.split(Placement::Bottom, window, cx),
            WorkspaceCmd::SplitRight => self.split(Placement::Right, window, cx),
            WorkspaceCmd::FocusLeft => self.move_focus(Placement::Left, window, cx),
            WorkspaceCmd::FocusBottom => self.move_focus(Placement::Bottom, window, cx),
            WorkspaceCmd::FocusTop => self.move_focus(Placement::Top, window, cx),
            WorkspaceCmd::FocusRight => self.move_focus(Placement::Right, window, cx),
            WorkspaceCmd::FileFinder => cx.set_global(Mode::FileFinder),
            WorkspaceCmd::ToggleTree => self.toggle_tree(window, cx),
            WorkspaceCmd::Workspaces => cx.emit(TabAction::Workspaces),
            WorkspaceCmd::Tabs => cx.emit(TabAction::Tabs),
            WorkspaceCmd::CloseWorkspace => cx.emit(TabAction::CloseWorkspace),
            WorkspaceCmd::CloseTab => cx.emit(TabAction::CloseTab),
            WorkspaceCmd::DiffLocalAll => {
                cx.emit(TabAction::OpenDiff(DiffRequest::Local(LocalFilter::All)))
            }
            WorkspaceCmd::DiffPullRequest => {
                cx.emit(TabAction::OpenDiff(DiffRequest::PullRequest))
            }
            WorkspaceCmd::DiffLocalStaged => {
                cx.emit(TabAction::OpenDiff(DiffRequest::Local(LocalFilter::Staged)))
            }
            WorkspaceCmd::DiffLocalUnstaged => cx.emit(TabAction::OpenDiff(DiffRequest::Local(
                LocalFilter::Unstaged,
            ))),
            WorkspaceCmd::DiffStage | WorkspaceCmd::DiffUnstage => {
                let action = if matches!(cmd, WorkspaceCmd::DiffStage) {
                    IndexAction::Stage
                } else {
                    IndexAction::Unstage
                };
                if let Err(error) = self.update_diff_index(action, cx) {
                    window.push_notification(Notification::error(format!("{error:#}")), cx);
                }
            }
        }
    }

    pub(crate) fn key(
        &mut self,
        key: &Keystroke,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use crate::keymap::{Key, KeyCode, KeyMatch};

        let mode = *cx.global::<Mode>();
        let parsed = Key::from_keystroke(key);

        if mode == Mode::PanePicker {
            self.pane_picker_key(parsed, window, cx);
            return true;
        }
        if mode == Mode::Confirm {
            return false;
        }
        if matches!(
            mode,
            Mode::CommandPalette | Mode::FileFinder | Mode::Switcher
        ) {
            if crate::keymap::focused_input_is_composing(window, cx) {
                return false;
            }
            if parsed.is_cancel_alias() {
                self.pending.clear();
                cx.set_global(Mode::Normal);
                return true;
            }
            return false;
        }

        // Cancel any pending workspace chord before delegating to views so
        // e.g. `s <C-c> sv` never leaves `s` stuck pending. Any non-plain chord
        // key also drops a stale plain prefix.
        if !self.pending.is_empty() && parsed.is_cancel_alias() {
            self.pending.clear();
            return true;
        }
        if !self.pending.is_empty() && !parsed.is_plain() {
            self.pending.clear();
        }

        if matches!(mode, Mode::Normal | Mode::Insert)
            && parsed.ctrl
            && !parsed.alt
            && !parsed.platform
            && !parsed.shift
            && parsed.code == KeyCode::Char('g')
        {
            // Use actual focus, not the last activated pane: pane activation
            // notifications can still be queued when the key arrives.
            let session = self.panes.iter().find_map(|pane| {
                let chat = pane.read(cx).chat()?;
                chat.focus_handle(cx)
                    .contains_focused(window, cx)
                    .then(|| chat.read(cx).session.clone())
            });
            if let Some(session) = session {
                self.pending.clear();
                if let Err(error) = session.read(cx).cancel() {
                    window.push_notification(Notification::error(error.to_string()), cx);
                }
                return true;
            }
        }
        if let Some(chat) = self.panes[self.active].read(cx).chat()
            && chat.focus_handle(cx).contains_focused(window, cx)
            && chat.update(cx, |chat, cx| chat.scroll_key(key, cx))
        {
            self.pending.clear();
            return true;
        }
        let terminal = self.panes[self.active].read(cx).terminal();
        if mode == Mode::Insert
            && let Some(terminal) = &terminal
            && terminal.focus_handle(cx).contains_focused(window, cx)
        {
            self.pending.clear();
            return terminal.update(cx, |terminal, cx| terminal.key(key, window, cx));
        }
        let file = self.panes[self.active].read(cx).editor(cx);
        let diff = self.panes[self.active].read(cx).diff();
        if matches!(mode, Mode::Search | Mode::LspPopup) {
            self.pending.clear();
            return file.is_some_and(|file| file.update(cx, |file, cx| file.key(key, window, cx)));
        }

        let plain_ch = parsed.plain_char();
        let tree_focused = self.focused_target(window, cx) == Some(FocusTarget::FileTree);
        if tree_focused && let Some(tree) = &self.tree {
            if parsed.is_cancel_alias() {
                self.pending.clear();
                self.focus_active(window, cx);
                cx.notify();
                return true;
            }
            // Workspace sequences take priority over the tree's single-key actions.
            let workspace_sequence = mode == Mode::Normal
                && parsed.is_plain()
                && (!self.pending.is_empty() || matches!(plain_ch, Some('s' | '\\')));
            if !workspace_sequence {
                return tree.update(cx, |tree, cx| tree.key(key, window, cx));
            }
        }
        if mode == Mode::Normal
            && parsed.ctrl
            && !parsed.alt
            && !parsed.platform
            && matches!(parsed.code, KeyCode::Char('n' | 'p'))
        {
            self.pending.clear();
            self.cycle(parsed.code == KeyCode::Char('n'), window, cx);
            return true;
        }

        if mode == Mode::Normal && parsed.is_plain() {
            if self.pending.first() == Some(Key::plain('y')) {
                self.pending.clear();
                if plain_ch == Some('y') {
                    if let Some(chat) = self.panes[self.active].read(cx).chat() {
                        chat.update(cx, |chat, cx| chat.yank_message(cx));
                    }
                    return true;
                }
            }
            let scroll_edges =
                !tree_focused && self.panes[self.active].read(cx).has_scroll_edges(cx);
            if self.pending.first() == Some(Key::plain('g')) {
                self.pending.clear();
                if scroll_edges && plain_ch == Some('g') {
                    self.panes[self.active].update(cx, |pane, cx| pane.scroll_to_edge(false, cx));
                    return true;
                }
            }
            if scroll_edges && self.pending.is_empty() && matches!(plain_ch, Some('g' | 'G')) {
                if plain_ch == Some('G') {
                    self.panes[self.active].update(cx, |pane, cx| pane.scroll_to_edge(true, cx));
                } else {
                    self.pending.push(Key::plain('g'));
                }
                return true;
            }
            if !self.pending.is_empty() {
                self.pending.push(parsed);
                match self.pending.match_table(WORKSPACE_CHORDS) {
                    KeyMatch::Prefix => {}
                    KeyMatch::Exact(cmd) => {
                        self.pending.clear();
                        self.execute_workspace_cmd(cmd, window, cx);
                    }
                    KeyMatch::NoMatch => self.pending.clear(),
                }
                return true;
            }
            if matches!(plain_ch, Some('s' | '\\'))
                && (tree_focused || file.as_ref().is_none_or(|file| !file.read(cx).pending()))
            {
                self.pending.push(parsed);
                return true;
            }
            if plain_ch == Some(':') && file.as_ref().is_none_or(|file| !file.read(cx).pending()) {
                cx.set_global(Mode::CommandPalette);
                return true;
            }
            if plain_ch == Some('I')
                && let Some(chat) = self.panes[self.active].read(cx).chat()
            {
                chat.update(cx, |chat, cx| chat.scroll_to_edge(true, cx));
                cx.set_global(Mode::Insert);
                return true;
            }
            if matches!(plain_ch, Some('j' | 'k' | 'y'))
                && let Some(chat) = self.panes[self.active].read(cx).chat()
            {
                if plain_ch == Some('y') {
                    self.pending.push(Key::plain('y'));
                } else {
                    chat.update(cx, |chat, cx| chat.move_message(plain_ch == Some('j'), cx));
                }
                return true;
            }
        }
        // Open CommandPalette from idle Visual modes (`:'<,'>`).
        if mode.is_visual()
            && self.pending.is_empty()
            && plain_ch == Some(':')
            && file.as_ref().is_none_or(|file| !file.read(cx).pending())
        {
            cx.set_global(Mode::CommandPalette);
            return true;
        }
        if let Some(diff) = diff
            && diff.update(cx, |diff, cx| diff.key(key, window, cx))
        {
            return true;
        }
        if let Some(file) = file {
            return file.update(cx, |file, cx| file.key(key, window, cx));
        }
        if let Some(terminal) = &terminal
            && terminal.update(cx, |terminal, cx| terminal.key(key, window, cx))
        {
            return true;
        }
        if parsed.is_vim_cancel() {
            if crate::keymap::focused_input_is_composing(window, cx) {
                return false;
            }
            self.pending.clear();
            cx.set_global(Mode::Normal);
            return true;
        }
        if mode == Mode::Normal && plain_ch == Some('i') {
            if self.panes[self.active].read(cx).session(cx).is_some() || terminal.is_some() {
                cx.set_global(Mode::Insert);
            }
            return true;
        }
        false
    }

    fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.visible = visible;
        self.pending.clear();
        if let Some(tree) = &self.tree {
            let tree_visible = visible && self.tree_visible;
            tree.update(cx, |tree, cx| tree.set_visible(tree_visible, cx));
        }
        for pane in &self.panes {
            pane.update(cx, |pane, cx| pane.set_content_visible(visible, cx));
        }
        if !visible {
            for pane in &self.panes {
                pane.update(cx, |pane, cx| pane.suspend(cx));
            }
        }
        cx.notify();
    }

    fn shutdown(&mut self, cx: &mut Context<Self>) {
        self.set_visible(false, cx);
        for pane in &self.panes {
            pane.update(cx, |pane, _| pane.request += 1);
        }
        let ids = self.items.iter().map(OpenItem::id).collect::<Vec<_>>();
        for id in ids {
            for pane in &self.panes {
                pane.update(cx, |pane, cx| {
                    pane.forget_item(id, cx);
                });
            }
        }
        for item in &self.items {
            if let OpenItem::Media(session) = item {
                session.update(cx, |session, cx| session.shutdown(cx));
            }
        }
        self.items.clear();
        self.lsp.update(cx, |lsp, cx| lsp.stop(cx));
    }

    pub(crate) fn reload_active_file(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let file = self.panes[self.active]
            .read(cx)
            .writable_editor(cx)
            .ok_or_else(|| anyhow::anyhow!("This pane has no file to reload."))?;
        let buffer = file.read(cx).buffer.clone();
        let state = buffer.read(cx);
        anyhow::ensure!(
            !state.saving,
            "File is being saved. Please wait before reloading."
        );
        let stamp = (state.version, state.disk_epoch);
        let path = state.path.clone();
        let buffer = buffer.downgrade();
        let reading = cx.background_spawn(async move { crate::file_buffer::read_disk(&path) });
        cx.spawn_in(window, async move |_, cx| {
            let result = reading.await;
            let _ = cx.update(|window, cx| {
                let Some(buffer) = buffer.upgrade() else {
                    return;
                };
                let state = buffer.read(cx);
                if state.saving || (state.version, state.disk_epoch) != stamp {
                    window.push_notification(
                        Notification::error("File changed while reloading; reload cancelled."),
                        cx,
                    );
                    return;
                }
                match result {
                    Ok(contents) => {
                        buffer.update(cx, |buffer, cx| buffer.replace_from_disk(contents, cx))
                    }
                    Err(error) => {
                        window.push_notification(Notification::error(format!("{error:#}")), cx)
                    }
                }
            });
        })
        .detach();
        Ok(())
    }
}

fn cycle_index(current: usize, len: usize, forward: bool) -> usize {
    if forward {
        (current + 1) % len
    } else {
        (current + len - 1) % len
    }
}
fn paint_active_border(bounds: Bounds<Pixels>, window: &mut Window, cx: &App) {
    window.paint_quad(outline(bounds, cx.theme().border, Default::default()).border_widths(px(2.)));
}
impl Render for Tab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = cx.entity().downgrade();
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .child(self.render_item_bar(cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .when(self.tree_visible, |this| this.children(self.tree.clone()))
                    .child(div().flex_1().min_w_0().h_full().child(self.dock.clone())),
            )
            .child(
                canvas(
                    |_, _, _| {},
                    move |_, _, window, cx| {
                        if let Some(tab) = tab.upgrade() {
                            let bounds = tab.read(cx).focused_bounds(window, cx);
                            paint_active_border(bounds, window, cx);
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .when_some(self.pane_picker.as_ref(), |tab, picker| {
                tab.child(picker.render(cx))
            })
    }
}
