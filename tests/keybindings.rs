mod common;

use std::{cell::Cell, rc::Rc};

use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, EntityInputHandler as _, InputEvent as _,
    InputPreference, KeyDownEvent, KeyUpEvent, Keystroke, TestAppContext, Window,
    component::{WindowExt as _, input::AnyInputState},
    test::TestWindowExt as _,
};
use rockstar::HeadlessHooks;

fn dialog_open(window: AnyWindowHandle, cx: &mut TestAppContext) -> bool {
    cx.update_window(window, |_, window, cx| window.has_active_dialog(cx))
        .unwrap()
}

fn file_status(window: AnyWindowHandle, cx: &mut TestAppContext) -> String {
    cx.update_window(window, |_, window, _| {
        window
            .find("file-status")
            .label()
            .expect("file-status label")
            .to_owned()
    })
    .unwrap()
}

// Ask GPUI to prefer text input, without the automatic text insertion that
// dispatch_keystroke performs after an unhandled key. This probes routing, not Mozc.
fn text_key(window: &mut Window, key: &str, cx: &mut App) -> InputPreference {
    let preference = Rc::new(Cell::new(None));
    let observed = preference.clone();
    let _subscription = cx.intercept_keystrokes(move |event, _, _| {
        observed.set(Some(event.input_preference));
    });
    let keystroke = Keystroke::parse_with_os(key, cx.platform_info().os)
        .unwrap()
        .with_simulated_ime();
    window.dispatch_event(
        KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: true,
        }
        .to_platform_input(),
        cx,
    );
    window.dispatch_event(KeyUpEvent { keystroke }.to_platform_input(), cx);
    preference.get().expect("missing keystroke")
}

#[gpui_kit::test]
fn command_palette_types_directly_and_closes_on_first_escape(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("command-input");
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);
    common::input(window, ":", cx);
    cx.update_window(window, |_, window, cx| {
        for key in ["p", "i"] {
            assert_eq!(text_key(window, key, cx), InputPreference::KeyBindings);
        }
        let Some(AnyInputState::Input(input)) = window.focused_input(cx) else {
            panic!("command palette input should be focused");
        };
        assert_eq!(input.read(cx).value().as_ref(), "pi");
        assert!(!input.read(cx).is_composing());
    })
    .unwrap();
    common::press(window, "escape", cx);
    assert!(!dialog_open(window, cx));
}

#[gpui_kit::test]
fn file_finder_allows_ime_and_stays_open_on_escape_during_preedit(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("finder-input");
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);
    common::input(window, "\\ff", cx);
    cx.update_window(window, |_, window, cx| {
        for key in ["p", "i"] {
            assert_eq!(text_key(window, key, cx), InputPreference::CharacterInput);
        }
        let Some(AnyInputState::Input(input)) = window.focused_input(cx) else {
            panic!("file finder input should be focused");
        };
        // Supply the uncommitted text that a Japanese IME would send for `pi`.
        input.update(cx, |state, cx| {
            assert!(state.value().is_empty());
            state.replace_and_mark_text_in_range(None, "ぴ", None, window, cx);
            assert!(state.is_composing());
        });
    })
    .unwrap();
    common::press(window, "escape", cx);
    assert!(dialog_open(window, cx));
    common::press(window, "escape", cx);
    assert!(!dialog_open(window, cx));
}

#[gpui_kit::test]
fn workspace_chords_save_and_visual_colon_work(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("keybind-router");
    ws.write("sample.txt", "hello world\nsecond line\n");
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);

    // Open sample.txt via \ff.
    common::input(window, "\\ff", cx);
    common::press(window, "enter", cx);

    // 1. Existing <Space>w saves edits cleanly.
    common::input(window, "i", cx);
    common::input(window, "hi ", cx);
    common::press(window, "escape", cx);
    common::input(window, " w", cx);
    assert_eq!(ws.read("sample.txt"), "hi hello world\nsecond line\n");

    // 2. Visual mode `:` opens CommandPalette and Escape restores Visual mode.
    common::input(window, "v", cx);
    common::input(window, ":", cx);
    assert!(dialog_open(window, cx));
    common::press(window, "escape", cx);
    assert!(
        file_status(window, cx).starts_with("VISUAL"),
        "cancelling Visual `:` should restore Visual mode"
    );
    common::press(window, "escape", cx);

    // 3. `s <C-c> sv` cancels pending `s` instead of interpreting `ss`, opening a right split.
    common::input(window, "s", cx);
    common::press(window, "ctrl-c", cx);
    common::input(window, "sv", cx);
    cx.update_window(window, |_, window, _| {
        assert!(
            window.find("fileview").bounds().origin.x < window.viewport_size().width * 0.5
                && window.find("fileview").bounds().size.width < window.viewport_size().width * 0.7,
            "sv after cancelled s should split horizontally (side-by-side)"
        );
    })
    .unwrap();
}
