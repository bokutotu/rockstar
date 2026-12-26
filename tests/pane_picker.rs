mod common;

use common::{TempWorkspace, input, press};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Role, TestAppContext, Window, px,
    test::{ElementSnapshot, TestQueryExt as _, TestWindowExt as _},
};
use rockstar::HeadlessHooks;

fn find_file(window: AnyWindowHandle, name: &str, cx: &mut TestAppContext) {
    input(window, "\\ff", cx);
    input(window, name, cx);
    press(window, "enter", cx);
}

fn split(cx: &mut TestAppContext) -> (TempWorkspace, AnyWindowHandle) {
    let ws = TempWorkspace::new("pane-picker");
    for name in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        ws.write(name, &format!("{name}\n"));
    }
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);
    // Populate both panes without using the picker under test.
    find_file(window, "b.txt", cx);
    find_file(window, "a.txt", cx);
    input(window, "sv", cx);
    press(window, "ctrl-n", cx);
    assert_open(window, &["a.txt", "b.txt"], 1, cx);
    (ws, window)
}

fn files(window: &Window, expected: &[&str]) -> Vec<ElementSnapshot> {
    // The query orders the actual editor rectangles from top to bottom, then left to right.
    let views = window.find_all("fileview");
    assert_eq!(views.len(), expected.len());
    for (view, name) in views.iter().zip(expected) {
        assert!(view.visible());
        assert_eq!(view.label().unwrap().rsplit('/').next(), Some(*name));
    }
    views
}

fn assert_open(
    window: AnyWindowHandle,
    expected: &[&str],
    focused: usize,
    cx: &mut TestAppContext,
) {
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("pane-picker").is_none());
        let views = files(window, expected);
        assert_eq!(views[focused].focused(), Some(true));
    })
    .unwrap();
}

fn assert_picking(window: AnyWindowHandle, unchanged: &[&str], cx: &mut TestAppContext) {
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("file-finder-status").is_none());
        let views = files(window, unchanged);
        let choices = window.within("pane-picker").find_all_by_role(Role::Button);
        assert_eq!(choices.len(), views.len());
        for (i, view) in views.iter().enumerate() {
            let number = (i + 1).to_string();
            let choice = choices.iter().find(|c| c.label() == Some(&number)).unwrap();
            assert!(choice.visible());
            let offset = choice.bounds().center() - view.bounds().center();
            assert!(
                offset.x.abs() <= px(1.) && offset.y.abs() <= px(1.),
                "{offset:?}"
            );
        }
    })
    .unwrap();
}

#[gpui_kit::test]
fn single_pane_opens_immediately_from_tree_and_finder(cx: &mut TestAppContext) {
    let ws = TempWorkspace::new("single-pane");
    ws.write("a.txt", "a\n");
    ws.write("b.txt", "b\n");
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);
    input(window, "\\fe", cx);
    press(window, "enter", cx);
    assert_open(window, &["a.txt"], 0, cx);
    find_file(window, "b.txt", cx);
    assert_open(window, &["b.txt"], 0, cx);
}

#[gpui_kit::test]
fn finder_waits_for_accept_then_one_opens_in_left_pane(cx: &mut TestAppContext) {
    let (_ws, window) = split(cx);
    input(window, "\\ff", cx);
    input(window, "c.txt", cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find(("file-candidate", 0usize)).label(),
            Some("c.txt")
        );
        assert!(window.try_find("pane-picker").is_none());
        files(window, &["a.txt", "b.txt"]);
    })
    .unwrap();
    press(window, "enter", cx);
    assert_picking(window, &["a.txt", "b.txt"], cx);
    input(window, "1", cx);
    assert_open(window, &["c.txt", "b.txt"], 0, cx);
}

#[gpui_kit::test]
fn tree_selection_then_two_opens_in_right_pane(cx: &mut TestAppContext) {
    let (_ws, window) = split(cx);
    input(window, "sh", cx);
    input(window, "\\fe", cx);
    input(window, "jj", cx);
    press(window, "enter", cx);
    assert_picking(window, &["a.txt", "b.txt"], cx);
    input(window, "2", cx);
    assert_open(window, &["a.txt", "c.txt"], 1, cx);
    input(window, "yy", cx);
    let text = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(text.as_deref(), Some("c.txt\n"));
}

#[gpui_kit::test]
fn nested_splits_show_three_centered_numbers_and_accept_clicks(cx: &mut TestAppContext) {
    let (_ws, window) = split(cx);
    input(window, "sh", cx);
    common::run_command(window, "sp", cx);
    find_file(window, "c.txt", cx);
    assert_picking(window, &["a.txt", "b.txt", "a.txt"], cx);
    cx.update_window(window, |_, window, cx| {
        window.click(("pane-choice", 2usize), cx)
    })
    .unwrap();
    common::settle(window, cx);
    assert_open(window, &["a.txt", "c.txt", "a.txt"], 1, cx);
}

#[gpui_kit::test]
fn enter_uses_the_pane_active_before_opening_the_tree(cx: &mut TestAppContext) {
    let (_ws, window) = split(cx);
    input(window, "\\fe", cx);
    cx.update_window(window, |_, window, cx| {
        window.click(("tree-entry", 2usize), cx)
    })
    .unwrap();
    common::settle(window, cx);
    assert_picking(window, &["a.txt", "b.txt"], cx);
    press(window, "enter", cx);
    assert_open(window, &["a.txt", "c.txt"], 1, cx);
}

#[gpui_kit::test]
fn nonexistent_number_keeps_the_picker_open(cx: &mut TestAppContext) {
    let (_ws, window) = split(cx);
    find_file(window, "c.txt", cx);
    input(window, "9", cx);
    assert_picking(window, &["a.txt", "b.txt"], cx);
    input(window, "1", cx);
    assert_open(window, &["c.txt", "b.txt"], 0, cx);
}

#[gpui_kit::test]
fn ten_panes_wait_for_both_digits(cx: &mut TestAppContext) {
    let ws = TempWorkspace::new("ten-panes");
    ws.write("a.txt", "a\n");
    ws.write("b.txt", "b\n");
    let window = common::open_app_sized(&ws.dir, HeadlessHooks::default(), 1920., 720., cx);
    find_file(window, "a.txt", cx);
    for _ in 0..9 {
        common::run_command(window, "vs", cx);
    }
    input(window, "sh", cx);
    find_file(window, "b.txt", cx);
    input(window, "1", cx);
    cx.update_window(window, |_, window, _| {
        files(window, &["a.txt"; 10]);
        let picker = window.within("pane-picker");
        assert!(picker.find_by_label("01").visible());
        assert!(picker.find_by_label("10").visible());
    })
    .unwrap();
    input(window, "0", cx);
    let mut expected = ["a.txt"; 10];
    expected[9] = "b.txt";
    assert_open(window, &expected, 9, cx);
}

#[gpui_kit::test]
fn escape_discards_the_pending_file(cx: &mut TestAppContext) {
    let (_ws, window) = split(cx);
    find_file(window, "c.txt", cx);
    assert_picking(window, &["a.txt", "b.txt"], cx);
    press(window, "escape", cx);
    assert_open(window, &["a.txt", "b.txt"], 1, cx);
    find_file(window, "d.txt", cx);
    input(window, "1", cx);
    assert_open(window, &["d.txt", "b.txt"], 0, cx);
}

#[gpui_kit::test]
fn expanding_a_directory_does_not_start_pane_selection(cx: &mut TestAppContext) {
    let ws = TempWorkspace::new("pane-picker-directory");
    ws.write("src/main.txt", "main\n");
    let window = common::open_app(&ws.dir, HeadlessHooks::default(), cx);
    input(window, "sv", cx);
    input(window, "\\fe", cx);
    press(window, "enter", cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.find_by_label("src/main.txt").visible());
        assert!(window.try_find("pane-picker").is_none());
    })
    .unwrap();
}
