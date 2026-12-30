mod common;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use chrono::{TimeZone as _, Utc};
use gpui_kit::{
    AppContext as _, Role, TestAppContext,
    test::{TestQueryExt as _, TestWindowExt as _},
};
use rockstar::{
    HeadlessHooks,
    agent::{self, AgentKind, ChatStart, Message, OpenedChat, ResumeTarget, SavedSession},
};

fn session(target: ResumeTarget, title: &str, timestamp: i64) -> SavedSession {
    SavedSession {
        detail: format!("{title}-id"),
        title: title.into(),
        updated_at: Utc.timestamp_opt(timestamp, 0).unwrap(),
        target,
    }
}

#[gpui_kit::test]
fn waits_for_all_agents_before_showing_sessions_and_resumes_selected(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("resume");
    let (pi_tx, pi_rx) = async_channel::bounded(1);
    let (codex_tx, codex_rx) = async_channel::bounded(1);
    let (agy_tx, agy_rx) = async_channel::bounded(1);
    let resumed: Arc<Mutex<Vec<(AgentKind, ResumeTarget)>>> = Arc::new(Mutex::new(Vec::new()));
    let resumed_for_connect = resumed.clone();
    let backends = Arc::new(Mutex::new(Vec::new()));
    let backends_for_connect = backends.clone();

    let hooks = HeadlessHooks {
        connect: Arc::new(move |kind, _, start| {
            let ChatStart::Resume(target) = start else {
                anyhow::bail!("expected resume chat start");
            };
            resumed_for_connect.lock().unwrap().push((kind, target));
            let (agent, backend) = agent::channel();
            backends_for_connect.lock().unwrap().push(backend);
            Ok(OpenedChat {
                agent,
                messages: vec![Message::Assistant("resumed agy reply".into())],
                status: Default::default(),
            })
        }),
        list_sessions: Arc::new(move |kind, _, cx| {
            let rx = match kind {
                AgentKind::Pi => pi_rx.clone(),
                AgentKind::Codex => codex_rx.clone(),
                AgentKind::Agy => agy_rx.clone(),
            };
            cx.background_spawn(async move { rx.recv().await.expect("test scan channel closed") })
        }),
    };

    let window = common::open_app_sized(&ws.dir, hooks, 800., 600., cx);
    common::run_command(window, "resume", cx);

    // Before any scan completes, stay in loading state and ignore Enter.
    cx.update_window(window, |_, window, cx| {
        assert_eq!(window.find("resume-status").label(), Some("Loading sessions…"));
        assert!(window.find_all_by_role(Role::ListBoxOption).is_empty());
        window.press("enter", cx);
    })
    .unwrap();
    common::settle(window, cx);
    assert!(resumed.lock().unwrap().is_empty());

    // Pi finishes first (oldest): still loading, no candidates, Enter ignored.
    pi_tx
        .try_send(Ok(vec![session(
            ResumeTarget::Pi(PathBuf::from("/tmp/pi.jsonl")),
            "pi older chat",
            1_700_000_100,
        )]))
        .unwrap();
    common::settle(window, cx);
    cx.update_window(window, |_, window, cx| {
        assert_eq!(window.find("resume-status").label(), Some("Loading sessions…"));
        assert!(window.find_all_by_role(Role::ListBoxOption).is_empty());
        window.press("enter", cx);
    })
    .unwrap();
    common::settle(window, cx);
    assert!(resumed.lock().unwrap().is_empty());

    // Codex finishes second (middle): still loading, no candidates, Enter ignored.
    codex_tx
        .try_send(Ok(vec![session(
            ResumeTarget::Codex("codex-1".into()),
            "codex middle chat",
            1_700_000_200,
        )]))
        .unwrap();
    common::settle(window, cx);
    cx.update_window(window, |_, window, cx| {
        assert_eq!(window.find("resume-status").label(), Some("Loading sessions…"));
        assert!(window.find_all_by_role(Role::ListBoxOption).is_empty());
        window.press("enter", cx);
    })
    .unwrap();
    common::settle(window, cx);
    assert!(resumed.lock().unwrap().is_empty());

    // Agy finishes last (newest): sorted [agy, codex, pi] with cursor at index 0 (agy).
    agy_tx
        .try_send(Ok(vec![session(
            ResumeTarget::Agy("agy-1".into()),
            "agy newest chat",
            1_700_000_300,
        )]))
        .unwrap();
    common::settle(window, cx);
    cx.update_window(window, |_, window, cx| {
        assert_eq!(
            window.find("resume-status").label(),
            Some("3 matches · Enter to resume · Esc to cancel")
        );
        let options = window.find_all_by_role(Role::ListBoxOption);
        assert_eq!(options.len(), 3);
        assert!(
            options[0]
                .label()
                .is_some_and(|label| label.starts_with("agy · agy newest chat"))
        );
        assert!(
            options[1]
                .label()
                .is_some_and(|label| label.starts_with("codex · codex middle chat"))
        );
        assert!(
            options[2]
                .label()
                .is_some_and(|label| label.starts_with("pi · pi older chat"))
        );
        assert_eq!(options[0].selected(), Some(true));
        assert_eq!(options[1].selected(), Some(false));
        assert_eq!(options[2].selected(), Some(false));

        window.press("enter", cx);
    })
    .unwrap();
    common::settle(window, cx);

    assert_eq!(
        resumed.lock().unwrap().as_slice(),
        &[(AgentKind::Agy, ResumeTarget::Agy("agy-1".into()))]
    );
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find("resume-status").is_none());
        assert!(window.find("chat").visible());
        assert!(window.find(("message", 0usize)).visible());
    })
    .unwrap();
}
