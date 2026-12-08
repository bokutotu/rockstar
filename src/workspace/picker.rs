//! Selection is committed only on Enter/click, never while browsing candidates.
use super::*;
use crate::picker_dialog::{VISIBLE_CANDIDATES, open_picker_dialog, picker_shell};
use gpui_kit::{
    TestSupportExt as _, WeakEntity,
    component::input::{InputEvent, InputState},
};

#[derive(Clone, Copy)]
pub(super) enum PickerKind {
    Workspaces,
    Tabs,
}

pub(super) struct Candidate {
    pub id: EntityId,
    pub label: String,
    pub current: bool,
}

pub(super) fn open(
    owner: WeakEntity<WorkspaceWindow>,
    kind: PickerKind,
    candidates: Vec<Candidate>,
    window: &mut Window,
    cx: &mut App,
) {
    let title = match kind {
        PickerKind::Workspaces => "Workspaces",
        PickerKind::Tabs => "Tabs",
    };
    let picker = cx.new(|cx| {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(format!("Find {title}…")));
        cx.subscribe(&input, |this: &mut Switcher, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.filter(cx);
            }
        })
        .detach();
        let selected = candidates
            .iter()
            .position(|candidate| candidate.current)
            .unwrap_or(0);
        Switcher {
            owner,
            kind,
            input,
            matches: (0..candidates.len()).collect(),
            candidates,
            selected,
        }
    });
    let focus = picker.read(cx).input.focus_handle(cx);
    open_picker_dialog(picker, focus, Some(title), window, cx);
}

struct Switcher {
    owner: WeakEntity<WorkspaceWindow>,
    kind: PickerKind,
    input: Entity<InputState>,
    candidates: Vec<Candidate>,
    matches: Vec<usize>,
    selected: usize,
}
impl Switcher {
    fn filter(&mut self, cx: &mut Context<Self>) {
        let query = self.input.read(cx).value();
        if query.is_empty() {
            self.matches = (0..self.candidates.len()).collect();
        } else {
            self.matches = crate::file_search::fuzzy_match_indices(
                self.candidates.iter().map(|candidate| candidate.label.as_str()),
                &query,
                self.candidates.len(),
            );
        }
        self.selected = 0;
        cx.notify();
    }
    fn move_selection(&mut self, forward: bool, cx: &mut Context<Self>) {
        if !self.matches.is_empty() {
            self.selected = cycle_index(self.selected, self.matches.len(), forward);
        }
        cx.notify();
    }
    fn accept(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(&candidate_index) = self.matches.get(index) {
            let id = self.candidates[candidate_index].id;
            window.close_dialog(cx);
            let _ = self
                .owner
                .update(cx, |owner, cx| owner.select(self.kind, id, window, cx));
        }
    }
}
impl Render for Switcher {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        picker_shell(
            "workspace-switcher",
            "Switch workspace or tab",
            &self.input,
            "Switch query",
            Self::move_selection,
            |this, _, window, cx| this.accept(this.selected, window, cx),
            cx,
        )
        .child(
            div()
                .text_color(cx.theme().muted_foreground)
                .child("Enter to switch · Esc to cancel · ● current"),
        )
        .when(self.matches.is_empty(), |this| this.child("No matches"))
        .children(
            self.matches
                .iter()
                .enumerate()
                .skip(self.selected.saturating_sub(VISIBLE_CANDIDATES - 1))
                .take(VISIBLE_CANDIDATES)
                .map(|(index, &candidate)| {
                    let candidate = &self.candidates[candidate];
                    div()
                        .id(("switch-candidate", index))
                        .role(Role::ListBoxOption)
                        .aria_label(candidate.label.clone())
                        .aria_selected(index == self.selected)
                        .test_support()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .when(index == self.selected, |this| {
                            this.bg(cx.theme().accent)
                                .text_color(cx.theme().accent_foreground)
                        })
                        .child(format!(
                            "{}{}",
                            if candidate.current { "● " } else { "  " },
                            candidate.label
                        ))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.accept(index, window, cx)
                        }))
                }),
        )
    }
}
