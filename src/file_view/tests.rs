mod highlighting;

use std::path::PathBuf;

use gpui_kit::{
    AppContext as _, Entity, Keystroke, ScrollDelta, ScrollEvent, TestAppContext, VisualTestContext,
    component::highlighter::DiagnosticSeverity, point, px,
};

use super::{
    FileView, JumpList, VimSharedState,
    surface::{
        GUTTER_PADDING_X,
        highlight::{CodeLensItem, DiagnosticSpan, InlineHint},
        projection::FoldSpan,
    },
};
use crate::{file_buffer::FileBuffer, mode::Mode};

fn make_lines(count: usize) -> String {
    let mut s = String::with_capacity(count * 32);
    for i in 0..count {
        if i > 0 {
            s.push('\n');
        }
        s.push_str(&format!("fn line_{i:06}() -> usize {{ {i} }}"));
    }
    s
}

fn open_file_view<'a>(
    cx: &'a mut TestAppContext,
    name: &str,
    text: String,
) -> (Entity<FileView>, &'a mut VisualTestContext) {
    cx.update(|cx| {
        let _ = crate::syntax::init();
        gpui_kit::init(cx);
        cx.set_global(Mode::Normal);
    });
    let name = PathBuf::from(name);
    let (view, vcx) = cx.add_window_view(|window, cx| {
        let buffer = cx.new(|_| FileBuffer::from_disk_text(name, text));
        let shared = cx.new(|_| VimSharedState::default());
        let jumps = cx.new(|_| JumpList::default());
        FileView::new(buffer, shared, jumps, None, window, cx)
    });
    VisualTestContext::update(vcx, |window, cx| {
        let focus = view.read(cx).focus.clone();
        focus.focus(window, cx);
        window.draw(cx).clear(cx);
    });
    (view, vcx)
}

fn draw_frame(vcx: &mut VisualTestContext) {
    VisualTestContext::update(vcx, |window, cx| window.draw(cx).clear(cx));
}

fn send_key(view: &Entity<FileView>, key: &'static str, vcx: &mut VisualTestContext) {
    let mut keystroke = Keystroke::parse(key).expect("valid keystroke");
    if key.chars().count() == 1 && !keystroke.modifiers.control && !keystroke.modifiers.alt {
        keystroke.key_char = Some(key.to_owned());
    }
    VisualTestContext::update(vcx, |window, cx| {
        view.update(cx, |v, cx| {
            v.key(&keystroke, window, cx);
        });
    });
}

#[gpui_kit::test]
fn dynamic_gutter_width_fits_long_files(cx: &mut TestAppContext) {
    let widths: Vec<f32> = [100usize, 10_000, 100_000]
        .into_iter()
        .map(|lines| {
            let (view, vcx) = open_file_view(cx, "long.txt", make_lines(lines));
            // Jump to the bottom so the maximum digit count is rendered in the gutter.
            send_key(&view, "G", vcx);
            draw_frame(vcx);
            vcx.read(|cx| {
                let m = &view.read(cx).surface.metrics;
                assert!(
                    !m.gutter_rows.is_empty(),
                    "gutter must render rows for {lines} lines"
                );
                assert!(
                    m.max_gutter_label_width + GUTTER_PADDING_X <= m.gutter_width,
                    "gutter label width {:?} + padding exceeds gutter width {:?} for {lines} lines",
                    m.max_gutter_label_width,
                    m.gutter_width,
                );
                f32::from(m.gutter_width)
            })
        })
        .collect();

    assert!(
        widths[1] > widths[0],
        "10,000-line gutter ({}) should be wider than 100-line gutter ({})",
        widths[1],
        widths[0]
    );
    assert!(
        widths[2] > widths[1],
        "100,000-line gutter ({}) should be wider than 10,000-line gutter ({})",
        widths[2],
        widths[1]
    );
}

#[gpui_kit::test]
fn gutter_and_body_stay_in_sync_on_first_frame_after_scroll_and_big_jumps(cx: &mut TestAppContext) {
    let (view, vcx) = open_file_view(cx, "jump.txt", make_lines(10_000));

    let assert_synced = |vcx: &mut VisualTestContext, label: &str| {
        vcx.read(|cx| {
            let v = view.read(cx);
            let buf = v.buffer.read(cx);
            let cursor_line = buf.line_of(v.vim.cursor);
            let m = &v.surface.metrics;
            assert!(!m.body_rows.is_empty(), "{label}: body_rows empty");
            assert_eq!(
                m.gutter_rows.len(),
                m.body_rows.len(),
                "{label}: gutter row count differs from body row count"
            );
            for ((g_line, g_label, g_y), (b_line, b_y)) in
                m.gutter_rows.iter().zip(m.body_rows.iter())
            {
                assert_eq!(g_line, b_line, "{label}: line index mismatch");
                assert!(
                    (g_y - b_y).abs() < 0.01,
                    "{label}: y mismatch for line {g_line}: gutter={g_y} vs body={b_y}"
                );
                let expected_label = if *g_line == cursor_line {
                    (g_line + 1).to_string()
                } else {
                    g_line.abs_diff(cursor_line).to_string()
                };
                assert_eq!(
                    g_label, &expected_label,
                    "{label}: gutter text mismatch at line {g_line}"
                );
            }
        });
    };

    assert_synced(vcx, "initial");

    // Big jump to bottom (`G`): must be synced immediately on frame 1 (no missing gutter).
    send_key(&view, "G", vcx);
    draw_frame(vcx);
    assert_synced(vcx, "after G");
    vcx.read(|cx| {
        let lines = &view.read(cx).surface.metrics.visible_lines;
        assert!(lines.contains(&9_999), "expected last line visible after G");
    });

    // Jump to middle (`5000G`).
    for k in ["5", "0", "0", "0", "G"] {
        send_key(&view, k, vcx);
    }
    draw_frame(vcx);
    assert_synced(vcx, "after 5000G");
    vcx.read(|cx| {
        let lines = &view.read(cx).surface.metrics.visible_lines;
        assert!(lines.contains(&4_999), "expected line 5000 visible after 5000G");
    });

    // Vim half-page scroll (`ctrl-d` and `ctrl-u`).
    send_key(&view, "ctrl-d", vcx);
    draw_frame(vcx);
    assert_synced(vcx, "after ctrl-d");

    send_key(&view, "ctrl-u", vcx);
    draw_frame(vcx);
    assert_synced(vcx, "after ctrl-u");

    // Wheel scroll event directly on surface.
    VisualTestContext::update(vcx, |window, cx| {
        let event = ScrollEvent {
            position: point(px(100.), px(100.)),
            delta: ScrollDelta::Pixels(point(px(0.), px(-400.))),
            modifiers: Default::default(),
            touch_phase: Default::default(),
            source: Default::default(),
        };
        view.update(cx, |v, cx| v.handle_surface_scroll(&event, window, cx));
    });
    draw_frame(vcx);
    assert_synced(vcx, "after wheel scroll");

    // Jump back to top (`gg`).
    send_key(&view, "g", vcx);
    send_key(&view, "g", vcx);
    draw_frame(vcx);
    assert_synced(vcx, "after gg");
    vcx.read(|cx| {
        let lines = &view.read(cx).surface.metrics.visible_lines;
        assert!(lines.contains(&0), "expected line 0 visible after gg");
    });
}

#[gpui_kit::test]
fn fractional_scroll_clips_gutter_strictly_within_bounds(cx: &mut TestAppContext) {
    let (view, vcx) = open_file_view(cx, "clip.txt", make_lines(10_000));

    // Scroll by a fractional line height so top and bottom rows are partially cut off.
    VisualTestContext::update(vcx, |_, cx| {
        view.update(cx, |v, cx| {
            let lh = v.surface.line_height;
            v.surface.scroll.y = -(lh * 500.5);
            cx.notify();
        });
    });
    draw_frame(vcx);

    vcx.read(|cx| {
        let v = view.read(cx);
        let m = &v.surface.metrics;
        assert_eq!(m.gutter_clip, m.gutter_bounds);
        assert_eq!(m.gutter_clip.top(), m.text_clip.top());
        assert_eq!(m.gutter_clip.bottom(), m.text_clip.bottom());
        assert!(m.gutter_clip.top() >= v.surface.surface_bounds.top());
        assert!(m.gutter_clip.bottom() <= v.surface.surface_bounds.bottom());
        // Verify a partially clipped top line exists and shares exact y between body and gutter.
        assert!(
            m.gutter_rows[0].2 < f32::from(m.gutter_clip.top()),
            "expected top row to be partially scrolled above clip edge"
        );
        assert!((m.gutter_rows[0].2 - m.body_rows[0].1).abs() < 0.01);
    });
}

#[gpui_kit::test]
fn gutter_aligns_with_body_with_folds_and_code_lenses(cx: &mut TestAppContext) {
    let (view, vcx) = open_file_view(cx, "folds.txt", make_lines(5_000));

    VisualTestContext::update(vcx, |_, cx| {
        view.update(cx, |v, cx| {
            let line_count = v.buffer.read(cx).line_count();
            let lenses = vec![
                CodeLensItem {
                    line: 100,
                    offset: v.buffer.read(cx).line_start(100),
                    label: "2 references".into(),
                    action: 0,
                },
                CodeLensItem {
                    line: 2_000,
                    offset: v.buffer.read(cx).line_start(2_000),
                    label: "Run test".into(),
                    action: 1,
                },
                CodeLensItem {
                    line: 2_305,
                    offset: v.buffer.read(cx).line_start(2_305),
                    label: "5 references".into(),
                    action: 2,
                },
            ];
            v.surface
                .set_lsp_annotations(line_count, 0, Vec::new(), lenses);
            v.surface.set_folds(
                line_count,
                vec![
                    FoldSpan {
                        start_line: 100,
                        end_line: 250,
                    },
                    FoldSpan {
                        start_line: 2_000,
                        end_line: 2_300,
                    },
                ],
            );
            // Scroll near the second fold & CodeLens region.
            let target_row = v.surface.projection.line_block_start(1_995);
            v.surface.scroll.y = -(v.surface.line_height * target_row as f32);
            cx.notify();
        });
    });
    draw_frame(vcx);

    vcx.read(|cx| {
        let v = view.read(cx);
        let m = &v.surface.metrics;
        let lh = f32::from(v.surface.line_height);
        assert!(m.visible_lines.contains(&2_000));
        assert!(m.visible_lines.contains(&2_300));
        assert!(m.visible_lines.contains(&2_305));
        for hidden in 2_001..2_300 {
            assert!(
                !m.visible_lines.contains(&hidden),
                "folded line {hidden} must not be rendered"
            );
        }
        for ((g_line, _, g_y), (b_line, b_y)) in m.gutter_rows.iter().zip(m.body_rows.iter()) {
            assert_eq!(g_line, b_line);
            assert!((g_y - b_y).abs() < 0.01);
        }
        // Line 2000 has a CodeLens above it, so distance from line 1999 to 2000 must be 2 * line_height.
        let y_1999 = m.body_rows.iter().find(|(l, _)| *l == 1_999).unwrap().1;
        let y_2000 = m.body_rows.iter().find(|(l, _)| *l == 2_000).unwrap().1;
        assert!(
            ((y_2000 - y_1999) - 2. * lh).abs() < 0.01,
            "expected 2*line_height gap for CodeLens row, got {}",
            y_2000 - y_1999
        );
    });
}

#[gpui_kit::test]
fn scroll_shapes_only_newly_visible_lines_and_renders_in_single_frame(cx: &mut TestAppContext) {
    let (view, vcx) = open_file_view(cx, "scroll_perf.txt", make_lines(20_000));
    vcx.run_until_parked();

    // Initial render populates cache for visible lines.
    let (paints_before, visible_count) = vcx.read(|cx| {
        let m = &view.read(cx).surface.metrics;
        (m.total_paints, m.visible_lines.len())
    });
    assert!(visible_count >= 10, "expected at least 10 visible lines");

    // Scroll down by exactly 3 lines and let all triggered redraws settle.
    VisualTestContext::update(vcx, |window, cx| {
        let lh = view.read(cx).surface.line_height;
        let event = ScrollEvent {
            position: point(px(100.), px(100.)),
            delta: ScrollDelta::Pixels(point(px(0.), -(lh * 3.))),
            modifiers: Default::default(),
            touch_phase: Default::default(),
            source: Default::default(),
        };
        view.update(cx, |v, cx| v.handle_surface_scroll(&event, window, cx));
    });
    vcx.run_until_parked();

    vcx.read(|cx| {
        let m = &view.read(cx).surface.metrics;
        assert_eq!(
            m.total_paints,
            paints_before + 1,
            "scrolling once must paint exactly 1 frame (no double-frame notify loop)"
        );
        assert!(
            m.shaped_lines <= 4,
            "expected only ~3 newly visible lines shaped, got {}",
            m.shaped_lines
        );
        assert!(
            m.cache_hits + 4 >= visible_count,
            "expected existing visible lines to hit cache (hits={}, visible={visible_count})",
            m.cache_hits
        );
    });
}

#[gpui_kit::test]
fn cursor_movement_and_visual_selection_reuse_body_line_cache(cx: &mut TestAppContext) {
    let (view, vcx) = open_file_view(cx, "cursor_cache.txt", make_lines(10_000));

    // Move cursor within the visible viewport and make a Visual selection.
    for key in ["j", "j", "l", "l", "v", "j", "j"] {
        send_key(&view, key, vcx);
        draw_frame(vcx);
        vcx.read(|cx| {
            let m = &view.read(cx).surface.metrics;
            assert_eq!(
                m.shaped_lines, 0,
                "key '{key}' should not reshape any body lines (shaped={})",
                m.shaped_lines
            );
            assert!(m.cache_hits > 0, "expected body lines to hit cache");
        });
    }
}

#[gpui_kit::test]
fn large_file_with_many_annotations_uses_binary_search_and_stays_fast(cx: &mut TestAppContext) {
    let (view, vcx) = open_file_view(cx, "huge_lsp.txt", make_lines(50_000));

    // Populate 5,000 inline hints, 1,000 CodeLenses, and 1,000 diagnostics across 50,000 lines.
    VisualTestContext::update(vcx, |_, cx| {
        view.update(cx, |v, cx| {
            let buf = v.buffer.read(cx);
            let line_count = buf.line_count();
            let mut hints = Vec::with_capacity(5_000);
            for i in 0..5_000 {
                let line = i * 10;
                hints.push(InlineHint {
                    offset: buf.line_start(line) + 3,
                    label: ": usize".into(),
                });
            }
            let mut lenses = Vec::with_capacity(1_000);
            for i in 0..1_000 {
                let line = i * 50;
                lenses.push(CodeLensItem {
                    line,
                    offset: buf.line_start(line),
                    label: "1 reference".into(),
                    action: i,
                });
            }
            let mut diags = Vec::with_capacity(1_000);
            for i in 0..1_000 {
                let line = i * 50 + 2;
                let s = buf.line_start(line);
                diags.push(DiagnosticSpan {
                    range: s..(s + 5),
                    severity: DiagnosticSeverity::Warning,
                    message: "unused".into(),
                });
            }
            v.surface.set_diagnostics(diags);
            v.surface.set_lsp_annotations(line_count, 0, hints, lenses);
            cx.notify();
        });
    });

    for target_line in [5_000usize, 25_000, 45_000] {
        VisualTestContext::update(vcx, |_, cx| {
            view.update(cx, |v, cx| {
                let row = v.surface.projection.line_block_start(target_line);
                v.surface.scroll.y = -(v.surface.line_height * row as f32);
                cx.notify();
            });
        });
        draw_frame(vcx);
        vcx.read(|cx| {
            let m = &view.read(cx).surface.metrics;
            assert!(!m.visible_lines.is_empty());
            // Linear scan over 7,000 annotations x ~40 visible lines would be ~280,000 checks.
            // Binary search touches only the handful of annotations in the viewport.
            assert!(
                m.annotation_checks < 500,
                "expected binary-search annotation checks (< 500) at line {target_line}, got {}",
                m.annotation_checks
            );
        });
    }
}

fn same_bounds(
    a: gpui_kit::Bounds<gpui_kit::ScaledPixels>,
    b: gpui_kit::Bounds<gpui_kit::ScaledPixels>,
) -> bool {
    (a.origin.x.0 - b.origin.x.0).abs() < 0.5
        && (a.origin.y.0 - b.origin.y.0).abs() < 0.5
        && (a.size.width.0 - b.size.width.0).abs() < 0.5
        && (a.size.height.0 - b.size.height.0).abs() < 0.5
}

fn is_hollow_quad(quad: &gpui_kit::Quad) -> bool {
    quad.background.is_transparent()
        && quad.border_color.a > 0.
        && quad.border_widths.top.0 > 0.
}

fn is_solid_quad(quad: &gpui_kit::Quad) -> bool {
    !quad.background.is_transparent()
}

fn is_cell_sized(quad: &gpui_kit::Quad) -> bool {
    let w = quad.bounds.size.width.0;
    let h = quad.bounds.size.height.0;
    w > 2. && w < 40. && h > 4. && h < 60.
}

#[gpui_kit::test]
fn cursor_switches_between_hollow_and_solid_with_focus(cx: &mut TestAppContext) {
    let (view, vcx) = open_file_view(cx, "cursor.txt", "alpha\nbeta\n".into());

    // 1. Unfocused pane in an active window: block cursor is painted hollow (outline only).
    VisualTestContext::update(vcx, |window, cx| {
        window.activate_window();
        window.blur(cx);
    });
    vcx.run_until_parked();
    let cursor_bounds = VisualTestContext::update(vcx, |window, cx| {
        assert!(window.is_window_active());
        window.draw(cx).clear(cx);
        let mut hollow_bounds = Vec::new();
        for q in window
            .painted_quads()
            .into_iter()
            .filter(|q| is_hollow_quad(q) && is_cell_sized(q))
        {
            if !hollow_bounds.iter().any(|b| same_bounds(*b, q.bounds)) {
                hollow_bounds.push(q.bounds);
            }
        }
        assert_eq!(
            hollow_bounds.len(),
            1,
            "expected one hollow cursor region when unfocused, got: {hollow_bounds:?}"
        );
        hollow_bounds[0]
    });

    // 2. Focused in an active window: the same cursor becomes solid and is no longer hollow.
    VisualTestContext::update(vcx, |window, cx| {
        let focus = view.read(cx).focus.clone();
        focus.focus(window, cx);
    });
    vcx.run_until_parked();
    VisualTestContext::update(vcx, |window, cx| {
        assert!(window.is_window_active());
        window.draw(cx).clear(cx);
        let at_cursor: Vec<_> = window
            .painted_quads()
            .into_iter()
            .filter(|q| same_bounds(q.bounds, cursor_bounds))
            .collect();
        assert!(
            at_cursor.iter().any(is_solid_quad),
            "expected a solid cursor quad when focused, got: {at_cursor:?}"
        );
        assert!(
            !at_cursor.iter().any(is_hollow_quad),
            "focused cursor must not remain hollow, got: {at_cursor:?}"
        );
    });

    // 3. Inactive window: the same cursor returns to hollow.
    vcx.deactivate_window();
    VisualTestContext::update(vcx, |window, cx| {
        assert!(!window.is_window_active());
        window.draw(cx).clear(cx);
        let at_cursor: Vec<_> = window
            .painted_quads()
            .into_iter()
            .filter(|q| same_bounds(q.bounds, cursor_bounds))
            .collect();
        assert!(
            at_cursor.iter().any(is_hollow_quad),
            "expected a hollow cursor quad when window is inactive, got: {at_cursor:?}"
        );
        assert!(
            !at_cursor.iter().any(is_solid_quad),
            "inactive window cursor must not stay solid, got: {at_cursor:?}"
        );
    });
}
