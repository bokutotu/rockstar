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
        let picker =
            cx.new(|cx| ResumePicker::new(owner, target, request, root, devshell, window, cx));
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

type ResumeHandler = Box<dyn FnMut(ResumeTarget, &mut Window, &mut App)>;

struct ResumePicker {
    on_resume: ResumeHandler,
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_hooks(
            move |kind, cx| {
                let root = root.clone();
                let devshell = devshell.clone();
                cx.background_spawn(async move { list_sessions_for_kind(kind, &root, &devshell) })
            },
            Box::new(move |resume, window, cx| {
                let _ = owner.update(cx, |owner, cx| {
                    owner.resume_from_picker(target, request, resume, window, cx);
                });
            }),
            window,
            cx,
        )
    }

    fn with_hooks(
        mut spawn_scan: impl FnMut(AgentKind, &mut Context<Self>) -> Task<anyhow::Result<Vec<SavedSession>>>,
        on_resume: ResumeHandler,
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
                let scan = spawn_scan(kind, cx);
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
            on_resume,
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
        (self.on_resume)(resume, window, cx);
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
                this.move_selection(true, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                this.move_selection(false, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, action: &Enter, window, cx| {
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

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use chrono::{TimeZone as _, Utc};
    use gpui_kit::{
        Point, TestAppContext, WindowBounds, WindowOptions, size,
        test::{TestQueryExt as _, TestWindowExt as _},
    };

    use super::*;

    fn session(target: ResumeTarget, title: &str, timestamp: i64) -> SavedSession {
        SavedSession {
            detail: format!("{title}-id"),
            title: title.into(),
            updated_at: Utc.timestamp_opt(timestamp, 0).unwrap(),
            target,
        }
    }

    #[gpui_kit::test]
    fn waits_for_all_agents_before_showing_sessions(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (pi_tx, pi_rx) = async_channel::bounded(1);
        let (codex_tx, codex_rx) = async_channel::bounded(1);
        let (agy_tx, agy_rx) = async_channel::bounded(1);
        let resumed: Rc<RefCell<Vec<ResumeTarget>>> = Rc::new(RefCell::new(Vec::new()));
        let resumed_for_picker = resumed.clone();

        let (window, _picker) = cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(640.), px(480.)),
            };
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let picker = cx.new(|cx| {
                        ResumePicker::with_hooks(
                            move |kind, cx| {
                                let rx = match kind {
                                    AgentKind::Pi => pi_rx.clone(),
                                    AgentKind::Codex => codex_rx.clone(),
                                    AgentKind::Agy => agy_rx.clone(),
                                };
                                cx.background_spawn(async move {
                                    rx.recv().await.expect("test scan channel closed")
                                })
                            },
                            Box::new(move |target, _, _| {
                                resumed_for_picker.borrow_mut().push(target);
                            }),
                            window,
                            cx,
                        )
                    });
                    picker.read(cx).input.focus_handle(cx).focus(window, cx);
                    picker
                },
            )
            .expect("open resume picker test window")
        });

        // Before any scan completes, stay in loading state and ignore Enter.
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("resume-status").label(), Some("Loading sessions…"));
            assert!(window.find_all_by_role(Role::ListBoxOption).is_empty());
            window.press("enter", cx);
        })
        .unwrap();
        assert!(resumed.borrow().is_empty());

        // Pi finishes first (oldest): still loading, no candidates, Enter ignored.
        pi_tx
            .try_send(Ok(vec![session(
                ResumeTarget::Pi(PathBuf::from("/tmp/pi.jsonl")),
                "pi older chat",
                1_700_000_100,
            )]))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("resume-status").label(), Some("Loading sessions…"));
            assert!(window.find_all_by_role(Role::ListBoxOption).is_empty());
            window.press("enter", cx);
        })
        .unwrap();
        assert!(resumed.borrow().is_empty());

        // Codex finishes second (middle): still loading, no candidates, Enter ignored.
        codex_tx
            .try_send(Ok(vec![session(
                ResumeTarget::Codex("codex-1".into()),
                "codex middle chat",
                1_700_000_200,
            )]))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("resume-status").label(), Some("Loading sessions…"));
            assert!(window.find_all_by_role(Role::ListBoxOption).is_empty());
            window.press("enter", cx);
        })
        .unwrap();
        assert!(resumed.borrow().is_empty());

        // Agy finishes last (newest): sorted [agy, codex, pi] with cursor at index 0 (agy).
        agy_tx
            .try_send(Ok(vec![session(
                ResumeTarget::Agy("agy-1".into()),
                "agy newest chat",
                1_700_000_300,
            )]))
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(
                window.find("resume-status").label(),
                Some("3 matches · Enter to resume · Esc to cancel")
            );
            let options = window.find_all_by_role(Role::ListBoxOption);
            assert_eq!(options.len(), 3);
            assert!(
                options[0]
                    .label()
                    .is_some_and(|label| label.starts_with("agy · agy newest chat"))
            );
            assert!(
                options[1]
                    .label()
                    .is_some_and(|label| label.starts_with("codex · codex middle chat"))
            );
            assert!(
                options[2]
                    .label()
                    .is_some_and(|label| label.starts_with("pi · pi older chat"))
            );
            assert_eq!(options[0].selected(), Some(true));
            assert_eq!(options[1].selected(), Some(false));
            assert_eq!(options[2].selected(), Some(false));

            window.press("enter", cx);
        })
        .unwrap();
        assert_eq!(
            resumed.borrow().as_slice(),
            &[ResumeTarget::Agy("agy-1".into())]
        );
    }
}
