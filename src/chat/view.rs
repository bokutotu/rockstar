use std::path::Path;

use gpui_kit::{
    App, AppContext as _, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Render, Role,
    StatefulInteractiveElement as _, StyleRefinement, Styled as _, Window,
    base::TestSupportExt as _, component::ActiveTheme as _, div,
};

use crate::{agent::Message, markdown::OpenLink};

use super::{
    composer::{Composer, ComposerView},
    conversation::ConversationView,
    session::ChatSession,
};

/// One window onto a session. Each pane retains its own scroll and cursor
/// positions when cycling away from a session and back again.
pub(crate) struct ChatPane {
    focus: FocusHandle,
    pub(crate) session: Entity<ChatSession>,
    conversation: Entity<ConversationView>,
    composer: Entity<ComposerView>,
}

impl ChatPane {
    pub(crate) fn new(
        session: Entity<ChatSession>,
        root: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Live status changes must reach every pane without rebuilding its conversation.
        cx.observe(&session, |_, _, cx| cx.notify()).detach();
        let conversation = cx.new(|cx| ConversationView::new(&session, root, cx));
        cx.subscribe(&conversation, |_, _, event: &OpenLink, cx| {
            cx.emit(event.clone());
        })
        .detach();
        Self {
            focus: cx.focus_handle(),
            conversation,
            composer: cx
                .new(|cx| ComposerView::new(session.clone(), root.to_path_buf(), window, cx)),
            session,
        }
    }

    pub(crate) fn set_visible(&self, visible: bool, cx: &mut App) {
        self.conversation.update(cx, |view, cx| view.set_visible(visible, cx));
    }

    pub(crate) fn move_message(&self, forward: bool, cx: &mut App) {
        self.conversation.update(cx, |view, cx| view.move_message(forward, cx));
    }

    pub(crate) fn scroll_to_edge(&self, bottom: bool, cx: &mut App) {
        self.conversation.update(cx, |view, cx| view.scroll_to_edge(bottom, cx));
    }

    pub(crate) fn scroll_key(&self, key: &gpui_kit::Keystroke, cx: &mut App) -> bool {
        self.conversation.update(cx, |view, cx| view.scroll_key(key, cx))
    }

    pub(crate) fn yank_message(&self, cx: &mut App) {
        let Some(index) = self.conversation.read(cx).current_message() else { return; };
        let text = match self.session.read(cx).messages.get(index) {
            Some(Message::User(text) | Message::Assistant(text)) => text.clone(),
            None => return,
        };
        // Copy the original Markdown, not the rendered text or the role label.
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    pub(crate) fn focus_input(&self, window: &mut Window, cx: &mut App) {
        self.conversation.update(cx, |view, cx| view.follow_latest(cx));
        self.composer
            .update(cx, |composer, cx| composer.focus(window, cx));
    }
}

impl EventEmitter<OpenLink> for ChatPane {}

impl Focusable for ChatPane {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for ChatPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("chat")
            .role(Role::Group)
            .aria_label(self.session.read(cx).label())
            .track_focus(&self.focus)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if !this.focus.contains_focused(window, cx) {
                        this.focus.focus(window, cx);
                    }
                }),
            )
            .size_full()
            .min_w_0()
            .relative()
            .flex()
            .flex_col()
            // Typing in the composer must not rebuild the unchanged conversation.
            .child(
                self.conversation
                    .clone()
                    .cached(StyleRefinement::default().flex_1().min_h_0().w_full()),
            )
            .children(
                self.session.read(cx).activity.as_deref().map(|text| activity_view(text, cx)),
            )
            .child(Composer::new(&self.composer))
    }
}

fn activity_view(text: &str, cx: &App) -> impl IntoElement + use<> {
    div()
        .id("chat-activity")
        .role(Role::Status)
        .aria_label(text.to_owned())
        .w_full()
        .min_w_0()
        .flex_shrink_0()
        .px_4()
        .py_1()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .truncate()
        .child(text.to_owned())
        .test_support()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpui_kit::{
        AnyWindowHandle, Bounds, Keystroke, Point, Role, ScrollDelta, TestAppContext, WindowBounds,
        WindowOptions, point, px, size,
        test::{TestQueryExt as _, TestWindowExt as _},
    };

    use crate::agent::{self, AgentBackend, AgentEvent, AgentKind, Message, OpenedChat};

    use super::*;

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

    fn open_chat(
        messages: Vec<Message>,
        cx: &mut TestAppContext,
    ) -> (AnyWindowHandle, Entity<ChatSession>, Entity<ChatPane>, AgentBackend) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::mode::init(cx);
        });
        let (agent, backend) = agent::channel();
        let (window, (session, pane)) = cx.update(|cx| {
            let bounds = Bounds {
                origin: Point::default(),
                size: size(px(640.), px(480.)),
            };
            let mut created_session = None;
            let (window, pane) = gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    let session = cx.new(|cx| {
                        ChatSession::new(
                            OpenedChat { agent, messages },
                            AgentKind::Pi,
                            1,
                            window,
                            cx,
                        )
                    });
                    created_session = Some(session.clone());
                    cx.new(|cx| ChatPane::new(session, Path::new("/tmp"), window, cx))
                },
            )
            .expect("open chat test window");
            (window, (created_session.unwrap(), pane))
        });
        settle(window, cx);
        (window, session, pane, backend)
    }

    fn settle(window: AnyWindowHandle, cx: &mut TestAppContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update_window(window, |_, window, cx| window.render_frame(cx))
                .unwrap();
        }
    }

    #[gpui_kit::test]
    fn long_chat_virtualizes_and_navigates(cx: &mut TestAppContext) {
        let count = 180;
        let messages = sample_messages(count, "turn");
        let first_markdown = match &messages[0] {
            Message::User(text) | Message::Assistant(text) => text.clone(),
        };
        let second_markdown = match &messages[1] {
            Message::User(text) | Message::Assistant(text) => text.clone(),
        };
        let (window, _session, pane, _backend) = open_chat(messages, cx);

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

        // Jump to top (gg) and yank the first message's original Markdown.
        cx.update(|cx| pane.update(cx, |pane, cx| pane.scroll_to_edge(false, cx)));
        settle(window, cx);
        cx.update_window(window, |_, window, cx| {
            assert!(window.find(("message", 0usize)).visible());
            assert!(window.try_find(("message", count - 1)).is_none());
            pane.update(cx, |pane, cx| pane.yank_message(cx));
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some(first_markdown)
            );
        })
        .unwrap();

        // Step forward one message (j), then scroll down with Ctrl+d and wheel.
        cx.update(|cx| pane.update(cx, |pane, cx| pane.move_message(true, cx)));
        settle(window, cx);
        cx.update_window(window, |_, window, cx| {
            assert!(window.find(("message", 1usize)).visible());
            pane.update(cx, |pane, cx| pane.yank_message(cx));
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some(second_markdown)
            );
        })
        .unwrap();

        let ctrl_d = Keystroke::parse("ctrl-d").unwrap();
        let before_scroll_y = cx
            .update_window(window, |_, window, _| {
                window.find(("message", 1usize)).bounds().top()
            })
            .unwrap();
        cx.update(|cx| {
            assert!(pane.update(cx, |pane, cx| pane.scroll_key(&ctrl_d, cx)));
        });
        settle(window, cx);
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

        cx.update_window(window, |_, window, cx| {
            window.scroll(
                "conversation",
                ScrollDelta::Pixels(point(px(0.), px(-240.))),
                cx,
            );
        })
        .unwrap();
        settle(window, cx);

        // Jump back to the bottom (G).
        cx.update(|cx| pane.update(cx, |pane, cx| pane.scroll_to_edge(true, cx)));
        settle(window, cx);
        cx.update_window(window, |_, window, _| {
            assert!(window.find(("message", count - 1)).visible());
            assert!(window.try_find(("message", 0usize)).is_none());
        })
        .unwrap();
    }

    #[gpui_kit::test]
    fn streaming_and_history_updates_respect_follow_state(cx: &mut TestAppContext) {
        let initial = 100;
        let (window, session, pane, backend) = open_chat(sample_messages(initial, "msg"), cx);

        // While following the latest message, a growing streamed reply stays in view.
        backend.events.try_send(AgentEvent::AssistantStarted).unwrap();
        let mut full = String::new();
        for line in 0..8 {
            let chunk = format!("streamed line {line}\n\n");
            full.push_str(&chunk);
            backend
                .events
                .try_send(AgentEvent::AssistantTextDelta(chunk))
                .unwrap();
            settle(window, cx);
        }
        backend
            .events
            .try_send(AgentEvent::AssistantFinished(full))
            .unwrap();
        settle(window, cx);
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
        cx.update_window(window, |_, window, cx| {
            window.scroll(
                "conversation",
                ScrollDelta::Pixels(point(px(0.), px(600.))),
                cx,
            );
        })
        .unwrap();
        settle(window, cx);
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

        backend
            .events
            .try_send(AgentEvent::UserMessage("later question".into()))
            .unwrap();
        backend.events.try_send(AgentEvent::AssistantStarted).unwrap();
        backend
            .events
            .try_send(AgentEvent::AssistantTextDelta("later answer".into()))
            .unwrap();
        backend
            .events
            .try_send(AgentEvent::AssistantFinished("later answer".into()))
            .unwrap();
        settle(window, cx);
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

        // Focusing the composer resumes following and reveals the newest message.
        cx.update_window(window, |_, window, cx| {
            pane.update(cx, |pane, cx| pane.focus_input(window, cx));
        })
        .unwrap();
        settle(window, cx);
        cx.update_window(window, |_, window, _| {
            assert!(window.find(("message", latest_index)).visible());
        })
        .unwrap();

        // Removing an empty assistant message and resetting the session stay consistent.
        backend.events.try_send(AgentEvent::AssistantStarted).unwrap();
        backend
            .events
            .try_send(AgentEvent::AssistantTextDelta("ephemeral".into()))
            .unwrap();
        settle(window, cx);
        backend
            .events
            .try_send(AgentEvent::AssistantFinished(String::new()))
            .unwrap();
        settle(window, cx);
        cx.update_window(window, |_, window, _| {
            assert!(window.try_find(("message", latest_index + 1)).is_none());
            assert!(window.find(("message", latest_index)).visible());
        })
        .unwrap();

        let (replacement_agent, _replacement_backend) = agent::channel();
        let reset_count = 120;
        cx.update_window(window, |_, window, cx| {
            session.update(cx, |session, cx| {
                session.replace(
                    OpenedChat {
                        agent: replacement_agent,
                        messages: sample_messages(reset_count, "resumed"),
                    },
                    AgentKind::Pi,
                    1,
                    window,
                    cx,
                );
            });
        })
        .unwrap();
        settle(window, cx);
        cx.update_window(window, |_, window, _| {
            assert!(window.find_all_by_role(Role::Article).len() < 40);
            assert!(window.find(("message", reset_count - 1)).visible());
            assert!(window.try_find(("message", 0usize)).is_none());
        })
        .unwrap();
    }
}
