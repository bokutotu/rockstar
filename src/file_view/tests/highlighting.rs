use std::{process::Command, sync::mpsc, time::Duration};

use gpui_kit::{
    App, Entity, Hsla, TestAppContext, VisualTestContext,
    component::{ActiveTheme as _, input::HighlightStyleResolver as _},
};

use super::{FileView, draw_frame, open_file_view, send_key};
use crate::{HeadlessHooks, diff::DiffSide, test_support as ui};

const NETWORK: &str = r#"resource "google_compute_network" "cache" {
  name                    = "nix-cache"
  auto_create_subnetworks = false
}
resource "google_compute_subnetwork" "cache" {
  network = google_compute_network.cache.id
}
resource "google_compute_address" "cache" {}
resource "google_compute_firewall" "https" {
  name = "nix-cache-https"
}
resource "google_compute_firewall" "iap_ssh" {
  name = "nix-cache-iap-ssh"
}
"#;

fn colors(view: &FileView, cx: &App) -> Vec<Vec<Hsla>> {
    let buffer = view.buffer.read(cx);
    let cache = &view.surface.cache;
    buffer
        .text
        .lines()
        .enumerate()
        .map(|(i, text)| {
            let line = cache.measured(i).expect("visible fixture line");
            assert_eq!(line.display_text.as_ref(), text);
            line.foregrounds()
        })
        .collect()
}

fn frame(view: &Entity<FileView>, cx: &mut VisualTestContext) -> Vec<Vec<Hsla>> {
    // Parsing can finish synchronously or on the debounced background task.
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    draw_frame(cx);
    cx.read(|cx| colors(view.read(cx), cx))
}

fn syntax_color(cx: &App, name: &str) -> Hsla {
    cx.theme()
        .highlight_theme
        .style(name)
        .unwrap()
        .color
        .unwrap()
}

#[gpui_kit::test]
fn terraform_labels_and_literal_contents_use_consistent_syntax_colors(cx: &mut TestAppContext) {
    let (view, cx) = open_file_view(cx, "network.tf", NETWORK.into());
    let actual = frame(&view, cx);
    cx.read(|cx| {
        for (text, colors) in NETWORK.lines().zip(actual) {
            let check = |token: &str, capture: &str| {
                let start = text.find(token).unwrap();
                let expected = syntax_color(cx, capture);
                for (i, color) in colors[start..start + token.len()].iter().enumerate() {
                    assert_eq!(*color, expected, "{token} at byte {i} in {text}");
                }
            };
            if text.starts_with("resource ") {
                check("resource", "keyword");
            }
            for token in text.split_ascii_whitespace().filter(|s| s.starts_with('"')) {
                check(token, "string");
            }
            if text.ends_with("false") {
                check("false", "boolean");
            }
        }
    });
}

#[gpui_kit::test]
fn terraform_edit_and_undo_match_fresh_parses(cx: &mut TestAppContext) {
    let start = NETWORK.find("false").unwrap();
    let replacement = "\"false\"\n  description = \"キャッシュ\"";
    let (view, cx) = open_file_view(cx, "network.tf", NETWORK.into());
    let original = frame(&view, cx);
    cx.update(|window, cx| {
        view.update(cx, |view, cx| {
            view.replace(start..start + "false".len(), replacement, start, window, cx);
        });
    });
    let edited = frame(&view, cx);
    send_key(&view, "u", cx);
    assert_eq!(frame(&view, cx), original);

    let (fresh, cx) = open_file_view(cx, "network.tf", NETWORK.replace("false", replacement));
    assert_eq!(edited, frame(&fresh, cx));
}

#[gpui_kit::test]
fn terraform_syntax_matches_in_editor_diff_and_markdown_fence(cx: &mut TestAppContext) {
    let (file, editor) = open_file_view(cx, "network.tf", NETWORK.into());
    let expected = frame(&file, editor);
    let (md, markdown) = open_file_view(
        cx,
        "example.md",
        format!("```terraform\n{NETWORK}```\n\n```\nplain\n```\n"),
    );
    let fenced = frame(&md, markdown);
    let literal = markdown.read(|cx| syntax_color(cx, "text.literal"));
    assert_eq!(fenced[fenced.len() - 2], vec![literal; "plain".len()]);

    let ws = ui::TempWorkspace::new("highlight-diff");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&ws.dir)
            .status()
            .unwrap()
            .success()
    );
    ws.write("network.tf", NETWORK);
    let (tx, rx) = mpsc::channel();
    let _capture =
        cx.update(|cx| cx.observe_new::<FileView>(move |_, _, cx| tx.send(cx.entity()).unwrap()));
    let window = ui::open_app(&ws.dir, HeadlessHooks::default(), cx);
    ui::run_command(window, "diff", cx);
    cx.executor().advance_clock(Duration::from_secs(1));
    ui::settle(window, cx);
    let diff = cx.read(|cx| {
        let right = rx
            .try_iter()
            .find(|v| v.read(cx).diff_side() == Some(DiffSide::Worktree))
            .expect("worktree side of network.tf");
        colors(right.read(cx), cx)
    });
    for (i, line) in NETWORK.lines().enumerate() {
        assert_eq!(diff[i], expected[i], "diff: {line}");
        assert_eq!(fenced[i + 1], expected[i], "Markdown: {line}");
    }
}
