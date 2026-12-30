mod common;

use std::sync::{Arc, Mutex};

use gpui_kit::{
    AnyWindowHandle, AppContext as _, ElementId, Pixels, Role, ScrollDelta, TestAppContext,
    component::WindowExt as _,
    point, px,
    test::{TestQueryExt as _, TestWindowExt as _},
};
use rockstar::{
    HeadlessHooks,
    agent::{self, AgentBackend, AgentCommand, AgentEvent, ContextUsage, Message, OpenedChat},
};

fn sample_messages(count: usize, prefix: &str) -> Vec<Message> {
    (0..count)
        .map(|i| {
            let body = if i % 4 == 0 {
                format!("{prefix} {i}\n\n- item a\n- item b\n- item c")
            } else {
                format!("{prefix} {i}")
            };
            if i % 2 == 0 {
                Message::User(body)
            } else {
                Message::Assistant(body)
            }
        })
        .collect()
}

fn hooks_with_chats(
    chats: Vec<Vec<Message>>,
) -> (HeadlessHooks, Arc<Mutex<Vec<AgentBackend>>>) {
    let queue = Arc::new(Mutex::new(chats.into_iter()));
    let backends = Arc::new(Mutex::new(Vec::new()));
    let backends_for_hook = backends.clone();
    let hooks = HeadlessHooks {
        connect: Arc::new(move |_, _, _| {
            let messages = queue
                .lock()
                .unwrap()
                .next()
                .expect("unexpected extra chat connection");
            let (agent, backend) = agent::channel();
            backends_for_hook.lock().unwrap().push(backend);
            Ok(OpenedChat {
                agent,
                messages,
                status: Default::default(),
            })
        }),
        ..HeadlessHooks::default()
    };
    (hooks, backends)
}

const HISTORY_LEN: usize = 40;

struct ScrolledChat {
    _workspace: common::TempWorkspace,
    window: AnyWindowHandle,
    backend: AgentBackend,
    anchor: ElementId,
    anchor_y: Pixels,
}

impl ScrolledChat {
    fn open(cx: &mut TestAppContext) -> Self {
        let workspace = common::TempWorkspace::new("chat-input");
        let (hooks, backends) = hooks_with_chats(vec![sample_messages(HISTORY_LEN, "msg")]);
        let window = common::open_app_sized(&workspace.dir, hooks, 640., 480., cx);
        cx.update_window(window, |_, window, _| window.activate_window())
            .unwrap();
        common::settle(window, cx);
        common::run_command(window, "pi", cx);
        common::scroll(
            window,
            "conversation",
            ScrollDelta::Pixels(point(px(0.), px(600.))),
            cx,
        );
        let (anchor, anchor_y) = cx
            .update_window(window, |_, window, _| {
                assert!(
                    window
                        .try_find(("message", HISTORY_LEN - 1))
                        .is_none_or(|m| !m.visible())
                );
                let message = window
                    .find_all_by_role(Role::Article)
                    .into_iter()
                    .find(|m| m.visible())
                    .expect("visible history message");
                (
                    message.path().last().unwrap().clone(),
                    message.bounds().top(),
                )
            })
            .unwrap();
        let backend = backends.lock().unwrap().pop().unwrap();
        Self {
            _workspace: workspace,
            window,
            backend,
            anchor,
            anchor_y,
        }
    }

    fn assert_can_type_at_reading_position(&self, cx: &mut TestAppContext) {
        common::input(self.window, "draft", cx);
        cx.update_window(self.window, |_, window, _| {
            assert_eq!(window.find("input-state").value(), Some("draft"));
            assert_eq!(
                window
                    .try_find(self.anchor.clone())
                    .map(|m| m.bounds().top()),
                Some(self.anchor_y),
                "entering the composer moved the reading position"
            );
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn clicking_composer_starts_input_at_reading_position(cx: &mut TestAppContext) {
    let chat = ScrolledChat::open(cx);
    cx.update_window(chat.window, |_, window, cx| window.click("input-state", cx))
        .unwrap();
    common::settle(chat.window, cx);
    chat.assert_can_type_at_reading_position(cx);
}

#[gpui_kit::test]
fn lowercase_i_starts_input_at_reading_position(cx: &mut TestAppContext) {
    let chat = ScrolledChat::open(cx);
    common::input(chat.window, "i", cx);
    chat.assert_can_type_at_reading_position(cx);
}

#[gpui_kit::test]
fn uppercase_i_starts_input_at_latest_message(cx: &mut TestAppContext) {
    let chat = ScrolledChat::open(cx);
    common::input(chat.window, "I", cx);
    common::input(chat.window, "draft", cx);
    cx.update_window(chat.window, |_, window, _| {
        assert_eq!(window.find("input-state").value(), Some("draft"));
        assert!(
            window
                .try_find(("message", HISTORY_LEN - 1))
                .is_some_and(|m| m.visible())
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn uppercase_i_resumes_following_new_messages(cx: &mut TestAppContext) {
    let chat = ScrolledChat::open(cx);
    common::input(chat.window, "I", cx);
    // Taller than the viewport so a single jump before the append cannot pass.
    chat.backend
        .events
        .try_send(AgentEvent::UserMessage("new paragraph\n\n".repeat(20)))
        .unwrap();
    common::settle(chat.window, cx);
    cx.update_window(chat.window, |_, window, _| {
        let viewport = window.find("conversation").bounds();
        assert!(
            window
                .try_find(("message", HISTORY_LEN))
                .is_some_and(|m| m.visible() && m.bounds().bottom() <= viewport.bottom() + px(1.)),
            "the end of the new message should be visible"
        );
    })
    .unwrap();
}

fn open_running_chat(
    ws: &common::TempWorkspace,
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, Arc<Mutex<Vec<AgentBackend>>>) {
    let (hooks, backends) = hooks_with_chats(vec![vec![], vec![]]);
    let window = common::open_app(&ws.dir, hooks, cx);
    common::run_command(window, "pi", cx);
    common::input(window, "i", cx);
    common::input(window, "hello", cx);
    common::press(window, "ctrl-enter", cx);
    common::press(window, "escape", cx);
    assert!(matches!(
        backends.lock().unwrap()[0].commands.try_recv(),
        Ok(AgentCommand::Prompt(_))
    ));
    (window, backends)
}

#[gpui_kit::test]
fn new_chat_requires_confirmation_while_running(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("chat-new-running");
    let (window, backends) = open_running_chat(&ws, cx);

    // Protect the prompt even before the backend echoes the user message.
    common::run_command(window, "new", cx);
    cx.update_window(window, |_, window, _| {
        assert_eq!(window.find("ok").label(), Some("Stop and start new"));
    })
    .unwrap();
    common::press(window, "escape", cx);
    let events = {
        let backends = backends.lock().unwrap();
        assert_eq!(backends.len(), 1);
        assert!(backends[0].commands.is_empty(), "Esc cancelled the prompt");
        backends[0].events.clone()
    };
    events
        .try_send(AgentEvent::UserMessage("hello".into()))
        .unwrap();
    events
        .try_send(AgentEvent::AssistantFinished("reply".into()))
        .unwrap();
    common::settle(window, cx);
    cx.update_window(window, |_, window, cx| {
        assert!(!window.has_active_dialog(cx));
        assert!(window.find(("message", 1usize)).visible());
    })
    .unwrap();

    // A message can finish before the whole prompt does.
    common::run_command(window, "new", cx);
    cx.update_window(window, |_, window, cx| window.click("ok", cx))
        .unwrap();
    common::settle(window, cx);
    assert_eq!(backends.lock().unwrap().len(), 2);
    assert!(events.is_closed());
    cx.update_window(window, |_, window, cx| {
        assert!(!window.has_active_dialog(cx));
        assert!(window.find_all_by_role(Role::Article).is_empty());
    })
    .unwrap();
}

#[gpui_kit::test]
fn new_chat_skips_confirmation_when_idle(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("chat-new-idle");
    let (window, backends) = open_running_chat(&ws, cx);
    let events = backends.lock().unwrap()[0].events.clone();
    events.try_send(AgentEvent::PromptFinished).unwrap();
    common::settle(window, cx);

    common::run_command(window, "new", cx);
    cx.update_window(window, |_, window, cx| {
        assert!(!window.has_active_dialog(cx));
    })
    .unwrap();
    assert_eq!(backends.lock().unwrap().len(), 2);
    assert!(events.is_closed());
}

#[gpui_kit::test]
fn long_chat_virtualizes_and_navigates(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("chat-nav");
    let count = 180;
    let messages = sample_messages(count, "turn");
    let first_markdown = match &messages[0] {
        Message::User(text) | Message::Assistant(text) => text.clone(),
    };
    let second_markdown = match &messages[1] {
        Message::User(text) | Message::Assistant(text) => text.clone(),
    };

    let (hooks, _backends) = hooks_with_chats(vec![messages]);
    let window = common::open_app_sized(&ws.dir, hooks, 640., 480., cx);
    common::run_command(window, "pi", cx);

    // Opens at the latest message without mounting the entire history.
    cx.update_window(window, |_, window, _| {
        let mounted = window.find_all_by_role(Role::Article);
        assert!(
            mounted.len() < 40,
            "expected virtualized subset of {count} messages, got {}",
            mounted.len()
        );
        assert!(window.find(("message", count - 1)).visible());
        assert!(window.try_find(("message", 0usize)).is_none());
    })
    .unwrap();

    // Jump to top (gg) and yank (yy) the first message's original Markdown.
    common::input(window, "gg", cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.find(("message", 0usize)).visible());
        assert!(window.try_find(("message", count - 1)).is_none());
    })
    .unwrap();
    common::input(window, "yy", cx);
    cx.update(|cx| {
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(first_markdown)
        );
    });

    // Step forward one message (j), yank (yy), then scroll down with Ctrl+d and wheel.
    common::input(window, "j", cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.find(("message", 1usize)).visible());
    })
    .unwrap();
    common::input(window, "yy", cx);
    cx.update(|cx| {
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(second_markdown)
        );
    });

    let before_scroll_y = cx
        .update_window(window, |_, window, _| {
            window.find(("message", 1usize)).bounds().top()
        })
        .unwrap();
    common::press(window, "ctrl-d", cx);
    let after_key_y = cx
        .update_window(window, |_, window, _| {
            window
                .try_find(("message", 1usize))
                .map(|snapshot| snapshot.bounds().top())
        })
        .unwrap();
    assert!(
        after_key_y.is_none_or(|y| y < before_scroll_y),
        "ctrl-d should scroll content upward: before={before_scroll_y:?}, after={after_key_y:?}"
    );

    common::scroll(
        window,
        "conversation",
        ScrollDelta::Pixels(point(px(0.), px(-240.))),
        cx,
    );

    // Jump back to the bottom (G).
    common::input(window, "G", cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.find(("message", count - 1)).visible());
        assert!(window.try_find(("message", 0usize)).is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn streamed_reply_keeps_rendering_after_split_table_delimiter(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("chat-stream-table");
    let (hooks, backends) = hooks_with_chats(vec![vec![]]);
    let window = common::open_app(&ws.dir, hooks, cx);
    common::run_command(window, "pi", cx);
    let events = backends.lock().unwrap()[0].events.clone();
    events.try_send(AgentEvent::AssistantStarted).unwrap();

    for (chunk, expected) in [
        ("| Organization | ASR |\n", "| Organization | ASR |"),
        ("|---|:", "| Organization | ASR | |---|:"),
        ("---:|\n", "Organization ASR"),
        ("| A社 | Yes |\n", "Organization ASR\nA社 Yes"),
        ("\n**回答の末尾**", "Organization ASR\nA社 Yes\n\n回答の末尾"),
    ] {
        events
            .try_send(AgentEvent::AssistantTextDelta(chunk.into()))
            .unwrap();
        // Parse each prefix before the next delta can be coalesced with it.
        common::settle(window, cx);

        // Copy from the rendered TextView, not `yy` (the raw session Markdown).
        let copied = cx
            .update_window(window, |_, window, cx| {
                let message = ("message", 0usize);
                let height = window.find(message).bounds().size.height;
                window.click_at(message, point(px(36.), height - px(6.)), cx);
                window.press("ctrl-a", cx);
                window.press("ctrl-c", cx);
                cx.read_from_clipboard().and_then(|item| item.text())
            })
            .unwrap();
        assert_eq!(copied.as_deref(), Some(expected), "after {chunk:?}");
    }
}

#[gpui_kit::test]
fn streaming_and_history_updates_respect_follow_state(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("chat-stream");
    let initial = 100;
    let reset_count = 120;
    let (hooks, backends) = hooks_with_chats(vec![
        sample_messages(initial, "msg"),
        sample_messages(reset_count, "resumed"),
    ]);
    let window = common::open_app_sized(&ws.dir, hooks, 640., 480., cx);
    common::run_command(window, "pi", cx);

    let events = backends.lock().unwrap()[0].events.clone();

    // While following the latest message, a growing streamed reply stays in view.
    events.try_send(AgentEvent::AssistantStarted).unwrap();
    let mut full = String::new();
    for line in 0..8 {
        let chunk = format!("streamed line {line}\n\n");
        full.push_str(&chunk);
        events
            .try_send(AgentEvent::AssistantTextDelta(chunk))
            .unwrap();
        common::settle(window, cx);
    }
    events.try_send(AgentEvent::AssistantFinished(full)).unwrap();
    common::settle(window, cx);
    let streamed_index = initial;
    cx.update_window(window, |_, window, _| {
        let viewport = window.find("conversation").bounds();
        let streamed = window.find(("message", streamed_index));
        assert!(streamed.visible());
        assert!(
            streamed.bounds().bottom() <= viewport.bottom() + px(1.),
            "streamed reply bottom {:?} fell below viewport bottom {:?}",
            streamed.bounds().bottom(),
            viewport.bottom()
        );
    })
    .unwrap();

    // Wheel-scrolling upward pauses following so new messages do not yank back to bottom.
    common::scroll(
        window,
        "conversation",
        ScrollDelta::Pixels(point(px(0.), px(600.))),
        cx,
    );
    let anchor_index = cx
        .update_window(window, |_, window, _| {
            assert!(
                window
                    .try_find(("message", streamed_index))
                    .is_none_or(|m| !m.visible()),
                "scrolling up should move the latest message out of view"
            );
            let visible = window
                .find_all_by_role(Role::Article)
                .into_iter()
                .find(|m| m.visible())
                .expect("a message should remain visible after scrolling up");
            visible.path().last().cloned().unwrap()
        })
        .unwrap();

    events
        .try_send(AgentEvent::UserMessage("later question".into()))
        .unwrap();
    events.try_send(AgentEvent::AssistantStarted).unwrap();
    events
        .try_send(AgentEvent::AssistantTextDelta("later answer".into()))
        .unwrap();
    events
        .try_send(AgentEvent::AssistantFinished("later answer".into()))
        .unwrap();
    common::settle(window, cx);
    let latest_index = streamed_index + 2;
    cx.update_window(window, |_, window, _| {
        assert!(window.find(anchor_index.clone()).visible());
        assert!(
            window
                .try_find(("message", latest_index))
                .is_none_or(|m| !m.visible()),
            "incoming messages must not override a paused scroll position"
        );
    })
    .unwrap();

    // Resume following before exercising removal and reset.
    common::input(window, "G", cx);

    // Removing an empty assistant message and resetting the session via :new stay consistent.
    events.try_send(AgentEvent::AssistantStarted).unwrap();
    events
        .try_send(AgentEvent::AssistantTextDelta("ephemeral".into()))
        .unwrap();
    common::settle(window, cx);
    events
        .try_send(AgentEvent::AssistantFinished(String::new()))
        .unwrap();
    common::settle(window, cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.try_find(("message", latest_index + 1)).is_none());
        assert!(window.find(("message", latest_index)).visible());
    })
    .unwrap();

    common::run_command(window, "new", cx);
    cx.update_window(window, |_, window, _| {
        assert!(window.find_all_by_role(Role::Article).len() < 40);
        assert!(window.find(("message", reset_count - 1)).visible());
        assert!(window.try_find(("message", 0usize)).is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn coalesced_streaming_deltas_and_context_usage_work(cx: &mut TestAppContext) {
    let ws = common::TempWorkspace::new("chat-coalesce");
    let (hooks, backends) = hooks_with_chats(vec![vec![Message::User("q".into())]]);
    let window = common::open_app_sized(&ws.dir, hooks, 640., 480., cx);
    common::run_command(window, "pi", cx);

    let events = backends.lock().unwrap()[0].events.clone();
    events.try_send(AgentEvent::AssistantStarted).unwrap();
    let mut expected = String::new();
    for i in 0..70 {
        let part = format!("c{i} ");
        expected.push_str(&part);
        events
            .try_send(AgentEvent::AssistantTextDelta(part))
            .unwrap();
    }
    events
        .try_send(AgentEvent::ContextUsageUpdated(Some(ContextUsage {
            used_tokens: 25_000,
            limit_tokens: 100_000,
        })))
        .unwrap();
    events
        .try_send(AgentEvent::AssistantFinished(expected.clone()))
        .unwrap();
    common::settle(window, cx);

    common::input(window, "yy", cx);
    cx.update(|cx| {
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some(expected)
        );
    });
    cx.update_window(window, |_, window, _| {
        assert_eq!(
            window.find("context-usage").label(),
            Some("Context: 75% left · 75k / 100k tokens")
        );
    })
    .unwrap();

    // Remove an empty streamed turn, then replace a subsequent streamed turn.
    events.try_send(AgentEvent::AssistantStarted).unwrap();
    events
        .try_send(AgentEvent::AssistantTextDelta("drop".into()))
        .unwrap();
    events
        .try_send(AgentEvent::AssistantFinished(String::new()))
        .unwrap();
    events.try_send(AgentEvent::AssistantStarted).unwrap();
    events
        .try_send(AgentEvent::AssistantTextDelta("v1".into()))
        .unwrap();
    common::settle(window, cx);
    events
        .try_send(AgentEvent::AssistantFinished("v2".into()))
        .unwrap();
    common::settle(window, cx);

    common::input(window, "yy", cx);
    cx.update(|cx| {
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("v2".to_string())
        );
    });
}
