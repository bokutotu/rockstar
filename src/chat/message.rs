use std::path::Path;
use gpui_kit::{
    App, Entity, InteractiveElement as _, IntoElement, ParentElement as _, Role,
    StatefulInteractiveElement as _, Styled as _,
    base::{TestSupportExt as _, TextViewState},
    component::ActiveTheme as _, div, prelude::FluentBuilder as _, px, rgb, rgba,
};

use crate::{
    agent::Message,
    markdown::{LinkHandler, MarkdownContent},
};

pub(super) struct ChatMessage {
    is_user: bool,
    content: MarkdownContent,
}

impl ChatMessage {
    pub(super) fn new(message: Message, base: &Path, cx: &mut App) -> Self {
        let (is_user, text) = match message {
            Message::User(text) => (true, text),
            Message::Assistant(text) => (false, text),
        };
        Self {
            is_user,
            content: MarkdownContent::new(&text, base, cx),
        }
    }

    pub(super) fn append_text(&mut self, text: &str, cx: &mut App) {
        self.content.append_text(text, cx);
    }

    pub(super) fn set_text(&mut self, text: &str, cx: &mut App) {
        self.content.set_text(text, cx);
    }

    pub(super) fn set_visible(&self, visible: bool, cx: &mut App) {
        self.content.set_visible(visible, cx);
    }

    pub(super) fn shutdown(&self, cx: &mut App) {
        self.content.shutdown(cx);
    }

    pub(super) fn document(&self) -> &Entity<TextViewState> {
        self.content.document()
    }

    pub(super) fn view(
        &self,
        index: usize,
        current: bool,
        pending: bool,
        on_link: LinkHandler,
        cx: &App,
    ) -> impl IntoElement + use<> {
        let (label, color) = if self.is_user {
            (if pending { "You · Pending" } else { "You" }, rgb(0x2563eb))
        } else {
            ("Assistant", rgb(0x0f766e))
        };
        div()
            .id(("message", index))
            .role(Role::Article)
            .aria_label(label)
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap_2()
            .border_l_2()
            .border_color(if current { color } else { rgba(0x00000000) })
            .pl_3()
            .when(current, |message| message.bg(cx.theme().accent))
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                    .text_color(color)
                    .child(label),
            )
            .child(self.content.view(Some(on_link)))
            .test_support()
    }
}
