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
