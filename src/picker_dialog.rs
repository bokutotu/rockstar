//! Shared centered modal picker dialog and IME-safe keyboard navigation shell.
use crate::mode::Mode;
use gpui_kit::{
    App, Context, Div, Entity, FocusHandle, InteractiveElement as _, ParentElement as _, Render,
    Role, Stateful, StatefulInteractiveElement as _, Styled as _, Window,
    component::{
        ActiveTheme as _, WindowExt as _,
        dialog::DialogEntrance,
        input::{Enter, Input, InputState, MoveDown, MoveUp},
    },
    div, px,
};

pub(crate) const VISIBLE_CANDIDATES: usize = 10;

pub(crate) fn open_picker_dialog<V: Render + 'static>(
    view: Entity<V>,
    focus: FocusHandle,
    title: Option<&'static str>,
    window: &mut Window,
    cx: &mut App,
) {
    window.open_dialog(cx, move |dialog, _, cx| {
        let dialog = dialog
            .centered()
            .w(px(640.))
            .min_h_0()
            .p_3()
            .rounded_lg()
            .bg(cx.theme().popover)
            .text_color(cx.theme().popover_foreground)
            .close_button(false)
            .keyboard(false)
            .entrance(DialogEntrance::None)
            .on_ok(|_, _, _| false)
            .on_close(|_, _, cx| cx.set_global(Mode::Normal));
        let dialog = match title {
            Some(title) => dialog.title(title),
            None => dialog,
        };
        dialog.child(view.clone())
    });
    focus.focus(window, cx);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn picker_shell<V: 'static>(
    id: &'static str,
    aria_label: &'static str,
    input: &Entity<InputState>,
    input_aria_label: &'static str,
    on_move: impl Fn(&mut V, bool, &mut Context<V>) + 'static,
    on_enter: impl Fn(&mut V, &Enter, &mut Window, &mut Context<V>) + 'static,
    cx: &mut Context<V>,
) -> Stateful<Div> {
    let input_down = input.clone();
    let input_up = input.clone();
    let input_enter = input.clone();
    let on_move = std::rc::Rc::new(on_move);
    let on_move_up = on_move.clone();
    div()
        .id(id)
        .role(Role::Group)
        .aria_label(aria_label)
        .key_context("FilePicker")
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .capture_action(cx.listener(move |this, _: &MoveDown, _, cx| {
            if !input_down.read(cx).is_composing() {
                on_move(this, true, cx);
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(move |this, _: &MoveUp, _, cx| {
            if !input_up.read(cx).is_composing() {
                on_move_up(this, false, cx);
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(move |this, action: &Enter, window, cx| {
            if !input_enter.read(cx).is_composing() {
                on_enter(this, action, window, cx);
                cx.stop_propagation();
            }
        }))
        .child(Input::new(input).aria_label(input_aria_label))
}
