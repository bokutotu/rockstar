//! The model picker lists the active agent's models and changes the current
//! session before its first prompt is sent.
use gpui_kit::{
    TestSupportExt as _,
    component::input::{InputEvent, InputState},
};

use super::*;
use crate::{
    chat::{ChatSession, ModelApplyState, ModelListState},
    picker_dialog::{VISIBLE_CANDIDATES, open_picker_dialog, picker_shell},
};

impl Tab {
    pub(crate) fn open_model_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.panes[self.active].read(cx).session(cx) else {
            window.push_notification(Notification::error("No active chat session"), cx);
            cx.set_global(Mode::Normal);
            return;
        };
        if matches!(
            session.read(cx).model_apply_state(),
            ModelApplyState::Applying { .. }
        ) {
            window.push_notification(
                Notification::error("A model change is still being applied"),
                cx,
            );
            cx.set_global(Mode::Normal);
            return;
        }
        if !session.read(cx).can_select_model() {
            window.push_notification(
                Notification::error("Model can only be selected before the first message"),
                cx,
            );
            cx.set_global(Mode::Normal);
            return;
        }
        session.update(cx, |session, cx| session.start_model_list(cx));
        cx.set_global(Mode::Switcher);
        let picker = cx.new(|cx| ModelPicker::new(session, window, cx));
        let focus = picker.read(cx).input.focus_handle(cx);
        open_picker_dialog(picker, focus, Some("Select model"), window, cx);
    }
}

struct ModelPicker {
    session: Entity<ChatSession>,
    input: Entity<InputState>,
    selected: usize,
}

impl ModelPicker {
    fn new(session: Entity<ChatSession>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find models…"));
        cx.subscribe(&input, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.selected = 0;
                cx.notify();
            }
        })
        .detach();
        cx.observe_in(&session, window, |this, session, window, cx| {
            if matches!(
                session.read(cx).model_apply_state(),
                ModelApplyState::Applied
            ) {
                window.close_dialog(cx);
                cx.set_global(Mode::Normal);
                return;
            }
            let len = this.matches(cx).len();
            if this.selected >= len {
                this.selected = len.saturating_sub(1);
            }
            cx.notify();
        })
        .detach();
        Self {
            session,
            input,
            selected: 0,
        }
    }

    fn matches(&self, cx: &App) -> Vec<usize> {
        let session = self.session.read(cx);
        let ModelListState::Loaded(models) = session.model_list_state() else {
            return Vec::new();
        };
        let query = self.input.read(cx).value().to_lowercase();
        let words: Vec<_> = query.split_whitespace().collect();
        models
            .iter()
            .enumerate()
            .filter_map(|(index, model)| {
                let label = model.label.to_lowercase();
                let id = model.id.to_lowercase();
                words
                    .iter()
                    .all(|word| label.contains(word) || id.contains(word))
                    .then_some(index)
            })
            .collect()
    }

    fn move_selection(&mut self, forward: bool, cx: &mut Context<Self>) {
        if matches!(
            self.session.read(cx).model_apply_state(),
            ModelApplyState::Applying { .. }
        ) {
            return;
        }
        let count = self.matches(cx).len();
        if count == 0 {
            return;
        }
        self.selected = if forward {
            (self.selected + 1) % count
        } else {
            (self.selected + count - 1) % count
        };
        cx.notify();
    }

    fn accept(&mut self, index: usize, cx: &mut Context<Self>) {
        if matches!(
            self.session.read(cx).model_apply_state(),
            ModelApplyState::Applying { .. }
        ) {
            return;
        }
        let model = {
            let session = self.session.read(cx);
            let ModelListState::Loaded(models) = session.model_list_state() else {
                return;
            };
            let Some(&model_index) = self.matches(cx).get(index) else {
                return;
            };
            models[model_index].clone()
        };
        self.session
            .update(cx, |session, cx| session.select_model(model, cx));
    }
}

impl Render for ModelPicker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let matches = self.matches(cx);
        let (status, current_model, models) = {
            let session = self.session.read(cx);
            let status = match session.model_apply_state() {
                ModelApplyState::Applying { .. } => "Applying model…".into(),
                ModelApplyState::Failed(error) => format!("Could not set model: {error}"),
                _ => match session.model_list_state() {
                    ModelListState::Idle | ModelListState::Loading { .. } => {
                        "Loading models…".into()
                    }
                    ModelListState::Failed(error) => format!("Could not load models: {error}"),
                    ModelListState::Loaded(models) if models.is_empty() => {
                        "No models available".into()
                    }
                    ModelListState::Loaded(_) => {
                        format!("{} matches · Enter to select · Esc to cancel", matches.len())
                    }
                },
            };
            let current_model = session.model().map(|model| model.id.clone());
            let models = match session.model_list_state() {
                ModelListState::Loaded(models) => models.clone(),
                _ => Vec::new(),
            };
            (status, current_model, models)
        };
        let loaded = matches!(self.session.read(cx).model_list_state(), ModelListState::Loaded(_));
        picker_shell(
            "model-picker",
            "Select a model",
            &self.input,
            "Model query",
            Self::move_selection,
            |this, action, _window, cx| {
                if !action.secondary {
                    this.accept(this.selected, cx);
                }
            },
            cx,
        )
        .child(
            div()
                .id("model-picker-status")
                .role(Role::Status)
                .test_support()
                .aria_label(status.clone())
                .text_color(cx.theme().muted_foreground)
                .child(status),
        )
        .when(loaded && matches.is_empty(), |this| {
            this.child(if models.is_empty() {
                "No models available for this agent"
            } else {
                "No matching models"
            })
        })
        .children(
            matches
                .iter()
                .enumerate()
                .skip(self.selected.saturating_sub(VISIBLE_CANDIDATES - 1))
                .take(VISIBLE_CANDIDATES)
                .map(|(index, &model_index)| {
                    let model = &models[model_index];
                    let is_current = current_model.as_deref() == Some(model.id.as_str());
                    div()
                        .id(("model-candidate", index))
                        .role(Role::ListBoxOption)
                        .test_support()
                        .aria_label(model.label.clone())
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
                        .child(div().flex_1().min_w_0().truncate().child(model.label.clone()))
                        .when(is_current, |this| {
                            this.child(div().flex_shrink_0().text_xs().child("current"))
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected = index;
                            this.accept(index, cx);
                        }))
                }),
        )
    }
}
