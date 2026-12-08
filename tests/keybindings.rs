mod common;

use gpui_kit::{
    AppContext as _, EntityInputHandler as _, TestAppContext,
    component::{WindowExt as _, input::AnyInputState},
    test::TestWindowExt as _,
};
use rockstar::HeadlessHooks;

fn file_status(window: gpui_kit::AnyWindowHandle, cx: &mut TestAppContext) -> String {
    cx.update_window(window, |_, window, _| {
        window
            .find("file-status")
            .label()
            .expect("file-status label")
            .to_owned()
    })
    .unwrap()
}

#[gpui_kit::test]
fn workspace_chords_save_visual_colon_and_ime_escape_work(cx: &mut TestAppContext) {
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
    cx.update_window(window, |_, window, cx| {
        assert!(window.has_active_dialog(cx), "Visual `:` should open command palette");
    })
    .unwrap();

    // 3. Escape during IME preedit leaves CommandPalette open instead of dismissing it.
    cx.update_window(window, |_, window, cx| {
        let Some(AnyInputState::Input(input)) = window.focused_input(cx) else {
            panic!("command palette input should be focused");
        };
        input.update(cx, |state, cx| {
            state.replace_and_mark_text_in_range(None, "nihon", None, window, cx);
        });
    })
    .unwrap();
    common::press(window, "escape", cx);
    cx.update_window(window, |_, window, cx| {
        assert!(window.has_active_dialog(cx), "Escape during IME preedit must not close palette");
    })
    .unwrap();

    // Dismiss palette and confirm Visual mode restored.
    common::press(window, "escape", cx);
    assert!(
        file_status(window, cx).starts_with("VISUAL"),
        "cancelling Visual `:` should restore Visual mode"
    );
    common::press(window, "escape", cx);

    // 4. `s <C-c> sv` cancels pending `s` instead of interpreting `ss`, opening a right split.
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
