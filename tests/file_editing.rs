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
