//! The resume picker does not change a conversation until a selection is opened.
use gpui_kit::{
    Task, TestSupportExt as _, WeakEntity,
    component::input::{Enter, Input, InputEvent, InputState, MoveDown, MoveUp},
};

use super::*;
use crate::agent::{AgentKind, ResumeTarget, SavedSession};

impl Tab {
    pub(crate) fn open_resume(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pane = &self.panes[self.active];
        let target = pane.entity_id();
        let request = pane.update(cx, |pane, _| {
            pane.request += 1;
            pane.request
        });
        cx.set_global(Mode::Switcher);
        let owner = cx.entity().downgrade();
        let root = self.root.clone();
        let devshell = self.devshell.clone();
        let list_sessions = self.list_sessions.clone();
        let picker = cx.new(|cx| {
            ResumePicker::new(
                owner,
                target,
                request,
                root,
                devshell,
                list_sessions,
                window,
                cx,
            )
        });
        let focus = picker.read(cx).input.focus_handle(cx);
        window.open_dialog(cx, move |dialog, _, cx| {
            dialog
                .centered()
                .w(px(640.))
                .min_h_0()
                .p_3()
                .rounded_lg()
                .bg(cx.theme().popover)
                .text_color(cx.theme().popover_foreground)
                .title("Resume chat")
                .close_button(false)
                .keyboard(false)
                .entrance(DialogEntrance::None)
                .on_ok(|_, _, _| false)
                .on_close(|_, _, cx| cx.set_global(Mode::Normal))
                .child(picker.clone())
        });
        focus.focus(window, cx);
    }

    fn resume_from_picker(
        &mut self,
        target: EntityId,
        request: u64,
        resume: ResumeTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Do not apply a stale selection to a different item or a closed pane.
        if self.visible
            && self
                .panes
                .iter()
                .any(|pane| pane.entity_id() == target && pane.read(cx).request == request)
        {
            let kind = resume.kind();
            window.push_notification(Notification::info("Resuming chat…"), cx);
            self.start_chat(
                target,
                kind,
                ChatStart::Resume(resume),
                None,
                true,
                window,
                cx,
            );
        }
    }
}

fn filter_sessions(sessions: &[SavedSession], query: &str) -> Vec<usize> {
    let query = query.to_lowercase();
    let words: Vec<_> = query.split_whitespace().collect();
    sessions
        .iter()
        .enumerate()
        .filter_map(|(index, session)| {
            let agent = session.kind().name();
            let title = session.title.to_lowercase();
            words
                .iter()
                .all(|word| title.contains(word) || agent.contains(word))
                .then_some(index)
        })
        .collect()
}

pub(crate) fn default_session_lister() -> SessionLister {
    Arc::new(|kind, root, devshell, cx| {
        cx.background_spawn(async move { list_sessions_for_kind(kind, &root, &devshell) })
    })
}

fn list_sessions_for_kind(
    kind: AgentKind,
    root: &Path,
    devshell: &crate::devshell::WorkspaceEnv,
) -> anyhow::Result<Vec<SavedSession>> {
    match kind {
        AgentKind::Pi => crate::pi::list_sessions(root),
        AgentKind::Agy => crate::agy::list_sessions(root, &devshell.resolve()),
        AgentKind::Codex => crate::codex::list_sessions(root, &devshell.resolve()),
    }
}

fn is_missing_binary(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
    })
}

struct ResumePicker {
    owner: WeakEntity<Tab>,
    target: EntityId,
    request: u64,
    input: Entity<InputState>,
    sessions: Vec<SavedSession>,
    matches: Vec<usize>,
    selected: usize,
    pending_scans: usize,
    error: Option<String>,
    _scans: Vec<Task<()>>,
}

impl ResumePicker {
    fn new(
        owner: WeakEntity<Tab>,
        target: EntityId,
        request: u64,
        root: PathBuf,
        devshell: Arc<crate::devshell::WorkspaceEnv>,
        list_sessions: SessionLister,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find saved chats…"));
        cx.subscribe(&input, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.filter(cx);
            }
        })
        .detach();
        let scans = AgentKind::ALL
            .into_iter()
            .map(|kind| {
                let scan = list_sessions(kind, root.clone(), devshell.clone(), cx);
                cx.spawn(async move |this, cx| {
                    let result = scan.await;
                    let _ = this.update(cx, |this, cx| {
                        this.pending_scans = this.pending_scans.saturating_sub(1);
                        match result {
                            Ok(mut sessions) => {
                                this.sessions.append(&mut sessions);
                            }
                            Err(error) if is_missing_binary(&error) => {}
                            Err(error) => {
                                eprintln!(
                                    "rockstar: could not list {} sessions: {error:#}",
                                    kind.name()
                                );
                                if this.error.is_none() {
                                    this.error = Some(format!("{error:#}"));
                                }
                            }
                        }
                        if this.pending_scans == 0 {
                            this.sessions.sort_by(|a, b| {
                                b.updated_at
                                    .cmp(&a.updated_at)
                                    .then_with(|| a.detail.cmp(&b.detail))
                            });
                            if !this.sessions.is_empty() {
                                this.error = None;
                            }
                            this.matches =
                                filter_sessions(&this.sessions, &this.input.read(cx).value());
                            this.selected = 0;
                        }
                        cx.notify();
                    });
                })
            })
            .collect();
        Self {
            owner,
            target,
            request,
            input,
            sessions: Vec::new(),
            matches: Vec::new(),
            selected: 0,
            pending_scans: AgentKind::ALL.len(),
            error: None,
            _scans: scans,
        }
    }

    fn filter(&mut self, cx: &mut Context<Self>) {
        if self.pending_scans > 0 {
            return;
        }
        self.matches = filter_sessions(&self.sessions, &self.input.read(cx).value());
        self.selected = 0;
        cx.notify();
    }

    fn move_selection(&mut self, forward: bool, cx: &mut Context<Self>) {
        if self.pending_scans > 0 {
            return;
        }
        if !self.matches.is_empty() {
            self.selected = cycle_index(self.selected, self.matches.len(), forward);
            cx.notify();
        }
    }

    fn accept(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_scans > 0 {
            return;
        }
        let Some(&index) = self.matches.get(index) else {
            return;
        };
        let resume = self.sessions[index].target.clone();
        cx.set_global(Mode::Normal);
        let target = self.target;
        let request = self.request;
        let _ = self.owner.update(cx, |owner, cx| {
            owner.resume_from_picker(target, request, resume, window, cx);
        });
    }
}

impl Render for ResumePicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let loading = self.pending_scans > 0;
        let status: String = if loading {
            "Loading sessions…".into()
        } else if self.sessions.is_empty()
            && let Some(error) = &self.error
        {
            format!("Could not load sessions: {error}")
        } else {
            format!(
                "{} matches · Enter to resume · Esc to cancel",
                self.matches.len()
            )
        };
        div()
            .id("resume-picker")
            .role(Role::Group)
            .aria_label("Resume a saved chat")
            .key_context("FilePicker")
            .w_full()
            .flex()
            .flex_col()
            .gap_1()
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                if !this.input.read(cx).is_composing() {
                    this.move_selection(true, cx);
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                if !this.input.read(cx).is_composing() {
                    this.move_selection(false, cx);
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, action: &Enter, window, cx| {
                if this.input.read(cx).is_composing() {
                    return;
                }
                if !action.secondary {
                    this.accept(this.selected, window, cx);
                }
                cx.stop_propagation();
            }))
            .child(Input::new(&self.input).aria_label("Session query"))
            .child(
                div()
                    .id("resume-status")
                    .role(Role::Status)
                    .test_support()
                    .aria_label(status.clone())
                    .text_color(cx.theme().muted_foreground)
                    .child(status),
            )
            .when(
                !loading && self.error.is_none() && self.matches.is_empty(),
                |this| {
                    this.child(if self.sessions.is_empty() {
                        "No saved sessions for this workspace"
                    } else {
                        "No matching sessions"
                    })
                },
            )
            .children(
                self.matches
                    .iter()
                    .enumerate()
                    .skip(self.selected.saturating_sub(9))
                    .take(10)
                    .map(|(index, candidate)| {
                        let session = &self.sessions[*candidate];
                        let agent = session.kind().name();
                        let updated = session
                            .updated_at
                            .with_timezone(&chrono::Local)
                            .format("%Y-%m-%d %H:%M")
                            .to_string();
                        div()
                            .id(("resume-candidate", index))
                            .role(Role::ListBoxOption)
                            .test_support()
                            .aria_label(format!("{agent} · {} · {updated}", session.title))
                            .aria_selected(index == self.selected)
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(index == self.selected, |this| {
                                this.bg(cx.theme().accent)
                                    .text_color(cx.theme().accent_foreground)
                            })
                            .child(div().flex_shrink_0().text_xs().child(agent))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(session.title.clone()),
                            )
                            .child(div().flex_shrink_0().text_xs().child(updated))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.accept(index, window, cx);
                            }))
                    }),
            )
            .when_some(self.matches.get(self.selected), |this, index| {
                // The session identifier distinguishes chats with the same title/date.
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .truncate()
                        .child(self.sessions[*index].detail.clone()),
                )
            })
    }
}
