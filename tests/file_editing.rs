mod common;

use gpui_kit::{AppContext as _, TestAppContext, point, px, size, test::TestWindowExt as _};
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
fn opens_edits_searches_and_saves_file_through_headless_app(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("file-edit");
    let path = ws.write("notes.txt", "first line\nsecond needle line\nthird line\n");
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);

    // Open the file via the workspace file finder (\ff).
    common::input(window, "\\ff", cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find(("file-candidate", 0usize)).label(),
            Some("notes.txt")
        );
    })
    .unwrap();
    common::press(window, "enter", cx);

    let expected_file = format!("File {}", path.display());
    cx.update_window(window, |_, window, _| {
        assert_eq!(window.find("fileview").label(), Some(expected_file.as_str()));
    })
    .unwrap();
    let status = file_status(window, cx);
    assert!(status.starts_with("NORMAL · 1:1 · Saved"), "got {status:?}");

    // Navigate with Vim motions and search.
    common::input(window, "G", cx);
    let status = file_status(window, cx);
    assert!(status.starts_with("NORMAL · 3:1 · Saved"), "got {status:?}");

    common::input(window, "gg", cx);
    common::input(window, "/needle", cx);
    common::press(window, "enter", cx);
    let status = file_status(window, cx);
    assert!(status.starts_with("NORMAL · 2:8 · Saved"), "got {status:?}");

    // Insert text, verify dirty status, save with :w, and confirm disk contents.
    common::input(window, "i", cx);
    common::input(window, "found ", cx);
    common::press(window, "escape", cx);
    let status = file_status(window, cx);
    assert!(status.contains("Modified"), "expected Modified in {status:?}");

    common::run_command(window, "w", cx);
    let status = file_status(window, cx);
    assert!(status.contains("Saved"), "expected Saved in {status:?}");
    assert_eq!(
        ws.read("notes.txt"),
        "first line\nsecond found needle line\nthird line\n"
    );
}

#[gpui_kit::test]
fn yanks_replace_the_clipboard_but_deletes_leave_it_intact(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("file-yank");
    ws.write("notes.txt", "選択範囲\n次の行\n削除する行\n");
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);
    common::input(window, "\\ff", cx);
    common::press(window, "enter", cx);

    for (keys, expected) in [
        ("vly", "選択"),
        ("yy", "選択範囲\n"),
        ("jyy", "次の行\n"),
        ("jdd", "次の行\n"),
    ] {
        common::input(window, keys, cx);
        let text = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(text.as_deref(), Some(expected), "after {keys}");
    }
}

fn first_line_column(status: &str) -> usize {
    status
        .strip_prefix("NORMAL · 1:")
        .and_then(|s| s.split_once(" · "))
        .and_then(|(col, _)| col.parse().ok())
        .unwrap_or_else(|| panic!("expected a cursor on line 1, got {status:?}"))
}

#[gpui_kit::test]
fn soft_wrap_keeps_click_and_edit_positions_across_resize(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("wrap-resize");
    let text = format!("a\t{}\nnext", "日本語のテスト".repeat(10));
    ws.write("wrap.txt", &text);
    let window = common::open_app_sized(&ws.dir, HeadlessHooks::default(), 380., 600., cx);
    common::input(window, "\\ff", cx);
    common::press(window, "enter", cx);

    // Click directly below the first character. This is still source line 1.
    let first = common::file_cursor(window, cx);
    let second_row = first.origin + point(px(0.), first.size.height);
    cx.update_window(window, |_, window, cx| {
        let editor = window.find("fileview").bounds();
        let click = second_row + point(px(1.), first.size.height * 0.5);
        window.click_at("fileview", click - editor.origin, cx);
    })
    .unwrap();
    common::settle(window, cx);
    let status = file_status(window, cx);
    let col = first_line_column(&status);
    assert!(col > 3 && status.contains("Saved"), "got {status:?}");
    assert_eq!(common::file_cursor(window, cx).origin, second_row);

    cx.simulate_window_resize(window, size(px(2000.), px(600.)));
    common::settle(window, cx);
    assert_eq!(file_status(window, cx), status);
    let unwrapped = common::file_cursor(window, cx);
    assert_eq!(unwrapped.top(), first.top());
    assert!(unwrapped.left() > first.left());

    common::input(window, "i", cx);
    common::input(window, "!", cx);
    common::press(window, "escape", cx);
    common::run_command(window, "w", cx);
    let mut expected = text.clone();
    expected.insert(text.char_indices().nth(col - 1).unwrap().0, '!');
    assert_eq!(ws.read("wrap.txt"), expected);
    common::input(window, "j0", cx);
    assert!(file_status(window, cx).starts_with("NORMAL · 2:1 · Saved"));
    assert_eq!(common::file_cursor(window, cx).origin, second_row);
}

#[gpui_kit::test]
fn long_wrapped_line_scrolls_vertically_and_reflows_on_delete_and_undo(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("wrap-scroll");
    ws.write("long.txt", &"x".repeat(2000));
    let window = common::open_app_sized(&ws.dir, HeadlessHooks::default(), 400., 320., cx);
    common::input(window, "\\ff", cx);
    common::press(window, "enter", cx);
    let first = common::file_cursor(window, cx);

    common::input(window, "$", cx);
    assert_eq!(first_line_column(&file_status(window, cx)), 2000);
    let last = common::file_cursor(window, cx);
    assert!(last.top() > first.top());
    common::press(window, "ctrl-u", cx);
    assert!((2..2000).contains(&first_line_column(&file_status(window, cx))));
    assert_eq!(common::file_cursor(window, cx).top(), last.top());

    common::input(window, "0D", cx);
    assert!(file_status(window, cx).starts_with("NORMAL · 1:1 · Modified"));
    assert_eq!(common::file_cursor(window, cx).origin, first.origin);
    common::input(window, "u$", cx);
    assert!(file_status(window, cx).starts_with("NORMAL · 1:2000 · Saved"));
    assert_eq!(common::file_cursor(window, cx).origin, last.origin);
}

#[gpui_kit::test]
fn global_mark_remap_cached_search_and_fuzzy_finder_work(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("task1-checks");
    ws.write("alpha/beta/target.txt", "one\nalpha needle\nbeta needle\n");
    ws.write("other.txt", "other\n");
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);

    // Fuzzy finder ranks exact basename match first.
    common::input(window, "\\ff", cx);
    common::input(window, "targ", cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find(("file-candidate", 0usize)).label(),
            Some("alpha/beta/target.txt")
        );
    })
    .unwrap();
    common::press(window, "enter", cx);

    // Edit before placing first uppercase mark, then insert lines above it and jump back.
    common::input(window, "i", cx);
    common::input(window, "x", cx);
    common::press(window, "escape", cx);
    common::input(window, "3G", cx);
    common::input(window, "mA", cx);
    common::input(window, "gg", cx);
    common::input(window, "O", cx);
    common::input(window, "added", cx);
    common::press(window, "escape", cx);
    common::input(window, "`A", cx);
    let after_mark = file_status(window, cx);
    assert!(
        after_mark.starts_with("NORMAL · 4:1"),
        "mark A should remap after edit, got {after_mark:?}"
    );

    // Cached repeat search (n / N) cycles matches accurately.
    common::input(window, "gg", cx);
    common::input(window, "/needle", cx);
    common::press(window, "enter", cx);
    common::input(window, "n", cx);
    let second = file_status(window, cx);
    assert!(
        second.starts_with("NORMAL · 4:6"),
        "n should jump to second match, got {second:?}"
    );
    common::input(window, "N", cx);
    let first = file_status(window, cx);
    assert!(
        first.starts_with("NORMAL · 3:7"),
        "N should jump back to first match, got {first:?}"
    );
}

#[gpui_kit::test]
fn delta_undo_tree_branches_time_travel_and_clean_state_work(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("task4-undo");
    ws.write("doc.txt", "base\nsecond\n");
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);

    common::input(window, "\\ff", cx);
    common::press(window, "enter", cx);

    // Branch 1: joined insert `one`, then undo back to clean Saved state.
    common::input(window, "A", cx);
    common::input(window, " one", cx);
    common::press(window, "escape", cx);
    common::input(window, "u", cx);
    assert!(
        file_status(window, cx).contains("Saved"),
        "undoing back to saved node should restore Saved status"
    );

    // Branch 2: create alternate branch `two`, then time-travel `g-` to reach branch 1.
    common::input(window, "A", cx);
    common::input(window, " two", cx);
    common::press(window, "escape", cx);
    common::input(window, "g-", cx);
    common::run_command(window, "w", cx);
    assert_eq!(ws.read("doc.txt"), "base one\nsecond\n");

    // `g+` returns to branch 2.
    common::input(window, "g+", cx);
    common::run_command(window, "w", cx);
    assert_eq!(ws.read("doc.txt"), "base two\nsecond\n");
}
