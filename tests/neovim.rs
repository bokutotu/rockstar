mod common;

use gpui_kit::{AppContext as _, TestAppContext, test::TestWindowExt as _};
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
fn neovim_macro_sync_dot_operator_cancel_visual_block_and_ex_commands_work(
    cx: &mut TestAppContext,
) {
    let ws = common::TempWorkspace::new("neovim-core");
    ws.write("empty.txt", "");
    ws.write("block.txt", "a\nbb\nccc\na界b\n");
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);

    // 1. Macro recording captures Insert text + synchronous `..` repeat works without yielding.
    common::input(window, "\\ff", cx);
    common::input(window, "empty", cx);
    common::press(window, "enter", cx);
    common::input(window, "qa", cx);
    common::input(window, "A", cx);
    common::input(window, "界", cx);
    common::press(window, "escape", cx);
    common::input(window, "..", cx);
    common::input(window, "q", cx);
    common::input(window, "@a", cx);
    // Let macro playback ticks settle.
    for _ in 0..8 {
        cx.background_executor
            .advance_clock(std::time::Duration::from_millis(20));
        common::settle(window, cx);
    }
    common::run_command(window, "w", cx);
    assert_eq!(ws.read("empty.txt"), "界界界界界界");

    // 2. Invalid operator-pending chords (`dma`, `dzz`) cancel cleanly without leaking `a`.
    common::input(window, "dma", cx);
    common::input(window, "dzz", cx);
    common::run_command(window, "w", cx);
    assert_eq!(ws.read("empty.txt"), "界界界界界界");

    // 3 & 4. Visual-Block `$A` appends at ragged EOLs and `rX` replaces wide char by display cells.
    common::input(window, "\\ff", cx);
    common::input(window, "block", cx);
    common::press(window, "enter", cx);
    common::press(window, "ctrl-v", cx);
    common::input(window, "2j$A", cx);
    common::input(window, "!", cx);
    common::press(window, "escape", cx);
    // Jump to line 4 via Ex `:4`, move onto `界`, replace with `X` in Visual-Block.
    common::run_command(window, "4", cx);
    assert!(
        file_status(window, cx).starts_with("NORMAL · 4:1"),
        "Ex `:4` should jump to line 4"
    );
    common::input(window, "l", cx);
    common::press(window, "ctrl-v", cx);
    common::input(window, "rX", cx);

    // 5. `:vs` duplicates split and `:wq` saves and closes the split pane cleanly.
    common::run_command(window, "vs", cx);
    common::run_command(window, "wq", cx);
    assert_eq!(ws.read("block.txt"), "a!\nbb!\nccc!\naXXb\n");
}
