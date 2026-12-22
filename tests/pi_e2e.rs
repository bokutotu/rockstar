mod common;
#[path = "common/fake_pi.rs"]
mod fake_pi;

use fake_pi::FakePi;
use gpui_kit::{AppContext as _, Role, TestAppContext, test::TestQueryExt as _};
use serde_json::json;

#[gpui_kit::test]
fn submitted_message_is_visible_before_acknowledgement(cx: &mut TestAppContext) {
    let mut pi = FakePi::open(cx);
    let text = "check the current status";
    let id = pi.submit(text, cx);

    // Pi has received the prompt but hasn't sent a single event yet.
    pi.wait_for("pending message", cx, |window| {
        window
            .try_find_by_label("You · Pending")
            .is_some_and(|m| m.visible())
    });
    common::press(pi.window, "escape", cx);
    common::input(pi.window, "yy", cx);
    let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied.as_deref(), Some(text));

    pi.send(json!({
        "type": "response", "command": "prompt", "id": id,
        "success": true, "data": {"disposition": "started"}
    }));
    pi.send(json!({
        "type": "message_end", "message": {"role": "user", "content": text}
    }));
    pi.wait_for("confirmed message", cx, |window| {
        window.try_find_by_label("You").is_some_and(|m| m.visible())
    });
    cx.update_window(pi.window, |_, window, _| {
        let messages = window.find_all_by_role(Role::Article);
        assert_eq!(messages.len(), 1, "Pi's echo duplicated the submission");
    })
    .unwrap();
}

#[gpui_kit::test]
fn compaction_status_is_visible_during_compaction(cx: &mut TestAppContext) {
    let mut pi = FakePi::open(cx);
    pi.submit("continue", cx);
    let status = "Compacting context…";
    cx.update_window(pi.window, |_, window, _| {
        assert!(window.try_find_by_label(status).is_none());
    })
    .unwrap();

    pi.send(json!({"type": "compaction_start", "reason": "threshold"}));
    pi.wait_for("compaction status", cx, |window| {
        window
            .try_find_by_label(status)
            .is_some_and(|s| s.visible())
    });

    // The indicator must clear even if the prompt hasn't started yet.
    pi.send(json!({
        "type": "compaction_end", "reason": "threshold", "aborted": false, "willRetry": false
    }));
    pi.wait_for("compaction status to clear", cx, |window| {
        window.try_find_by_label(status).is_none()
    });
}
