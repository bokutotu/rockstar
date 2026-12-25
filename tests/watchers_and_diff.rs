mod common;

use std::{fs, path::Path, process::Command, time::Duration};

use gpui_kit::{
    AppContext as _, Background, Role, TestAppContext,
    component::ActiveTheme as _,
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
fn file_tree_shows_folder_and_file_type_icons(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("file-icons");
    ws.write("src/main.rs", "");
    ws.write("src/script.py", "");
    ws.write("Dockerfile", "");
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);

    common::input(window, "\\fe", cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.find_by_label("Source folder").visible());
    })
    .unwrap();
    common::press(window, "enter", cx);
    cx.update_window(window, |_, window, _| {
        let icons = window.find_all_by_role(Role::Image);
        for (path, label) in [
            ("src/", "Source folder (open)"),
            ("src/main.rs", "Rust"),
            ("src/script.py", "Python"),
            ("Dockerfile", "Docker"),
        ] {
            let row = window.find_by_label(path);
            assert!(
                icons.iter().any(|icon| icon.visible()
                    && icon.label() == Some(label)
                    && row.bounds().contains(&icon.bounds().center())),
                "expected a visible {label} icon on the {path} row"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn file_tree_shows_only_tracked_hidden_paths(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("hidden-paths");
    git_fast(&ws.dir, &["init", "-q", "-b", "main"]);
    ws.write(".gitignore", "ignored.txt\nci.yml\n");
    git_fast(&ws.dir, &["add", ".gitignore"]);
    git_fast(&ws.dir, &["commit", "-q", "-m", "init"]);
    ws.write("notes.txt", "");
    ws.write("ignored.txt", "");
    ws.write(".env", "");
    ws.write(".github/workflows/local.yml", "");
    let workflow = ".github/workflows/ci.yml";
    ws.write(workflow, "");
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);
    let assert_tree = |expected: &[&str], cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, _| {
            let rows = window.find_all_by_role(Role::TreeItem);
            let paths: Vec<_> = rows.iter().filter_map(|row| row.label()).collect();
            assert_eq!(paths, expected);
        })
        .unwrap();
    };

    common::input(window, "\\fe", cx);
    assert_tree(&[".gitignore", "notes.txt"], cx);

    // Headless windows disable OS watches, so request a refresh after index changes.
    git_fast(&ws.dir, &["add", "-f", workflow]);
    common::input(window, "r", cx);
    assert_tree(&[".github/", ".gitignore", "notes.txt"], cx);
    common::input(window, "kljl", cx);
    assert_tree(
        &[
            ".github/",
            ".github/workflows/",
            workflow,
            ".gitignore",
            "notes.txt",
        ],
        cx,
    );

    fs::remove_file(ws.dir.join(workflow)).unwrap();
    common::input(window, "r", cx);
    assert_tree(&[".gitignore", "notes.txt"], cx);
    ws.write(workflow, "");
    common::input(window, "r", cx);
    assert_tree(&[".github/", ".gitignore", "notes.txt"], cx);

    git_fast(&ws.dir, &["rm", "--cached", "-q", workflow]);
    common::input(window, "r", cx);
    assert_tree(&[".gitignore", "notes.txt"], cx);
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
    common::input(window, "yy", cx);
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

fn git_fast(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .status()
        .expect("run git");
    assert!(status.success(), "git {args:?} failed");
}

fn assert_clipboard(cx: &mut TestAppContext, expected: &str) {
    let text = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(text.as_deref(), Some(expected));
}

#[gpui_kit::test]
fn diff_yank_paste_undo_and_save_survive_tree_navigation(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("diff-edit");
    git_fast(&ws.dir, &["init", "-q", "-b", "main"]);
    ws.write("a.txt", "first\r\nold\ttext\r\nlast\r\n");
    git_fast(&ws.dir, &["add", "a.txt"]);
    git_fast(&ws.dir, &["commit", "-q", "-m", "init"]);
    let original = "first\r\nnew\r\nextra\r\nlast\r\n";
    ws.write("a.txt", original);
    ws.write("b.txt", "other\n");
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);
    common::run_command(window, "diff", cx);

    // Copy across an alignment spacer: no line numbers, expanded tabs or fake lines.
    common::input(window, "sl", cx);
    common::press(window, "tab", cx);
    common::input(window, "2G2yy", cx);
    assert_clipboard(cx, "old\ttext\nlast\n");
    common::input(window, "dd", cx);
    common::press(window, "tab", cx);
    common::input(window, "2G\"+p", cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find(("diff-old-line", 2usize)).value(),
            Some("old\ttext")
        );
        assert_eq!(
            window.find(("diff-new-line", 2usize)).value(),
            Some("old\ttext")
        );
    })
    .unwrap();
    common::input(window, "u", cx);
    common::input(window, "ggA", cx);
    common::input(window, "変更", cx);
    common::press(window, "escape", cx);
    assert_eq!(ws.read("a.txt"), original);

    // The ordinary editor and diff share a single buffer and undo history.
    common::press(window, "ctrl-n", cx);
    common::input(window, "ggyy", cx);
    assert_clipboard(cx, "first変更\n");
    common::press(window, "ctrl-p", cx);
    common::input(window, "shrj", cx);
    common::press(window, "enter", cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find(("diff-new-line", 0usize)).value(),
            Some("other")
        );
    })
    .unwrap();
    common::input(window, "k", cx);
    common::press(window, "enter", cx);
    common::input(window, "sl", cx);
    common::run_command(window, "w", cx);
    assert_eq!(ws.read("a.txt"), "first変更\r\nnew\r\nextra\r\nlast\r\n");
    // The palette must restore the active editor, not the file tree.
    common::input(window, "ggyy", cx);
    assert_clipboard(cx, "first変更\n");
}

#[gpui_kit::test]
fn diff_mouse_copy_and_paste_into_worktree_only(cx: &mut TestAppContext) {
    use gpui_kit::{point, px};
    let ws = common::TempWorkspace::new("diff-mouse");
    git_fast(&ws.dir, &["init", "-q", "-b", "main"]);
    ws.write("a.txt", "before\n");
    git_fast(&ws.dir, &["add", "a.txt"]);
    git_fast(&ws.dir, &["commit", "-q", "-m", "init"]);
    ws.write("a.txt", "after\n");
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);
    common::run_command(window, "diff", cx);
    cx.update_window(window, |_, window, cx| {
        let gutter = window.find(("diff-old-line", 0usize)).bounds();
        let start = point(gutter.right() + px(2.), gutter.center().y);
        window.drag(start, start + point(px(150.), px(0.)), cx);
    })
    .unwrap();
    common::settle(window, cx);
    common::press(window, "ctrl-c", cx);
    assert_clipboard(cx, "before");
    cx.update_window(window, |_, window, cx| {
        let gutter = window.find(("diff-new-line", 0usize)).bounds();
        let editor = window.find("diff-new-editor").bounds();
        let pos = point(gutter.right() + px(2.), gutter.center().y);
        window.click_at("diff-new-editor", pos - editor.origin, cx);
    })
    .unwrap();
    common::settle(window, cx);
    common::input(window, "v$", cx);
    common::press(window, "ctrl-v", cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find(("diff-new-line", 0usize)).value(),
            Some("before")
        );
    })
    .unwrap();
    common::input(window, "u0i", cx);
    common::press(window, "ctrl-v", cx);
    common::press(window, "escape", cx);
    common::run_command(window, "w", cx);
    assert_eq!(ws.read("a.txt"), "beforeafter\n");
    common::run_command(window, "stage", cx);
    common::input(window, "sl", cx);
    common::input(window, "dd", cx);
    common::press(window, "ctrl-v", cx);
    common::press(window, "escape", cx);
    common::input(window, "yy", cx);
    assert_clipboard(cx, "beforeafter\n");
    assert_eq!(ws.read("a.txt"), "beforeafter\n");
}

#[gpui_kit::test]
fn diff_scroll_keeps_comment_gutters_aligned_after_edit(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("diff-scroll");
    git_fast(&ws.dir, &["init", "-q", "-b", "main"]);
    let source: String = (1..=100).map(|i| format!("line {i}\n")).collect();
    ws.write("a.txt", &source);
    git_fast(&ws.dir, &["add", "a.txt"]);
    git_fast(&ws.dir, &["commit", "-q", "-m", "init"]);
    ws.write("a.txt", &format!("extra\n{source}"));
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);
    common::run_command(window, "diff", cx);
    common::input(window, "slO", cx);
    common::input(window, "another", cx);
    common::press(window, "escape", cx);
    common::input(window, "G", cx);
    cx.update_window(window, |_, window, cx| {
        let left = window.find(("diff-old-line", 101usize));
        let right = window.find(("diff-new-line", 101usize));
        assert_eq!(left.value(), Some("line 100"));
        assert_eq!(right.value(), left.value());
        assert_eq!(right.bounds().top(), left.bounds().top());
        window.click(("diff-old-line", 101usize), cx);
    })
    .unwrap();
    common::settle(window, cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("save-review-comment").is_some());
    })
    .unwrap();
}

/// Observe rendered gutter change bars strictly from painted quads inside `fileview`,
/// deriving row geometry from the line-1 cursor block (no internal metrics or hardcoded constants).
fn gutter_change_bars(
    window: gpui_kit::AnyWindowHandle,
    line_count: usize,
    cx: &mut TestAppContext,
) -> Vec<(bool, bool)> {
    cx.update_window(window, |_, window, cx| {
        let fg_color = cx.theme().foreground;
        let fg_fill = Background::from(fg_color);
        let branch_fill = Background::from(cx.theme().info);
        let uncommitted_fill = Background::from(cx.theme().warning);
        let fv = window.find("fileview").bounds();
        let left = f32::from(fv.origin.x);
        let right = left + f32::from(fv.size.width);
        let top = f32::from(fv.origin.y);
        let bottom = top + f32::from(fv.size.height);
        let scale = window.scale_factor();

        window.draw(cx).clear(cx);
        let quads = window.painted_quads();

        let (row0_y, line_height) = quads
            .iter()
            .filter_map(|q| {
                let x = q.bounds.origin.x.0 / scale;
                let y = q.bounds.origin.y.0 / scale;
                let w = q.bounds.size.width.0 / scale;
                let h = q.bounds.size.height.0 / scale;
                let is_cursor = q.background == fg_fill
                    || (q.border_color == fg_color && q.border_widths.top.0 > 0.);
                (is_cursor
                    && x >= left
                    && x < right
                    && y >= top
                    && y < bottom
                    && w > 2.
                    && w < 40.
                    && h > 4.
                    && h < 60.)
                    .then_some((y, h))
            })
            .next()
            .expect("expected block cursor quad on line 1");

        let mut rows = vec![(false, false); line_count];
        let mut spans: Vec<(Option<(f32, f32)>, Option<(f32, f32)>)> = vec![(None, None); line_count];

        for q in &quads {
            let x = q.bounds.origin.x.0 / scale;
            let y = q.bounds.origin.y.0 / scale;
            let w = q.bounds.size.width.0 / scale;
            let h = q.bounds.size.height.0 / scale;
            if x < left
                || x >= right
                || y < top
                || y >= bottom
                || w >= h
                || (h - line_height).abs() > 1.0
            {
                continue;
            }
            let is_branch = q.background == branch_fill;
            let is_uncommitted = q.background == uncommitted_fill;
            if !is_branch && !is_uncommitted {
                continue;
            }
            let line = ((y - row0_y) / line_height).round() as isize;
            if line >= 0 && (line as usize) < line_count {
                let idx = line as usize;
                if is_branch {
                    rows[idx].0 = true;
                    spans[idx].0 = Some((x, x + w));
                }
                if is_uncommitted {
                    rows[idx].1 = true;
                    spans[idx].1 = Some((x, x + w));
                }
            }
        }

        for (idx, (branch, uncommitted)) in spans.into_iter().enumerate() {
            if let (Some((_, b_right)), Some((w_left, _))) = (branch, uncommitted) {
                assert!(
                    b_right <= w_left + 0.01,
                    "line {idx}: expected non-overlapping side-by-side double bars (branch right={b_right}, uncommitted left={w_left})"
                );
            }
        }
        rows
    })
    .unwrap()
}

#[gpui_kit::test]
fn file_view_gutter_shows_branch_uncommitted_and_double_changes(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("file-git-gutter");
    git_fast(&ws.dir, &["init", "-q", "-b", "main"]);
    ws.write("a.txt", "keep\nbranch_only\nbranch_and_wip\nwip_only\n");
    git_fast(&ws.dir, &["add", "a.txt"]);
    git_fast(&ws.dir, &["commit", "-q", "-m", "base"]);

    git_fast(&ws.dir, &["checkout", "-q", "-b", "feature"]);
    ws.write(
        "a.txt",
        "keep\nbranch_edited\nbranch_and_wip_committed\nwip_only\n",
    );
    git_fast(&ws.dir, &["commit", "-q", "-am", "branch change"]);

    // Advance `main` on `keep` after branching so `main != merge-base`:
    // comparing against `main` HEAD instead of `merge-base` would falsely color line 1.
    git_fast(&ws.dir, &["checkout", "-q", "main"]);
    ws.write(
        "a.txt",
        "keep_on_main\nbranch_only\nbranch_and_wip\nwip_only\n",
    );
    git_fast(&ws.dir, &["commit", "-q", "-am", "advance main"]);
    git_fast(&ws.dir, &["checkout", "-q", "feature"]);

    let window = common::open_app_fast(&ws.dir, HeadlessHooks::default(), cx);
    common::type_keys(window, "\\ff", cx);
    common::sync_frame(window, cx);
    common::tap_key(window, "enter", cx);
    common::sync_frame(window, cx);

    // 1. Initial open: only committed branch changes are colored (`keep` stays uncolored).
    assert_eq!(
        gutter_change_bars(window, 4, cx),
        vec![(false, false), (true, false), (true, false), (false, false)]
    );

    // 2. Live edit committed line 3 (double bar) and untouched line 4 (uncommitted only).
    common::type_keys(window, "3Gx4Gxgg", cx);
    assert_eq!(
        gutter_change_bars(window, 4, cx),
        vec![
            (false, false),
            (true, false),
            (true, true),
            (false, true),
        ]
    );

    // 3. Insert a line above: new line is uncommitted-only, committed/double bars shift down.
    common::type_keys(window, "O", cx);
    common::tap_key(window, "escape", cx);
    assert_eq!(
        gutter_change_bars(window, 5, cx),
        vec![
            (false, true),
            (false, false),
            (true, false),
            (true, true),
            (false, true),
        ]
    );

    // 4. Save, commit externally, and reactivate window: uncommitted markers clear to branch-only.
    common::type_keys(window, ":", cx);
    common::sync_frame(window, cx);
    common::type_keys(window, "w", cx);
    common::tap_key(window, "enter", cx);
    common::sync_frame(window, cx);
    git_fast(&ws.dir, &["commit", "-q", "-am", "commit wip"]);
    cx.update_window(window, |_, window, _| window.activate_window())
        .unwrap();
    common::sync_frame(window, cx);
    assert_eq!(
        gutter_change_bars(window, 5, cx),
        vec![
            (true, false),
            (false, false),
            (true, false),
            (true, false),
            (true, false),
        ]
    );
}
