mod common;

use std::{
    ffi::OsString,
    fs,
    os::unix::{ffi::OsStringExt as _, fs::symlink},
    sync::Arc,
};

use gpui_kit::{
    AppContext as _, Role, TestAppContext,
    component::WindowExt as _,
    test::{TestQueryExt as _, TestWindowExt as _},
};
use rockstar::{HeadlessHooks, agent::AgentKind};

#[gpui_kit::test]
fn switcher_duplicate_labels_finder_and_pi_session_scanner_work(cx: &mut TestAppContext) {
    let base = common::TempWorkspace::new("pickers-sessions");

    // Two distinct directories whose lossy Display labels are identical (`dup-`).
    let dir_a = base.dir.join(OsString::from_vec(b"dup-\xff".to_vec()));
    let dir_b = base.dir.join(OsString::from_vec(b"dup-\xfe".to_vec()));
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();
    fs::write(dir_a.join("only_a.txt"), "workspace a\n").unwrap();
    let file_b = dir_b.join("only_b.txt");
    fs::write(&file_b, "workspace b\n").unwrap();
    let link_b = base.dir.join("open_b");
    symlink(&dir_b, &link_b).unwrap();

    // Configure project-local Pi sessions in dir_b with a multi-MB ignored line,
    // cleared name, text-block concatenation, zero nested timestamp, malformed tail,
    // and a foreign-cwd file.
    fs::create_dir_all(dir_b.join(".pi")).unwrap();
    fs::write(
        dir_b.join(".pi/settings.json"),
        r#"{"sessionDir": "sessions"}"#,
    )
    .unwrap();
    let sessions_dir = dir_b.join("sessions");
    fs::create_dir_all(&sessions_dir).unwrap();
    let huge_blob = "x".repeat(2 * 1024 * 1024);
    let good_jsonl = format!(
        concat!(
            "{{\"type\":\"session\",\"id\":\"s1\",\"cwd\":{cwd},\"timestamp\":\"2026-01-01T00:00:00Z\"}}\n",
            "{{\"type\":\"tool_result\",\"output\":\"{huge}\"}}\n",
            "{{\"type\":\"session_info\",\"name\":\"Temporary\"}}\n",
            "{{\"type\":\"session_info\",\"name\":\"   \"}}\n",
            "{{\"type\":\"message\",\"timestamp\":\"2026-01-02T00:00:00Z\",\"message\":{{\"role\":\"user\",\"timestamp\":1735800000000,\"content\":[{{\"type\":\"text\",\"text\":\"hello \\\"world\\\"\"}},{{\"type\":\"text\",\"text\":\"!\"}}]}}}}\n",
            "{{\"type\":\"message\",\"timestamp\":\"2026-05-05T00:00:00Z\",\"message\":{{\"role\":\"assistant\",\"timestamp\":0,\"content\":\"ignored\"}}}}\n",
            "{{\"type\":\"message\",\"incomplete\":\n"
        ),
        cwd = serde_json::to_string(&link_b.to_string_lossy()).unwrap(),
        huge = huge_blob,
    );
    fs::write(sessions_dir.join("good.jsonl"), good_jsonl).unwrap();
    let foreign_jsonl = format!(
        "{{\"type\":\"session\",\"id\":\"s2\",\"cwd\":{},\"timestamp\":\"2026-01-01T00:00:00Z\"}}\n",
        serde_json::to_string(&base.dir.to_string_lossy()).unwrap(),
    );
    fs::write(sessions_dir.join("foreign.jsonl"), foreign_jsonl).unwrap();

    let hooks = HeadlessHooks {
        list_sessions: Arc::new(|kind, root, cx| {
            cx.background_spawn(async move {
                match kind {
                    AgentKind::Pi => rockstar::list_pi_sessions(&root),
                    _ => Ok(Vec::new()),
                }
            })
        }),
        ..HeadlessHooks::default()
    };

    let window = common::open_app(&dir_a, hooks, cx);

    // Open the second workspace (canonicalizes to dir_b with identical Display label).
    common::run_command(window, &format!("wsnew {}", link_b.display()), cx);
    // Switch back to workspace 0 via Switcher so row 1 is workspace 1 (dir_b).
    common::input(window, "\\ww", cx);
    common::input(window, "dup", cx);
    common::press(window, "enter", cx);

    // Now filter Switcher by "dup", move to row 1 (second identical label), and select it.
    common::input(window, "\\ww", cx);
    common::input(window, "dup", cx);
    common::press(window, "down", cx);
    common::press(window, "enter", cx);

    // 1 & 2. FileFinder sees only_b.txt (proving Switcher selected workspace 1) and opens it.
    common::input(window, "\\ff", cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find(("file-candidate", 0usize)).label(),
            Some("only_b.txt")
        );
    })
    .unwrap();
    common::press(window, "enter", cx);
    let expected_file = format!("File {}", file_b.display());
    cx.update_window(window, |_, window, _| {
        assert_eq!(window.find("fileview").label(), Some(expected_file.as_str()));
    })
    .unwrap();

    // 3. :resume runs the zero-DOM Pi session scanner and shows the single matching session.
    common::run_command(window, "resume", cx);
    cx.update_window(window, |_, window, _| {
        let options = window.find_all_by_role(Role::ListBoxOption);
        assert_eq!(options.len(), 1);
        assert!(
            options[0]
                .label()
                .is_some_and(|label| label.starts_with("pi · hello \"world\"! · ")),
            "unexpected resume label: {:?}",
            options[0].label()
        );
    })
    .unwrap();

    // 4. Secondary Enter (ctrl-enter) in ResumePicker does not dismiss the dialog.
    common::press(window, "ctrl-enter", cx);
    cx.update_window(window, |_, window, cx| {
        assert!(window.has_active_dialog(cx));
    })
    .unwrap();
}
