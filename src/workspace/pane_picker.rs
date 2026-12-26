//! Choose a destination before starting a file load from the tree or finder.
use super::*;
use crate::keymap::{Key, KeyCode};
use gpui_kit::{base::TestSupportExt as _, deferred};

pub(super) struct PanePicker {
    path: PathBuf,
    default: usize,
    choices: Vec<(String, Entity<Pane>)>,
    typed: String,
}

impl Tab {
    pub(crate) fn open_from_browser(
        &mut self,
        default: EntityId,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut panes: Vec<_> = self
            .panes
            .iter()
            .filter(|pane| self.pane_is_visible(pane.entity_id(), cx))
            .cloned()
            .collect();
        if panes.len() <= 1 {
            let target = panes.first().map_or(default, |pane| pane.entity_id());
            self.activate_pane(target, cx);
            cx.set_global(Mode::Normal);
            self.open_file_at(target, path, None, true, window, cx);
            return;
        }

        panes.sort_by_key(|pane| {
            let origin = pane.read(cx).bounds.get().origin;
            (origin.y, origin.x)
        });
        let default = panes
            .iter()
            .position(|pane| pane.entity_id() == default)
            .unwrap_or(0);
        // Equal-width labels keep every shortcut unambiguous even with 10+ panes.
        let width = panes.len().to_string().len();
        let choices = panes
            .into_iter()
            .enumerate()
            .map(|(i, pane)| (format!("{:0width$}", i + 1), pane))
            .collect();
        self.pane_picker = Some(PanePicker {
            path,
            default,
            choices,
            typed: String::new(),
        });
        cx.set_global(Mode::PanePicker);
        cx.notify();
    }

    pub(super) fn pane_picker_key(
        &mut self,
        key: Key,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if key.is_cancel_alias() {
            cx.set_global(Mode::Normal);
            return;
        }
        let Some(picker) = &mut self.pane_picker else {
            return;
        };
        let target = if key.code == KeyCode::Enter && key.is_plain() && !key.shift {
            picker.choices[picker.default].1.entity_id()
        } else if let Some(digit @ '0'..='9') = key.plain_char() {
            picker.typed.push(digit);
            let Some((label, pane)) = picker
                .choices
                .iter()
                .find(|(label, _)| label.starts_with(&picker.typed))
            else {
                picker.typed.clear();
                return;
            };
            if *label != picker.typed {
                return;
            }
            pane.entity_id()
        } else {
            return;
        };
        self.choose_pane(target, window, cx);
    }

    fn choose_pane(&mut self, target: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.pane_picker.take() else {
            return;
        };
        self.activate_pane(target, cx);
        cx.set_global(Mode::Normal);
        self.open_file_at(target, picker.path, None, true, window, cx);
    }
}

impl PanePicker {
    pub(super) fn render(&self, cx: &mut Context<Tab>) -> impl IntoElement {
        let theme = cx.theme();
        let name = self.path.file_name().unwrap_or_default().to_string_lossy();
        let current = &self.choices[self.default].0;
        let overlay = div()
            .id("pane-picker")
            .role(Role::Dialog)
            .aria_label(format!("Open {name} in pane"))
            .test_support()
            .absolute()
            .inset_0()
            .occlude()
            .bg(theme.background.opacity(0.4))
            .child(
                div()
                    .bg(theme.muted)
                    .px_3()
                    .text_sm()
                    .truncate()
                    .child(format!(
                        "Open {name} · Type a number or click · Enter: pane {current} · Esc: cancel"
                    )),
            )
            .children(self.choices.iter().enumerate().map(|(i, (label, pane))| {
                let id = pane.entity_id();
                let bounds = pane.read(cx).bounds.clone();
                let button = div()
                    .id(("pane-choice", i + 1))
                    .role(Role::Button)
                    .aria_label(label.clone())
                    .test_support()
                    .min_w(px(52.))
                    .px_3()
                    .py_2()
                    .text_size(px(26.))
                    .text_center()
                    .rounded_lg()
                    .shadow_lg()
                    .bg(theme.primary)
                    .text_color(theme.primary_foreground)
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.primary_hover))
                    .on_click(
                        cx.listener(move |tab, _, window, cx| tab.choose_pane(id, window, cx)),
                    )
                    .child(label.clone());
                let mut slot = div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(button)
                    .into_any_element();
                // The dock measures each frame during prepaint, including on window resize.
                canvas(
                    move |_, window, cx| {
                        let frame = bounds.get();
                        slot.prepaint_as_root(frame.origin, frame.size.into(), window, cx);
                        slot
                    },
                    |_, mut slot, window, cx| slot.paint(window, cx),
                )
                .absolute()
                .inset_0()
            }));
        deferred(overlay).with_priority(2)
    }
}
