use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use gpui_kit::{
    Context, Entity, EntityId, EventEmitter, InteractiveElement as _, IntoElement, Keystroke,
    ListAlignment, ListOffset, ListState, ParentElement as _, Pixels, Render, Styled as _,
    Subscription, Window, base::TestSupportExt as _, div, list, prelude::FluentBuilder as _, px,
};

use crate::{agent::Message, markdown::{LinkHandler, OpenLink}, mode::Mode};

use super::{
    message::ChatMessage,
    session::{ChatSession, ConversationChange},
};

/// Pre-measure roughly one viewport above and below so rapid scrolling and
/// page jumps land on measured messages without measuring the whole history.
const OVERDRAW: Pixels = px(1000.);

#[derive(Clone, Copy)]
enum ScrollTarget {
    Item(usize),
    End,
}

struct MessageEntry {
    message: ChatMessage,
    _document: Subscription,
}

/// Markdown rendering and scroll state belong to a pane, not to the session.
pub(super) struct ConversationView {
    session: Entity<ChatSession>,
    messages: Vec<MessageEntry>,
    doc_indices: HashMap<EntityId, usize>,
    list: ListState,
    /// None follows the latest message; a cursor pauses automatic scrolling.
    current: Option<usize>,
    pending_scroll: Option<ScrollTarget>,
    base: PathBuf,
    visible: bool,
}

impl ConversationView {
    pub(super) fn new(session: &Entity<ChatSession>, base: &Path, cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| {
            for entry in &this.messages { entry.message.shutdown(cx); }
        }).detach();
        cx.observe_global::<Mode>(|this, cx| {
            if this.visible {
                cx.notify();
            }
        })
        .detach();
        let messages: Vec<_> = session
            .read(cx)
            .messages
            .clone()
            .into_iter()
            .map(|message| Self::make_entry(message, base, true, cx))
            .collect();
        let doc_indices: HashMap<_, _> = messages
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.message.document().entity_id(), index))
            .collect();
        let list = ListState::new(messages.len(), ListAlignment::Top, OVERDRAW);
        let weak = cx.entity().downgrade();
        list.set_scroll_handler(move |event, _, cx| {
            let _ = weak.update(cx, |this, cx| {
                this.pause_following_at(event.visible_range.start);
                cx.notify();
            });
        });
        cx.subscribe(session, |this, _, change, cx| {
            let mut list_mutated = true;
            match change {
                ConversationChange::Reset(messages) => {
                    for entry in &this.messages { entry.message.shutdown(cx); }
                    let base = this.base.clone();
                    let visible = this.visible;
                    this.messages = messages
                        .iter()
                        .cloned()
                        .map(|message| Self::make_entry(message, &base, visible, cx))
                        .collect();
                    this.doc_indices.clear();
                    this.doc_indices.reserve(this.messages.len());
                    for (index, entry) in this.messages.iter().enumerate() {
                        this.doc_indices
                            .insert(entry.message.document().entity_id(), index);
                    }
                    this.list.reset(this.messages.len());
                    this.current = None;
                    this.pending_scroll = Some(ScrollTarget::End);
                }
                ConversationChange::Append(message) => {
                    let index = this.messages.len();
                    let base = this.base.clone();
                    let visible = this.visible;
                    let entry = Self::make_entry(message.clone(), &base, visible, cx);
                    this.doc_indices
                        .insert(entry.message.document().entity_id(), index);
                    this.messages.push(entry);
                    if index > 0 {
                        // The previous last message now renders a bottom gap.
                        this.list.remeasure_items(index - 1..index);
                    }
                    this.list.splice(index..index, 1);
                }
                ConversationChange::AppendText(index, text) => {
                    this.messages[*index].message.append_text(text, cx);
                    // The document observer remeasures and follows once the update commits.
                    list_mutated = false;
                }
                ConversationChange::Replace(index, message) => {
                    let (Message::User(text) | Message::Assistant(text)) = message;
                    this.messages[*index].message.set_text(text, cx);
                    // An identical user echo still changes the pending label.
                    list_mutated = matches!(message, Message::User(_));
                    if list_mutated {
                        this.list.remeasure_items(*index..*index + 1);
                    }
                }
                ConversationChange::Remove(index) => {
                    let removed = this.messages.remove(*index);
                    this.doc_indices
                        .remove(&removed.message.document().entity_id());
                    removed.message.shutdown(cx);
                    for (offset, entry) in this.messages[*index..].iter().enumerate() {
                        this.doc_indices
                            .insert(entry.message.document().entity_id(), *index + offset);
                    }
                    this.list.splice(*index..*index + 1, 0);
                    if *index == this.messages.len() && *index > 0 {
                        // The new last message drops its bottom gap.
                        this.list.remeasure_items(*index - 1..*index);
                    }
                    if let Some(current) = this.current
                        && *index <= current
                    {
                        this.current = this.messages.len().checked_sub(1).map(|last| {
                            if current > *index { current - 1 } else { current.min(last) }
                        });
                        if let Some(current) = this.current {
                            this.pending_scroll = Some(ScrollTarget::Item(current));
                        }
                    }
                }
            }
            if list_mutated {
                if this.current.is_none() {
                    this.pending_scroll = Some(ScrollTarget::End);
                }
                cx.notify();
            }
        })
        .detach();
        Self {
            session: session.clone(),
            messages,
            doc_indices,
            list,
            current: None,
            pending_scroll: Some(ScrollTarget::End),
            base: base.into(),
            visible: true,
        }
    }

    fn make_entry(
        message: Message,
        base: &Path,
        visible: bool,
        cx: &mut Context<Self>,
    ) -> MessageEntry {
        let message = ChatMessage::new(message, base, cx);
        message.set_visible(visible, cx);
        let document = message.document().clone();
        let document_id = document.entity_id();
        let _document = cx.observe(&document, move |this, _, cx| {
            if let Some(&index) = this.doc_indices.get(&document_id) {
                this.list.remeasure_items(index..index + 1);
                if this.current.is_none() {
                    this.pending_scroll = Some(ScrollTarget::End);
                }
                cx.notify();
            }
        });
        MessageEntry { message, _document }
    }

    pub(super) fn current_message(&self) -> Option<usize> {
        self.current.or_else(|| self.messages.len().checked_sub(1))
    }

    pub(super) fn move_message(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(current) = self.current_message() else { return; };
        let next = if forward {
            (current + 1).min(self.messages.len() - 1)
        } else {
            current.saturating_sub(1)
        };
        self.current = Some(next);
        self.pending_scroll = Some(ScrollTarget::Item(next));
        cx.notify();
    }

    fn follow_latest(&mut self, cx: &mut Context<Self>) {
        self.current = None;
        self.pending_scroll = Some(ScrollTarget::End);
        cx.notify();
    }

    pub(super) fn scroll_to_edge(&mut self, bottom: bool, cx: &mut Context<Self>) {
        if bottom {
            self.follow_latest(cx);
        } else {
            self.current = (!self.messages.is_empty()).then_some(0);
            self.pending_scroll = Some(ScrollTarget::Item(0));
            cx.notify();
        }
    }

    pub(super) fn scroll_key(&mut self, key: &Keystroke, cx: &mut Context<Self>) -> bool {
        use crate::keymap::{ScrollNav, ScrollOpts};

        if *cx.global::<Mode>() != Mode::Normal {
            return false;
        }
        let Some(nav) = ScrollNav::from_keystroke(
            key,
            ScrollOpts {
                jk: false,
                arrows: true,
                ctrl_udbf: true,
                pages: true,
                home_end: true,
                shift_g: false,
            },
        ) else {
            return false;
        };
        let height = self.list.viewport_bounds().size.height.max(px(24.));
        let delta = match nav {
            ScrollNav::LineUp => -px(24.),
            ScrollNav::LineDown => px(24.),
            ScrollNav::HalfUp => -(height * 0.5),
            ScrollNav::HalfDown => height * 0.5,
            ScrollNav::PageUp => -(height * 0.9),
            ScrollNav::PageDown => height * 0.9,
            ScrollNav::Top => {
                self.scroll_to_edge(false, cx);
                return true;
            }
            ScrollNav::Bottom => {
                self.scroll_to_edge(true, cx);
                return true;
            }
        };
        // Cancel a queued follow request before it reaches the next layout pass.
        self.pending_scroll = None;
        self.list.scroll_by(delta);
        self.pause_following_at(self.list.logical_scroll_top().item_ix);
        cx.notify();
        true
    }

    fn pause_following_at(&mut self, top_item: usize) {
        self.pending_scroll = None;
        self.current = self
            .messages
            .len()
            .checked_sub(1)
            .map(|last| top_item.min(last));
    }

    pub(super) fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        let changed = self.visible != visible;
        self.visible = visible;
        for entry in &self.messages { entry.message.set_visible(visible, cx); }
        if changed && visible {
            cx.notify();
        }
    }
}

impl EventEmitter<OpenLink> for ConversationView {}

impl Render for ConversationView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(target) = self.pending_scroll.take() {
            match target {
                ScrollTarget::Item(index) => self.list.scroll_to(ListOffset {
                    item_ix: index,
                    offset_in_item: px(0.),
                }),
                ScrollTarget::End => self.list.scroll_to_end(),
            }
        }
        let current = (*cx.global::<Mode>() == Mode::Normal)
            .then(|| self.current_message())
            .flatten();
        let view = cx.entity();
        let link_target = view.downgrade();
        let on_link: LinkHandler = Arc::new(move |link, _, cx| {
            let _ = link_target.update(cx, |_, cx| cx.emit(link));
        });
        div()
            .id("conversation")
            .size_full()
            .min_h_0()
            .child(
                list(self.list.clone(), move |index, _, cx| {
                    let conversation = view.read(cx);
                    let Some(entry) = conversation.messages.get(index) else {
                        return div().into_any_element();
                    };
                    let is_last = index + 1 == conversation.messages.len();
                    div()
                        .w_full()
                        .px_6()
                        .when(!is_last, |item| item.pb_5())
                        .child(entry.message.view(
                            index,
                            current == Some(index),
                            conversation.session.read(cx).pending_user == Some(index),
                            on_link.clone(),
                            cx,
                        ))
                        .into_any_element()
                })
                .size_full()
                .py_6(),
            )
            .test_support()
    }
}
