//! Exercise the full workspace and editor, replacing only the language-server process.
use super::*;
use crate::{HeadlessHooks, file_view::FileView, lsp::LspWorkspace, test_support as ui};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, InputEvent as _, KeyUpEvent, Keystroke, TestAppContext,
    test::TestWindowExt as _,
};

const ANSWER: &str = "fn answer() -> i32 { 42 }";

fn open_editor(
    cx: &mut TestAppContext,
    answer_line: &str,
) -> (ui::TempWorkspace, AnyWindowHandle, mpsc::Receiver<Mail>) {
    // Leave room to scroll when a lens is inserted above the cursor.
    let source = format!("\n\n{answer_line}\nfn main() {{\n    let x = answer();\n}}\n");
    open_file_with_server(
        cx,
        "main.rs",
        &format!("{source}{}", "\n".repeat(100)),
        ServerKind::Rust,
        json!({"referencesProvider": true, "codeLensProvider": {}, "inlayHintProvider": true}),
    )
}

fn open_file_with_server(
    cx: &mut TestAppContext,
    name: &str,
    source: &str,
    kind: ServerKind,
    capabilities: Value,
) -> (ui::TempWorkspace, AnyWindowHandle, mpsc::Receiver<Mail>) {
    let ws = ui::TempWorkspace::new("lsp");
    ws.write(name, source);

    let (mail, requests) = mpsc::channel();
    let _server = cx.update(|cx| {
        cx.observe_new::<LspWorkspace>(move |workspace, _, _| {
            let key = SessionKey {
                kind,
                root: workspace.root.clone(),
            };
            let session = ServerSession {
                kind,
                devshell: workspace.devshell.clone(),
                state: Arc::new(Mutex::new(ServerState::Ready {
                    capabilities: Arc::new(capabilities.clone()),
                    encoding: Encoding::Utf16,
                })),
                mail: mail.clone(),
                finished: async_channel::bounded(1).1,
            };
            workspace.sessions.insert(key, Arc::new(session));
        })
    });
    let window = ui::open_app(&ws.dir, HeadlessHooks::default(), cx);
    ui::input(window, "\\ff", cx);
    ui::press(window, "enter", cx);
    (ws, window, requests)
}

#[gpui_kit::test]
fn late_analysis_adds_a_diagnostic_without_recoloring_terraform(cx: &mut TestAppContext) {
    let (tx, rx) = mpsc::channel();
    let _capture =
        cx.update(|cx| cx.observe_new::<FileView>(move |_, _, cx| tx.send(cx.entity()).unwrap()));
    let source = r#"resource "google_compute_firewall" "https" {
  name = "nix-cache-https"
}
"#;
    let name = source.lines().nth(1).unwrap();
    let start = name.find("ttps").unwrap();
    let end = start + "ttps".len();
    let (_ws, window, requests) = open_file_with_server(
        cx,
        "network.tf",
        source,
        ServerKind::Terraform,
        json!({
            "diagnosticProvider": {},
            "semanticTokensProvider": {
                "full": true,
                "legend": {"tokenTypes": ["type", "enumMember"], "tokenModifiers": ["defaultLibrary"]}
            }
        }),
    );
    let view = rx.try_recv().unwrap();
    let frame = |cx: &TestAppContext| {
        cx.read(|cx| {
            let cache = &view.read(cx).surface.cache;
            let header = cache.get(0).unwrap();
            let name = cache.get(1).unwrap();
            let underlined = name.runs.iter().flat_map(|run| {
                std::iter::repeat_n(run.underline.is_some_and(|u| u.wavy), run.len)
            });
            (
                [header.foregrounds(), name.foregrounds()],
                underlined.collect::<Vec<_>>(),
            )
        })
    };

    // Let syntax parsing finish, but withhold all server responses until after the first paint.
    cx.executor().advance_clock(Duration::from_secs(1));
    ui::settle(window, cx);
    let (before, underline) = frame(cx);
    assert!(!underline.contains(&true));
    for message in requests.try_iter() {
        let Mail::Send(method, _, Some(reply)) = message else {
            continue;
        };
        let result = match method.as_str() {
            "textDocument/diagnostic" => json!({"kind":"full", "items":[{
                "range":{"start":{"line":1,"character":start}, "end":{"line":1,"character":end}},
                "severity":1, "message":"Invalid suffix"
            }]}),
            // Like terraform-ls, classify both quoted block labels as enum members if asked.
            "textDocument/semanticTokens/full" => {
                json!({"data":[0,0,8,0,0, 0,9,25,1,1, 0,26,7,1,0]})
            }
            _ => panic!("Unexpected LSP request: {method}"),
        };
        reply.try_send(Ok(result)).unwrap();
    }
    ui::settle(window, cx);
    let (after, underline) = frame(cx);
    assert_eq!(before, after);
    let mut expected = vec![false; name.len()];
    expected[start..end].fill(true);
    assert_eq!(underline, expected);
}

fn respond(requests: &mpsc::Receiver<Mail>) {
    for message in requests.try_iter() {
        let Mail::Send(method, params, Some(reply)) = message else {
            continue;
        };
        let result = match method.as_str() {
            "textDocument/codeLens" => json!([{
                "range": {"start":{"line":2,"character":3}, "end":{"line":2,"character":9}},
                "command": {"title":"1 reference", "command":"showReferences"}
            }]),
            "textDocument/inlayHint" => json!([{
                "position":{"line":4,"character":9}, "label":": i32"
            }]),
            "textDocument/references" => {
                assert_eq!(params["position"], json!({"line":2,"character":3}));
                assert_eq!(params["context"]["includeDeclaration"], false);
                json!([{
                    "uri": params["textDocument"]["uri"],
                    "range":{"start":{"line":4,"character":12}, "end":{"line":4,"character":18}}
                }])
            }
            _ => panic!("Unexpected LSP request: {method}"),
        };
        reply.try_send(Ok(result)).unwrap();
    }
}

#[gpui_kit::test]
fn f10_shows_annotations_only_while_held_without_moving_the_cursor_line(cx: &mut TestAppContext) {
    let (tx, rx) = mpsc::channel();
    let _capture =
        cx.update(|cx| cx.observe_new::<FileView>(move |_, _, cx| tx.send(cx.entity()).unwrap()));
    let (_ws, window, requests) = open_editor(cx, ANSWER);
    let view = rx.try_recv().unwrap();
    let frame = |cx: &TestAppContext| {
        cx.read(|cx| {
            let surface = &view.read(cx).surface;
            let lens = surface.cache.get(2).unwrap().lens.as_ref();
            (
                lens.map(|row| row.shaped.text.to_string()),
                surface.cache.get(4).unwrap().shaped.text.to_string(),
                surface.cursor_bounds.unwrap().top(),
            )
        })
    };

    // Let the normal debounced document analysis finish before checking the baseline.
    cx.executor().advance_clock(Duration::from_secs(1));
    ui::settle(window, cx);
    respond(&requests);
    ui::input(window, "5G", cx);
    let before = frame(cx);
    assert_eq!(before.0, None);
    assert_eq!(before.1, "    let x = answer();");

    // Unlike press(), tap_key() dispatches only key-down.
    ui::tap_key(window, "f10", cx);
    respond(&requests);
    ui::settle(window, cx);
    let (lens, line, cursor_y) = frame(cx);
    assert_eq!(lens.as_deref(), Some("1 reference"));
    assert_eq!(line, "    let x: i32 = answer();");
    assert_eq!(cursor_y, before.2);

    cx.update_window(window, |_, window, cx| {
        let keystroke = Keystroke::parse("f10").unwrap();
        window.dispatch_event(KeyUpEvent { keystroke }.to_platform_input(), cx);
    })
    .unwrap();
    ui::settle(window, cx);
    assert_eq!(frame(cx), before);
}

#[gpui_kit::test]
fn screen_motions_skip_code_lens_and_yank_across_a_soft_break(cx: &mut TestAppContext) {
    let long_line = format!("{ANSWER} // {}", "a".repeat(500));
    let (_ws, window, requests) = open_editor(cx, &long_line);
    ui::input(window, "2G", cx);
    cx.executor().advance_clock(Duration::from_secs(1));
    ui::settle(window, cx);
    respond(&requests);
    ui::tap_key(window, "f10", cx);
    respond(&requests);
    ui::settle(window, cx);

    let above = ui::file_cursor(window, cx);
    ui::input(window, "gj", cx);
    let head = ui::file_cursor(window, cx);
    assert_eq!(head.top(), above.top() + above.size.height * 2.);
    ui::input(window, "gjg$vl", cx);
    let selection_end = ui::file_cursor(window, cx);
    assert_eq!(selection_end.top(), head.top() + head.size.height * 2.);
    assert_eq!(selection_end.left(), head.left());
    ui::input(window, "y", cx);
    let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied.as_deref(), Some("aa"));

    ui::input(window, "g0gkgk", cx);
    assert_eq!(ui::file_cursor(window, cx).origin, above.origin);
    ui::input(window, "jj", cx);
    cx.update_window(window, |_, window, _| {
        let status = window.find("file-status");
        assert!(status.label().unwrap().starts_with("NORMAL · 4:1 · "));
    })
    .unwrap();
}

#[gpui_kit::test]
fn f8_lists_a_single_reference_and_waits_for_enter_to_jump(cx: &mut TestAppContext) {
    let (_ws, window, requests) = open_editor(cx, ANSWER);
    ui::input(window, "3Gw", cx);
    ui::press(window, "f8", cx);
    respond(&requests);
    ui::settle(window, cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(window.find("lsp-popup").label(), Some("References (1)"));
        let status = window.find("file-status");
        assert!(status.label().unwrap().contains(" · 3:4 · "), "{status:?}");
    })
    .unwrap();

    ui::press(window, "enter", cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("lsp-popup").is_none());
        let status = window.find("file-status");
        assert!(status.label().unwrap().contains(" · 5:13 · "), "{status:?}");
    })
    .unwrap();
}
