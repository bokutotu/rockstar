use async_channel::Sender;
use gpui_kit::{
    Context, EventEmitter, SharedString, Task, Window,
    component::{WindowExt as _, notification::Notification},
};

use crate::agent::{
    AgentCommand, AgentError, AgentEvent, AgentKind, ContextUsage, Message, ModelChoice, ModelStatus,
    OpenedChat, PromptRequest,
};

#[derive(Debug)]
pub(crate) enum ModelListState {
    Idle,
    Loading { request_id: u64 },
    Loaded(Vec<ModelChoice>),
    Failed(String),
}

#[derive(Debug)]
pub(crate) enum ModelApplyState {
    Idle,
    Applying { request_id: u64 },
    Applied,
    Failed(String),
}

/// A conversation and draft shared by every pane displaying this session.
/// The single receiver lives here, not in a view: splitting must not distribute
/// incoming events between competing consumers.
pub(crate) struct ChatSession {
    pub(crate) kind: AgentKind,
    pub(crate) number: usize,
    pub(super) messages: Vec<Message>,
    /// Pi dispatches one prompt at a time. Its user echo confirms this row.
    pub(super) pending_user: Option<usize>,
    pub(super) draft: SharedString,
    /// Current tool or compaction activity; never part of history.
    pub(super) activity: Option<String>,
    pub(super) context_usage: Option<ContextUsage>,
    model: Option<ModelChoice>,
    effort: Option<String>,
    model_editable: bool,
    model_list: ModelListState,
    model_apply: ModelApplyState,
    next_model_request: u64,
    commands: Sender<AgentCommand>,
    /// Count from submission, including prompts queued behind the active one.
    outstanding_prompts: usize,
    assistant: Option<usize>,
    _events: Task<()>,
}

pub(super) enum ConversationChange {
    Reset(Vec<Message>),
    Append(Message),
    AppendText(usize, String),
    Replace(usize, Message),
    Remove(usize),
}

impl EventEmitter<ConversationChange> for ChatSession {}

impl ChatSession {
    pub(crate) fn new(
        opened: OpenedChat,
        kind: AgentKind,
        number: usize,
        prompt_sent: bool,
        new_session: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let OpenedChat {
            mut agent,
            messages,
            status,
        } = opened;
        let events = agent.take_results().expect("session owns agent events");
        const MAX_COALESCED_DELTAS: usize = 64;
        let task = cx.spawn_in(window, async move |this, cx| {
            let mut pending: Option<AgentEvent> = None;
            loop {
                let event = match pending.take() {
                    Some(event) => event,
                    None => match events.recv().await {
                        Ok(event) => event,
                        Err(_) => break,
                    },
                };
                let event = match event {
                    AgentEvent::AssistantTextDelta(mut text) => {
                        for _ in 0..MAX_COALESCED_DELTAS {
                            match events.try_recv() {
                                Ok(AgentEvent::AssistantTextDelta(more)) => text.push_str(&more),
                                Ok(other) => {
                                    pending = Some(other);
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                        AgentEvent::AssistantTextDelta(text)
                    }
                    other => other,
                };
                if this
                    .update_in(cx, |this, window, cx| this.apply_event(event, window, cx))
                    .is_err()
                {
                    return;
                }
            }
            let _ = this.update_in(cx, |this, _, cx| {
                this.finish_prompt(cx);
                this.outstanding_prompts = 0;
                this.set_context_usage(None, cx);
                let message = this.kind.disconnected_message();
                this.fail_pending_model_operations(message);
                cx.notify();
            });
        });
        Self {
            kind,
            number,
            messages,
            pending_user: None,
            draft: "".into(),
            activity: None,
            context_usage: None,
            model: status.model,
            effort: status.effort,
            model_editable: new_session && !prompt_sent,
            model_list: ModelListState::Idle,
            model_apply: ModelApplyState::Idle,
            next_model_request: 0,
            commands: agent.command_sender(),
            outstanding_prompts: usize::from(prompt_sent),
            assistant: None,
            _events: task,
        }
    }

    pub(crate) fn label(&self) -> String {
        format!("{} {}", self.kind.label(), self.number)
    }

    /// Keep this session's identity while replacing its conversation and connection.
    pub(crate) fn replace(
        &mut self,
        opened: OpenedChat,
        kind: AgentKind,
        number: usize,
        prompt_sent: bool,
        new_session: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Dropping the old receiver task prevents late replies from entering the new chat.
        *self = Self::new(opened, kind, number, prompt_sent, new_session, window, cx);
        cx.emit(ConversationChange::Reset(self.messages.clone()));
        cx.notify();
    }

    pub(crate) fn is_running(&self) -> bool {
        self.outstanding_prompts > 0
    }

    pub(crate) fn can_select_model(&self) -> bool {
        self.model_editable
    }

    pub(crate) fn model(&self) -> Option<&ModelChoice> {
        self.model.as_ref()
    }

    pub(crate) fn model_status(&self) -> Option<String> {
        let model = self.model.as_ref()?;
        Some(match &self.effort {
            Some(effort) => format!("Model: {} · {}", model.label, effort),
            None => format!("Model: {}", model.label),
        })
    }

    fn set_model_status(&mut self, status: ModelStatus) {
        self.model = status.model;
        self.effort = status.effort;
    }

    pub(crate) fn model_list_state(&self) -> &ModelListState {
        &self.model_list
    }

    pub(crate) fn model_apply_state(&self) -> &ModelApplyState {
        &self.model_apply
    }

    pub(crate) fn start_model_list(&mut self, cx: &mut Context<Self>) {
        self.next_model_request += 1;
        let request_id = self.next_model_request;
        self.model_list = ModelListState::Loading { request_id };
        self.model_apply = ModelApplyState::Idle;
        if self
            .commands
            .try_send(AgentCommand::ListModels { request_id })
            .is_err()
        {
            self.model_list = ModelListState::Failed(self.kind.disconnected_message());
        }
        cx.notify();
    }

    pub(crate) fn select_model(&mut self, model: ModelChoice, cx: &mut Context<Self>) {
        self.next_model_request += 1;
        let request_id = self.next_model_request;
        self.model_apply = ModelApplyState::Applying { request_id };
        if self
            .commands
            .try_send(AgentCommand::SetModel { request_id, model })
            .is_err()
        {
            self.model_apply = ModelApplyState::Failed(self.kind.disconnected_message());
        }
        cx.notify();
    }

    fn fail_pending_model_operations(&mut self, message: String) {
        if matches!(self.model_list, ModelListState::Loading { .. }) {
            self.model_list = ModelListState::Failed(message.clone());
        }
        if matches!(self.model_apply, ModelApplyState::Applying { .. }) {
            self.model_apply = ModelApplyState::Failed(message);
        }
    }

    pub(super) fn submit(&mut self, text: String) -> Result<(), AgentError> {
        self.commands
            .try_send(AgentCommand::Prompt(PromptRequest { text }))
            .map_err(|_| anyhow::anyhow!(self.kind.disconnected_message()))?;
        self.model_editable = false;
        self.outstanding_prompts += 1;
        Ok(())
    }

    pub(crate) fn cancel(&self) -> Result<(), AgentError> {
        self.commands
            .try_send(AgentCommand::Cancel)
            .map_err(|_| anyhow::anyhow!(self.kind.disconnected_message()))
    }

    pub(super) fn set_draft(&mut self, draft: SharedString, cx: &mut Context<Self>) {
        if self.draft != draft {
            self.draft = draft;
            cx.notify();
        }
    }

    fn set_activity(&mut self, value: Option<String>, cx: &mut Context<Self>) {
        if self.activity != value {
            self.activity = value;
            cx.notify();
        }
    }

    fn set_context_usage(&mut self, usage: Option<ContextUsage>, cx: &mut Context<Self>) {
        if self.context_usage != usage {
            self.context_usage = usage;
            cx.notify();
        }
    }

    fn append(&mut self, message: Message, cx: &mut Context<Self>) {
        self.messages.push(message.clone());
        cx.emit(ConversationChange::Append(message));
    }

    fn finish_prompt(&mut self, cx: &mut Context<Self>) {
        self.outstanding_prompts = self.outstanding_prompts.saturating_sub(1);
        // An extension may handle a command without creating a user message.
        if let Some(index) = self.pending_user.take() {
            self.messages.remove(index);
            cx.emit(ConversationChange::Remove(index));
        }
        self.set_activity(None, cx);
    }

    fn apply_event(&mut self, event: AgentEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            AgentEvent::UserMessagePending(text) => {
                self.pending_user = Some(self.messages.len());
                self.append(Message::User(text), cx);
            }
            AgentEvent::UserMessage(text) => {
                let message = Message::User(text);
                if let Some(index) = self.pending_user.take() {
                    // Use Pi's final text, which input hooks may have transformed.
                    self.messages[index] = message.clone();
                    cx.emit(ConversationChange::Replace(index, message));
                } else {
                    self.append(message, cx);
                }
            }
            AgentEvent::AssistantStarted => self.assistant = None,
            AgentEvent::AssistantTextDelta(text) => {
                if text.is_empty() {
                    return;
                }
                if let Some(index) = self.assistant {
                    if let Message::Assistant(content) = &mut self.messages[index] {
                        content.push_str(&text);
                    }
                    cx.emit(ConversationChange::AppendText(index, text));
                } else {
                    self.assistant = Some(self.messages.len());
                    self.append(Message::Assistant(text), cx);
                }
            }
            AgentEvent::AssistantFinished(text) => {
                if let Some(index) = self.assistant.take() {
                    if text.is_empty() {
                        self.messages.remove(index);
                        cx.emit(ConversationChange::Remove(index));
                    } else {
                        let message = Message::Assistant(text);
                        self.messages[index] = message.clone();
                        cx.emit(ConversationChange::Replace(index, message));
                    }
                } else if !text.is_empty() {
                    self.append(Message::Assistant(text), cx);
                }
            }
            AgentEvent::ToolActivity(text) => self.set_activity(Some(text), cx),
            AgentEvent::CompactionStarted => {
                self.set_activity(Some("Compacting context…".into()), cx)
            }
            AgentEvent::CompactionEnded => {
                self.set_activity(None, cx);
                self.set_context_usage(None, cx);
            }
            AgentEvent::ContextUsageUpdated(usage) => self.set_context_usage(usage, cx),
            AgentEvent::PromptFinished | AgentEvent::PromptCancelled => self.finish_prompt(cx),
            AgentEvent::PendingPromptsReturned(prompts) => {
                self.outstanding_prompts = self.outstanding_prompts.saturating_sub(prompts.len());
                let draft = restore_pending_prompts(&self.draft, &prompts);
                self.set_draft(draft.into(), cx);
            }
            AgentEvent::ModelsListed { request_id, result } => {
                if matches!(
                    self.model_list,
                    ModelListState::Loading { request_id: current } if current == request_id
                ) {
                    self.model_list = match result {
                        Ok(models) => ModelListState::Loaded(models),
                        Err(error) => ModelListState::Failed(error),
                    };
                    cx.notify();
                }
            }
            AgentEvent::ModelChanged { request_id, result } => {
                if matches!(
                    self.model_apply,
                    ModelApplyState::Applying { request_id: current, .. } if current == request_id
                ) {
                    match result {
                        Ok(status) => {
                            self.set_model_status(status);
                            self.model_apply = ModelApplyState::Applied;
                        }
                        Err(error) => self.model_apply = ModelApplyState::Failed(error),
                    }
                    cx.notify();
                }
            }
            AgentEvent::ModelStatusChanged(status) => {
                self.set_model_status(status);
                cx.notify();
            }
            AgentEvent::Error(error) => {
                let message = error.to_string();
                self.fail_pending_model_operations(message.clone());
                self.finish_prompt(cx);
                window.push_notification(Notification::error(message), cx);
                cx.notify();
            }
        }
    }
}

/// Read the current draft when the event arrives, not when cancellation starts:
/// the user may have kept typing while pi was stopping.
fn restore_pending_prompts(draft: &str, prompts: &[String]) -> String {
    let mut restored = prompts.join("\n\n");
    if !draft.is_empty() {
        if !restored.is_empty() {
            restored.push_str("\n\n");
        }
        restored.push_str(draft);
    }
    restored
}
