mod common;

use std::{fs, path::Path, process::Command, time::Duration};

use gpui_kit::{
    AppContext as _, Role, TestAppContext,
    test::{TestQueryExt as _, TestWindowExt as _},
};
use rockstar::HeadlessHooks;

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .args(args)
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}

#[gpui_kit::test]
fn activation_reload_hidden_tree_selection_and_diff_stage_unstage_work(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("watchers-diff");
    git(&ws.dir, &["init", "-b", "main"]);
    git(&ws.dir, &["config", "user.email", "test@example.com"]);
    git(&ws.dir, &["config", "user.name", "Test"]);
    let file = ws.write("b.txt", "alpha\n");
    git(&ws.dir, &["add", "b.txt"]);
    git(&ws.dir, &["commit", "-m", "init"]);

    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);

    // Open b.txt via fuzzy finder.
    common::input(window, "\\ff", cx);
    common::input(window, "b.txt", cx);
    common::press(window, "enter", cx);

    // 1. In-place same-length edit with original mtime restored reloads on activation.
    let original_mtime = fs::metadata(&file).unwrap().modified().unwrap();
    fs::write(&file, "bravo\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(original_mtime)
        .unwrap();
    cx.update_window(window, |_, window, _| window.activate_window())
        .unwrap();
    cx.background_executor
        .advance_clock(Duration::from_millis(100));
    common::settle(window, cx);
    common::input(window, "\"+yy", cx);
    cx.update(|cx| {
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("bravo\n".to_string())
        );
    });

    // 2. Hiding the tree, adding an earlier-sorting directory, and re-showing keeps b.txt selected at row 1.
    common::input(window, "\\fe", cx);
    common::input(window, "\\fe", cx);
    fs::create_dir(ws.dir.join("aaa")).unwrap();
    common::input(window, "\\fe", cx);
    cx.update_window(window, |_, window, _| {
        let entry = window.find(("tree-entry", 1usize));
        assert_eq!((entry.label(), entry.selected()), (Some("b.txt"), Some(true)));
    })
    .unwrap();

    // 3. Opening :diff, editing the already-modified file again, and pressing `r` reloads the body.
    common::press(window, "escape", cx);
    common::run_command(window, "diff", cx);
    fs::write(&file, "charlie\n").unwrap();
    common::input(window, "r", cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(window.find(("diff-new-line", 0usize)).value(), Some("charlie"));
    })
    .unwrap();

    // 4. :stage moves b.txt into the Staged section.
    common::run_command(window, "stage", cx);
    cx.update_window(window, |_, window, _| {
        let has_staged = window
            .find_all_by_role(Role::TreeItem)
            .into_iter()
            .any(|item| item.label() == Some("Staged M b.txt"));
        assert!(has_staged, "expected b.txt in Staged section after :stage");
    })
    .unwrap();

    // 5. :unstage returns b.txt to the Unstaged section.
    common::run_command(window, "unstage", cx);
    cx.update_window(window, |_, window, _| {
        let has_unstaged = window
            .find_all_by_role(Role::TreeItem)
            .into_iter()
            .any(|item| item.label() == Some("Unstaged M b.txt"));
        assert!(
            has_unstaged,
            "expected b.txt in Unstaged section after :unstage"
        );
    })
    .unwrap();
}
