mod common;

use std::{
    path::Path,
    sync::{Arc, Mutex},
};

use gpui_kit::{
    AnyWindowHandle, AppContext as _, TestAppContext, point, px, test::TestWindowExt as _,
};
use rockstar::{
    HeadlessHooks,
    agent::{self, AgentBackend, AgentEvent, OpenedChat},
};
use url::Url;

fn numbered_lines(count: usize) -> String {
    (1..=count)
        .map(|i| format!("line {i:02} abcdefghijklmnopqrstuvwxyz\n"))
        .collect()
}

fn open_chat_app(
    root: &Path,
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, async_channel::Sender<AgentEvent>) {
    let backends: Arc<Mutex<Vec<AgentBackend>>> = Arc::new(Mutex::new(Vec::new()));
    let backends_for_hook = backends.clone();
    let hooks = HeadlessHooks {
        connect: Arc::new(move |_, _, _| {
            let (agent, backend) = agent::channel();
            backends_for_hook.lock().unwrap().push(backend);
            Ok(OpenedChat {
                agent,
                messages: Vec::new(),
                status: Default::default(),
            })
        }),
        ..HeadlessHooks::default()
    };
    let window = common::open_app_sized(root, hooks, 1000., 700., cx);
    common::run_command(window, "pi", cx);
    let events = backends.lock().unwrap()[0].events.clone();
    (window, events)
}

fn send_and_click_link(
    window: AnyWindowHandle,
    events: &async_channel::Sender<AgentEvent>,
    index: usize,
    href: &str,
    cx: &mut TestAppContext,
) {
    // Use a wide link label so clicking inside the body row hits the link reliably.
    let markdown = format!("[open link target here]({href})");
    events.try_send(AgentEvent::UserMessage(markdown)).unwrap();
    common::settle(window, cx);
    cx.update_window(window, |_, window, cx| {
        let msg = window.find(("message", index));
        let click_offset = point(px(36.), msg.bounds().size.height - px(6.));
        window.click_at(("message", index), click_offset, cx);
    })
    .unwrap();
    common::settle(window, cx);
}

fn assert_file_opened(window: AnyWindowHandle, path: &Path, line_col: &str, cx: &mut TestAppContext) {
    let expected_file = format!("File {}", path.display());
    cx.update_window(window, |_, window, _| {
        let fileview = window.find("fileview");
        assert_eq!(fileview.label(), Some(expected_file.as_str()));
        let status = window.find("file-status");
        let label = status.label().expect("file-status label");
        assert!(
            label.contains(line_col),
            "expected file-status {label:?} to contain cursor position {line_col:?}"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn clicking_agy_file_uri_links_opens_file_at_expected_position(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("md-agy");
    let file = ws.write("src/workspace.rs", &numbered_lines(30));
    let uri = Url::from_file_path(&file).unwrap();
    let (window, events) = open_chat_app(&ws.dir, cx);

    send_and_click_link(window, &events, 0, uri.as_str(), cx);
    assert_file_opened(window, &file, "1:1", cx);

    send_and_click_link(window, &events, 1, &format!("{uri}#L10"), cx);
    assert_file_opened(window, &file, "10:1", cx);

    send_and_click_link(window, &events, 2, &format!("{uri}#L12-L20"), cx);
    assert_file_opened(window, &file, "12:1", cx);

    send_and_click_link(window, &events, 3, &format!("{uri}#L10C5-L20C8"), cx);
    assert_file_opened(window, &file, "10:5", cx);
}

#[gpui_kit::test]
fn clicking_codex_absolute_path_links_opens_file_at_line_and_column(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("md-codex");
    let file = ws.write("backend/src/Routes.hs", &numbered_lines(30));
    let (window, events) = open_chat_app(&ws.dir, cx);

    send_and_click_link(window, &events, 0, &format!("{}:18", file.display()), cx);
    assert_file_opened(window, &file, "18:1", cx);

    send_and_click_link(window, &events, 1, &format!("{}:18:5", file.display()), cx);
    assert_file_opened(window, &file, "18:5", cx);

    send_and_click_link(window, &events, 2, &format!("{}:14-24", file.display()), cx);
    assert_file_opened(window, &file, "14:1", cx);
}

#[gpui_kit::test]
fn clicking_relative_and_percent_encoded_links_opens_expected_files(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("md-pi");
    let file = ws.write("infra/access.tf", &numbered_lines(30));
    let spaced = ws.write("docs/my notes.md", &numbered_lines(10));
    let makefile = ws.write("Makefile", &numbered_lines(10));
    let guide = ws.write("docs/guide.md", "[open parent relative file](../infra/access.tf#L7)\n");
    let (window, events) = open_chat_app(&ws.dir, cx);

    send_and_click_link(window, &events, 0, "infra/access.tf#L21", cx);
    assert_file_opened(window, &file, "21:1", cx);

    send_and_click_link(window, &events, 1, "docs/my%20notes.md#L2", cx);
    assert_file_opened(window, &spaced, "2:1", cx);

    send_and_click_link(window, &events, 2, "Makefile:1", cx);
    assert_file_opened(window, &makefile, "1:1", cx);

    // Open docs/guide.md, toggle Markdown preview, and click its ../ relative link.
    send_and_click_link(window, &events, 3, "docs/guide.md", cx);
    assert_file_opened(window, &guide, "1:1", cx);
    common::run_command(window, "markdown", cx);
    cx.update_window(window, |_, window, cx| {
        window.click_at("markdown-preview-content", point(px(40.), px(32.)), cx);
    })
    .unwrap();
    common::settle(window, cx);
    assert_file_opened(window, &file, "7:1", cx);
}

#[gpui_kit::test]
fn external_urls_directories_missing_files_and_outside_paths_are_rejected(
    cx: &mut TestAppContext,
) {
    let ws = common::TempWorkspace::new("md-reject");
    let outside = common::TempWorkspace::new("md-outside");
    let outside_file = outside.write("secret.txt", "nope\n");
    ws.write("src/lib.rs", "fn main() {}\n");
    let outside_uri = Url::from_file_path(&outside_file).unwrap();
    let (window, events) = open_chat_app(&ws.dir, cx);

    let rejected = [
        "https://example.com/a.rs".to_string(),
        "mailto:test@example.com".to_string(),
        "#heading".to_string(),
        "src".to_string(),
        "src/missing.rs".to_string(),
        outside_file.display().to_string(),
        outside_uri.as_str().to_string(),
    ];

    for (index, href) in rejected.iter().enumerate() {
        send_and_click_link(window, &events, index, href, cx);
        cx.update_window(window, |_, window, _| {
            assert!(
                window.try_find("fileview").is_none(),
                "rejected link {href:?} must not open a file view"
            );
        })
        .unwrap();
    }
}
