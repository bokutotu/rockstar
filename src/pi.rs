use std::{
    collections::VecDeque,
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
};

use anyhow::{Context as _, anyhow, bail};
use async_channel::{RecvError, TryRecvError};
use futures_lite::future::{block_on, or};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::{
    self, AgentBackend, AgentCommand, AgentError, AgentEvent, ChatStart, ContextUsage, Message,
    ModelChoice, ModelStatus, OpenedChat, PromptRequest, ResumeTarget,
    rpc::{LineTransport, OPEN_TIMEOUT},
};

mod sessions;
use sessions::SessionEntries;
pub(crate) use sessions::list_sessions;

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PiOutgoingRecord {
    Prompt { id: String, message: String },
    ClearQueue { id: String },
    Abort { id: String },
    GetState { id: String },
    GetEntries { id: String },
    GetSessionStats { id: String },
    GetAvailableModels { id: String },
    SetModel {
        id: String,
        provider: String,
        #[serde(rename = "modelId")]
        model_id: String,
    },
    ExtensionUiResponse { id: String, cancelled: bool },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PiIncomingRecord {
    Response(PiResponse),
    AgentStart,
    AgentSettled {
        aborted: bool,
    },
    MessageStart {
        message: PiMessage,
    },
    MessageUpdate {
        #[serde(rename = "assistantMessageEvent")]
        event: AssistantMessageEvent,
    },
    MessageEnd {
        message: PiMessage,
    },
    ToolExecutionStart {
        #[serde(rename = "toolName")]
        tool_name: String,
        #[serde(default)]
        args: Value,
    },
    CompactionStart,
    CompactionEnd,
    ExtensionUiRequest(ExtensionUiRequest),
    ExtensionError {
        error: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum PiResponse {
    Prompt(CommandResponse<PromptResponseData>),
    ClearQueue(CommandResponse<QueuedMessages>),
    // Unlike prompt/clear_queue, a successful abort has no data payload.
    Abort(WireCommandResponse<Value>),
    GetState(CommandResponse<SessionState>),
    GetEntries(CommandResponse<SessionEntries>),
    // Optional status data must not break the chat if its payload is invalid.
    GetSessionStats(WireCommandResponse<serde_json::Value>),
    GetAvailableModels(CommandResponse<PiAvailableModels>),
    SetModel(CommandResponse<Value>),
    #[serde(other)]
    Other,
}

impl PiResponse {
    fn request_id(&self) -> Option<&str> {
        match self {
            Self::Prompt(response) => response.id.as_deref(),
            Self::ClearQueue(response) => response.id.as_deref(),
            Self::Abort(response) => response.id.as_deref(),
            Self::GetState(response) => response.id.as_deref(),
            Self::GetEntries(response) => response.id.as_deref(),
            Self::GetSessionStats(response) => response.id.as_deref(),
            Self::GetAvailableModels(response) => response.id.as_deref(),
            Self::SetModel(response) => response.id.as_deref(),
            Self::Other => None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionState {
    session_id: String,
    #[serde(default)]
    model: Option<PiModel>,
    #[serde(default)]
    thinking_level: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PiAvailableModels {
    models: Vec<PiModel>,
}

#[derive(Debug, Deserialize)]
struct PiModel {
    id: String,
    #[serde(default)]
    name: String,
    provider: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiSessionStats {
    context_usage: Option<PiContextUsage>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiContextUsage {
    tokens: Option<u64>,
    context_window: u64,
}

#[derive(Debug, Deserialize)]
#[serde(
    try_from = "WireCommandResponse<T>",
    bound(deserialize = "T: Deserialize<'de>")
)]
struct CommandResponse<T> {
    id: Option<String>,
    result: Result<T, String>,
}

#[derive(Debug, Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct WireCommandResponse<T> {
    id: Option<String>,
    success: bool,
    data: Option<T>,
    error: Option<String>,
}

impl<T> TryFrom<WireCommandResponse<T>> for CommandResponse<T> {
    type Error = &'static str;

    fn try_from(response: WireCommandResponse<T>) -> Result<Self, Self::Error> {
        let result = if response.success {
            Ok(response
                .data
                .ok_or("pi returned a successful response without data")?)
        } else {
            Err(response
                .error
                .ok_or("pi returned a failed response without an error")?)
        };
        Ok(Self {
            id: response.id,
            result,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueuedMessages {
    steering: Vec<String>,
    follow_up: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct PromptResponseData {
    disposition: PromptDisposition,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PromptDisposition {
    Handled,
    Started,
    Queued,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
enum PiMessage {
    User {
        content: MessageContent,
    },
    Assistant {
        content: Vec<ContentBlock>,
        #[serde(rename = "stopReason")]
        stop_reason: StopReason,
        #[serde(rename = "errorMessage")]
        error_message: Option<String>,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum MessageContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ContentBlock {
    Text {
        text: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
enum StopReason {
    Pending,
    Stop,
    Length,
    ToolUse,
    Error,
    Aborted,
    Deferred,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum AssistantMessageEvent {
    TextDelta {
        delta: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
enum ExtensionUiRequest {
    Select {
        id: String,
    },
    Confirm {
        id: String,
    },
    Input {
        id: String,
    },
    Editor {
        id: String,
    },
    Notify {
        message: String,
    },
    #[serde(other)]
    Other,
}

struct PiCodingAgent {
    transport: LineTransport<PiIncomingRecord>,
    next_request_id: u64,
    context_request_id: Option<String>,
    context_dirty: bool,
    queued: VecDeque<PromptRequest>,
    active: Option<ActiveRequest>,
    cancelling: Option<CancelState>,
    model_list_requests: Vec<(String, u64)>,
    model_set_requests: Vec<(String, u64, ModelChoice)>,
    model_status_requests: Vec<(String, u64, ModelChoice)>,
    effort: Option<String>,
}

struct Startup {
    messages: Vec<Message>,
    status: ModelStatus,
}

enum ActiveRequest {
    Prompt {
        id: String,
        accepted: bool,
        settled: bool,
        outcome: Option<AgentEvent>,
    },
}

enum CancelState {
    ClearingQueue {
        request_id: String,
        pending_prompts: Vec<String>,
    },
    Aborting {
        request_id: String,
    },
}

enum Incoming {
    Command(Result<AgentCommand, RecvError>),
    Record(Result<Result<PiIncomingRecord, AgentError>, RecvError>),
    ResultsClosed,
}

pub(crate) fn connect(
    cwd: &Path,
    mut command: Command,
    start: ChatStart,
) -> Result<OpenedChat, AgentError> {
    command
        .args(["--mode", "rpc"])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let expected_session = match start {
        ChatStart::New => None,
        ChatStart::Resume(ResumeTarget::Pi(path)) => {
            let path = cwd
                .join(path)
                .canonicalize()
                .context("The selected session is no longer available")?;
            let id = sessions::validate_session(&path, cwd)?;
            command.arg("--session").arg(path);
            Some(id)
        }
        ChatStart::Resume(_) => bail!("Selected session does not belong to pi"),
    };
    let transport = LineTransport::spawn(
        command,
        "Could not start pi. Make sure pi is installed and available on PATH.",
        "pi-stdout",
        "pi closed its output",
        |line| {
            serde_json::from_str::<PiIncomingRecord>(line)
                .context("pi returned an invalid JSONL record")
                .map(Some)
        },
    )?;
    let mut pi = PiCodingAgent {
        transport,
        next_request_id: 0,
        context_request_id: None,
        context_dirty: true,
        queued: VecDeque::new(),
        active: None,
        cancelling: None,
        model_list_requests: Vec::new(),
        model_set_requests: Vec::new(),
        model_status_requests: Vec::new(),
        effort: None,
    };

    let (agent, backend) = agent::channel();
    let (ready, initialized) = mpsc::channel();
    thread::Builder::new()
        .name("pi-rpc".into())
        .spawn(move || {
            let startup = match expected_session {
                Some(id) => block_on(pi.load_history(&id, &backend)),
                None => block_on(pi.load_initial_state(&backend)),
            };
            match startup {
                Ok(Startup { messages, status }) => {
                    pi.effort = status.effort.clone();
                    if ready.send(Ok(Startup { messages, status })).is_ok() {
                        pi.run(backend);
                    }
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            }
        })?;
    // Dropping `agent` on timeout cancels the handshake and its child process.
    let Startup { messages, status } = initialized
        .recv_timeout(OPEN_TIMEOUT)
        .context("Timed out or disconnected while opening the pi session")??;
    Ok(OpenedChat {
        agent,
        messages,
        status,
    })
}

fn model_status_from_state(state: &SessionState) -> ModelStatus {
    let model = state.model.as_ref().map(|model| {
        let name = if model.name.is_empty() {
            &model.id
        } else {
            &model.name
        };
        ModelChoice {
            id: format!("{}/{}", model.provider, model.id),
            label: format!("{} · {}", model.provider, name),
        }
    });
    ModelStatus {
        model,
        effort: state.thinking_level.clone(),
    }
}

impl PiCodingAgent {
    async fn load_initial_state(
        &mut self,
        backend: &AgentBackend,
    ) -> Result<Startup, AgentError> {
        let status = self.read_session_state(backend).await?;
        Ok(Startup {
            messages: Vec::new(),
            status,
        })
    }

    async fn read_session_state(
        &mut self,
        backend: &AgentBackend,
    ) -> Result<ModelStatus, AgentError> {
        let id = self.next_id();
        self.write_record(&PiOutgoingRecord::GetState { id: id.clone() })?;
        let PiResponse::GetState(response) = self.read_response(&id, backend).await? else {
            bail!("Unexpected pi response while opening the session");
        };
        let state = response.result.map_err(|error| anyhow!(error))?;
        Ok(model_status_from_state(&state))
    }

    async fn load_history(
        &mut self,
        expected_id: &str,
        backend: &AgentBackend,
    ) -> Result<Startup, AgentError> {
        let id = self.next_id();
        self.write_record(&PiOutgoingRecord::GetState { id: id.clone() })?;
        let PiResponse::GetState(response) = self.read_response(&id, backend).await? else {
            bail!("Unexpected pi response while opening the session");
        };
        let state = response.result.map_err(|error| anyhow!(error))?;
        if state.session_id != expected_id {
            bail!("pi opened a different session; the original chat has been kept");
        }
        let status = model_status_from_state(&state);
        let id = self.next_id();
        self.write_record(&PiOutgoingRecord::GetEntries { id: id.clone() })?;
        let PiResponse::GetEntries(response) = self.read_response(&id, backend).await? else {
            bail!("Unexpected pi response while loading session history");
        };
        let messages = response
            .result
            .map_err(|error| anyhow!(error))?
            .into_messages()?;
        Ok(Startup { messages, status })
    }

    async fn read_response(
        &mut self,
        id: &str,
        backend: &AgentBackend,
    ) -> Result<PiResponse, AgentError> {
        loop {
            let record = or(
                async {
                    self.transport
                        .incoming
                        .recv()
                        .await
                        .context("pi disconnected during startup")?
                },
                async {
                    backend.events.closed().await;
                    Err(anyhow!("Opening the chat was cancelled"))
                },
            )
            .await?;
            self.handle_extension(&record)?;
            // The history snapshot includes finalized startup messages. Do not
            // replay their events as well, or the restored chat would duplicate them.
            if let PiIncomingRecord::Response(response) = record
                && response.request_id() == Some(id)
            {
                return Ok(response);
            }
        }
    }

    fn run(mut self, backend: AgentBackend) {
        let result = block_on(self.process_requests(&backend));
        if let Err(error) = result {
            // Do not lose unsubmitted text when the connection fails mid-cancel.
            let pending = match self.cancelling.take() {
                Some(CancelState::ClearingQueue {
                    pending_prompts, ..
                }) => pending_prompts,
                _ => Vec::new(),
            };
            agent::fail_session(&backend, pending, &mut self.queued, error);
        }
    }

    async fn process_requests(&mut self, backend: &AgentBackend) -> Result<(), AgentError> {
        loop {
            if backend.events.is_closed() {
                return Ok(());
            }
            // Drain commands in FIFO order before starting another prompt. A
            // ready Cancel must not sit behind the next queued prompt's launch.
            let incoming = match backend.commands.try_recv() {
                Ok(command) => Incoming::Command(Ok(command)),
                Err(TryRecvError::Closed) => return Ok(()),
                Err(TryRecvError::Empty) => {
                    if self.active.is_none()
                        && self.cancelling.is_none()
                        && self.model_set_requests.is_empty()
                        && let Some(prompt) = self.queued.pop_front()
                    {
                        // Pi can spend minutes compacting before it echoes the user message.
                        let pending = AgentEvent::UserMessagePending(prompt.text.clone());
                        if backend.events.try_send(pending).is_err() {
                            return Ok(());
                        }
                        let (record, request) = self.prepare_prompt(prompt);
                        self.write_record(&record)?;
                        self.active = Some(request);
                    }
                    // Status requests never hold up prompts or cancellation.
                    self.request_context_usage()?;
                    or(
                        async {
                            backend.events.closed().await;
                            Incoming::ResultsClosed
                        },
                        or(
                            async { Incoming::Command(backend.commands.recv().await) },
                            async { Incoming::Record(self.transport.incoming.recv().await) },
                        ),
                    )
                    .await
                }
            };
            let record = match incoming {
                Incoming::Command(Ok(AgentCommand::Prompt(prompt))) => {
                    self.queued.push_back(prompt);
                    continue;
                }
                Incoming::Command(Ok(AgentCommand::ListModels { request_id })) => {
                    let id = self.next_id();
                    self.write_record(&PiOutgoingRecord::GetAvailableModels { id: id.clone() })?;
                    self.model_list_requests.push((id, request_id));
                    continue;
                }
                Incoming::Command(Ok(AgentCommand::SetModel { request_id, model })) => {
                    let Some((provider, model_id)) = model.id.split_once('/') else {
                        let _ = backend.events.try_send(AgentEvent::ModelChanged {
                            request_id,
                            result: Err(format!("Unsupported pi model id: {}", model.id)),
                        });
                        continue;
                    };
                    let id = self.next_id();
                    self.write_record(&PiOutgoingRecord::SetModel {
                        id: id.clone(),
                        provider: provider.to_owned(),
                        model_id: model_id.to_owned(),
                    })?;
                    self.model_set_requests.push((id, request_id, model));
                    continue;
                }
                Incoming::Command(Ok(AgentCommand::Cancel)) => {
                    if self.cancelling.is_none() {
                        let pending = self.queued.drain(..).map(|prompt| prompt.text).collect();
                        self.clear_queue_for_cancel(pending)?;
                    }
                    continue;
                }
                Incoming::Command(Err(_)) => return Ok(()),
                Incoming::Record(result) => result.context("pi disconnected")??,
                Incoming::ResultsClosed => return Ok(()),
            };
            self.handle_extension(&record)?;
            self.handle_cancellation(&record, backend)?;
            if matches!(
                record,
                PiIncomingRecord::MessageEnd { .. }
                    | PiIncomingRecord::AgentSettled { .. }
                    | PiIncomingRecord::CompactionEnd
            ) {
                self.context_dirty = true;
            }
            if let Some(event) = decode_event(&record)
                && backend.events.try_send(event).is_err()
            {
                return Ok(());
            }
            if let Some(event) = self.handle_model_response(&record)?
                && backend.events.try_send(event).is_err()
            {
                return Ok(());
            }
            if let Some(event) = self
                .active
                .as_mut()
                .and_then(|request| request.handle_record(&record))
            {
                self.active = None;
                // Also refresh after commands handled without an agent run.
                self.context_dirty = true;
                if backend.events.try_send(event).is_err() {
                    return Ok(());
                }
            }
            if let PiIncomingRecord::Response(PiResponse::GetSessionStats(response)) = record
                && response.id.is_some()
                && response.id == self.context_request_id
            {
                self.context_request_id = None;
                // A newer message or compaction invalidates the in-flight snapshot.
                // The next loop requests one fresh snapshot for all intervening changes.
                if self.context_dirty {
                    continue;
                }
                let usage = if response.success {
                    response
                        .data
                        .and_then(|data| serde_json::from_value(data).ok())
                        .and_then(decode_context_usage)
                } else {
                    None
                };
                if backend
                    .events
                    .try_send(AgentEvent::ContextUsageUpdated(usage))
                    .is_err()
                {
                    return Ok(());
                }
            }
        }
    }

    fn clear_queue_for_cancel(&mut self, pending_prompts: Vec<String>) -> Result<(), AgentError> {
        let id = self.next_id();
        // Retain the text before writing, so even a failed write can restore it.
        self.cancelling = Some(CancelState::ClearingQueue {
            request_id: id.clone(),
            pending_prompts,
        });
        self.write_record(&PiOutgoingRecord::ClearQueue { id })
    }

    fn handle_cancellation(
        &mut self,
        record: &PiIncomingRecord,
        backend: &AgentBackend,
    ) -> Result<(), AgentError> {
        // Input hooks/auth preflight can outlive an early successful abort.
        // Keep the cancellation barrier and abort again after acceptance (or
        // rejection), rather than allowing that late prompt to start unnoticed.
        if matches!(self.cancelling, Some(CancelState::Aborting { .. }))
            && let Some(ActiveRequest::Prompt {
                id,
                accepted: false,
                ..
            }) = &self.active
            && let PiIncomingRecord::Response(PiResponse::Prompt(response)) = record
            && response.id.as_deref() == Some(id.as_str())
        {
            self.clear_queue_for_cancel(Vec::new())?;
        }

        match (&self.cancelling, record) {
            (
                Some(CancelState::ClearingQueue { request_id, .. }),
                PiIncomingRecord::Response(PiResponse::ClearQueue(response)),
            ) if response.id.as_deref() == Some(request_id.as_str()) => {
                let Some(CancelState::ClearingQueue {
                    pending_prompts, ..
                }) = self.cancelling.take()
                else {
                    unreachable!()
                };
                let mut pending = match &response.result {
                    Ok(messages) => messages
                        .steering
                        .iter()
                        .chain(&messages.follow_up)
                        .cloned()
                        .collect::<Vec<_>>(),
                    Err(error) => {
                        // Still attempt to stop the active run if clearing failed.
                        let _ = backend.events.try_send(AgentEvent::Error(anyhow!(
                            "Could not clear pi's pending messages: {error}"
                        )));
                        Vec::new()
                    }
                };
                pending.extend(pending_prompts);
                agent::return_pending_prompts(backend, pending);
                let id = self.next_id();
                self.cancelling = Some(CancelState::Aborting {
                    request_id: id.clone(),
                });
                self.write_record(&PiOutgoingRecord::Abort { id })?;
            }
            (
                Some(CancelState::Aborting { request_id }),
                PiIncomingRecord::Response(PiResponse::Abort(response)),
            ) if response.id.as_deref() == Some(request_id.as_str()) => {
                if !response.success {
                    self.cancelling = None;
                    let error = response.error.as_deref().unwrap_or("Unknown pi error");
                    let _ = backend
                        .events
                        .try_send(AgentEvent::Error(anyhow!("Could not stop pi: {error}")));
                } else if !self
                    .active
                    .as_ref()
                    .is_some_and(ActiveRequest::awaiting_acceptance)
                {
                    // Abort acknowledges session idleness, not just receipt of
                    // the command. Only now may post-cancel submissions start.
                    self.cancelling = None;
                    if self.active.take().is_some() {
                        let _ = backend.events.try_send(AgentEvent::PromptCancelled);
                    }
                    self.context_dirty = true;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn handle_model_response(
        &mut self,
        record: &PiIncomingRecord,
    ) -> Result<Option<AgentEvent>, AgentError> {
        let PiIncomingRecord::Response(response) = record else {
            return Ok(None);
        };
        match response {
            PiResponse::GetAvailableModels(response) => {
                let Some(id) = response.id.as_deref() else {
                    return Ok(None);
                };
                let Some(index) = self
                    .model_list_requests
                    .iter()
                    .position(|(rpc_id, _)| rpc_id == id)
                else {
                    return Ok(None);
                };
                let (_, request_id) = self.model_list_requests.remove(index);
                let result = response
                    .result
                    .as_ref()
                    .map(|available| {
                        available
                            .models
                            .iter()
                            .map(|model| ModelChoice {
                                id: format!("{}/{}", model.provider, model.id),
                                label: format!(
                                    "{} · {}",
                                    model.provider,
                                    if model.name.is_empty() {
                                        &model.id
                                    } else {
                                        &model.name
                                    }
                                ),
                            })
                            .collect()
                    })
                    .map_err(|error| error.clone());
                Ok(Some(AgentEvent::ModelsListed { request_id, result }))
            }
            PiResponse::SetModel(response) => {
                let Some(id) = response.id.as_deref() else {
                    return Ok(None);
                };
                let Some(index) = self
                    .model_set_requests
                    .iter()
                    .position(|(rpc_id, _, _)| rpc_id == id)
                else {
                    return Ok(None);
                };
                let (_, request_id, model) = self.model_set_requests.remove(index);
                if let Err(error) = &response.result {
                    return Ok(Some(AgentEvent::ModelChanged {
                        request_id,
                        result: Err(error.clone()),
                    }));
                }
                let state_id = self.next_id();
                self.write_record(&PiOutgoingRecord::GetState {
                    id: state_id.clone(),
                })?;
                self.model_status_requests
                    .push((state_id, request_id, model));
                Ok(None)
            }
            PiResponse::GetState(response) => {
                let Some(id) = response.id.as_deref() else {
                    return Ok(None);
                };
                let Some(index) = self
                    .model_status_requests
                    .iter()
                    .position(|(rpc_id, _, _)| rpc_id == id)
                else {
                    return Ok(None);
                };
                let (_, request_id, model) = self.model_status_requests.remove(index);
                let result = match &response.result {
                    Ok(state) => {
                        let status = model_status_from_state(state);
                        self.effort = status.effort.clone();
                        Ok(status)
                    }
                    Err(_) => Ok(ModelStatus {
                        model: Some(model),
                        effort: self.effort.clone(),
                    }),
                };
                Ok(Some(AgentEvent::ModelChanged { request_id, result }))
            }
            _ => Ok(None),
        }
    }

    fn request_context_usage(&mut self) -> Result<(), AgentError> {
        if self.context_dirty && self.context_request_id.is_none() {
            let id = self.next_id();
            self.write_record(&PiOutgoingRecord::GetSessionStats { id: id.clone() })?;
            self.context_request_id = Some(id);
            self.context_dirty = false;
        }
        Ok(())
    }

    fn next_id(&mut self) -> String {
        self.next_request_id += 1;
        self.next_request_id.to_string()
    }

    fn prepare_prompt(&mut self, request: PromptRequest) -> (PiOutgoingRecord, ActiveRequest) {
        let id = self.next_id();
        (
            PiOutgoingRecord::Prompt {
                id: id.clone(),
                message: request.text,
            },
            ActiveRequest::Prompt {
                id,
                accepted: false,
                settled: false,
                outcome: None,
            },
        )
    }

    fn write_record(&mut self, record: &PiOutgoingRecord) -> Result<(), AgentError> {
        self.transport.write_json_line(record)
    }

    fn handle_extension(&mut self, record: &PiIncomingRecord) -> Result<(), AgentError> {
        match record {
            PiIncomingRecord::ExtensionUiRequest(
                ExtensionUiRequest::Select { id }
                | ExtensionUiRequest::Confirm { id }
                | ExtensionUiRequest::Input { id }
                | ExtensionUiRequest::Editor { id },
            ) => {
                self.write_record(&PiOutgoingRecord::ExtensionUiResponse {
                    id: id.clone(),
                    cancelled: true,
                })?;
                eprintln!(
                    "rockstar: cancelled an extension dialog; dialog UI is not available yet"
                );
            }
            PiIncomingRecord::ExtensionUiRequest(ExtensionUiRequest::Notify { message }) => {
                eprintln!("pi: {message}");
            }
            PiIncomingRecord::ExtensionError { error } => eprintln!("pi extension: {error}"),
            _ => {}
        }
        Ok(())
    }
}

impl ActiveRequest {
    fn awaiting_acceptance(&self) -> bool {
        matches!(
            self,
            Self::Prompt {
                accepted: false,
                ..
            }
        )
    }

    fn handle_record(&mut self, record: &PiIncomingRecord) -> Option<AgentEvent> {
        match self {
            Self::Prompt {
                id,
                accepted,
                settled,
                outcome,
            } => {
                match record {
                    PiIncomingRecord::Response(PiResponse::Prompt(response))
                        if response.id.as_deref() == Some(id.as_str()) =>
                    {
                        match &response.result {
                            Ok(PromptResponseData {
                                disposition: PromptDisposition::Handled,
                            }) => return Some(AgentEvent::PromptFinished),
                            Ok(PromptResponseData {
                                disposition: PromptDisposition::Started | PromptDisposition::Queued,
                            }) => *accepted = true,
                            Err(error) => {
                                return Some(AgentEvent::Error(anyhow!("{error}")));
                            }
                        }
                    }
                    PiIncomingRecord::AgentStart => *settled = false,
                    PiIncomingRecord::MessageEnd {
                        message:
                            PiMessage::Assistant {
                                stop_reason,
                                error_message,
                                ..
                            },
                    } => {
                        *outcome = match stop_reason {
                            StopReason::Error => Some(AgentEvent::Error(anyhow!(
                                "{}",
                                error_message
                                    .as_deref()
                                    .unwrap_or("pi could not complete the response")
                            ))),
                            StopReason::Aborted => Some(AgentEvent::PromptCancelled),
                            _ => None,
                        };
                    }
                    PiIncomingRecord::AgentSettled { aborted } => {
                        *settled = true;
                        if *aborted {
                            *outcome = Some(AgentEvent::PromptCancelled);
                        }
                    }
                    _ => {}
                }
                (*accepted && *settled)
                    .then(|| outcome.take().unwrap_or(AgentEvent::PromptFinished))
            }
        }
    }
}

fn decode_context_usage(stats: PiSessionStats) -> Option<ContextUsage> {
    let usage = stats.context_usage?;
    let used_tokens = usage.tokens?;
    (usage.context_window > 0).then_some(ContextUsage {
        used_tokens,
        limit_tokens: usage.context_window,
    })
}

fn decode_event(record: &PiIncomingRecord) -> Option<AgentEvent> {
    match record {
        PiIncomingRecord::MessageStart {
            message: PiMessage::Assistant { .. },
        } => Some(AgentEvent::AssistantStarted),
        PiIncomingRecord::MessageUpdate {
            event: AssistantMessageEvent::TextDelta { delta },
        } => (!delta.is_empty()).then(|| AgentEvent::AssistantTextDelta(delta.clone())),
        PiIncomingRecord::MessageEnd {
            message: PiMessage::User { content },
        } => {
            let text = content.text();
            (!text.is_empty()).then_some(AgentEvent::UserMessage(text))
        }
        PiIncomingRecord::MessageEnd {
            message: PiMessage::Assistant { content, .. },
        } => Some(AgentEvent::AssistantFinished(message_text(content))),
        PiIncomingRecord::ToolExecutionStart { tool_name, args } => {
            Some(AgentEvent::ToolActivity(tool_activity(tool_name, args)))
        }
        PiIncomingRecord::CompactionStart => Some(AgentEvent::CompactionStarted),
        PiIncomingRecord::CompactionEnd => Some(AgentEvent::CompactionEnded),
        _ => None,
    }
}

/// Show the operation's target, never file contents, edits, or tool output.
fn tool_activity(name: &str, args: &Value) -> String {
    let detail = match name {
        "read" | "edit" | "write" => args.get("path"),
        "bash" => args.get("command"),
        _ => None,
    }
    .and_then(Value::as_str)
    .map(str::trim)
    .filter(|detail| !detail.is_empty());
    let text = match detail {
        Some(detail) => format!("{name} {detail}"),
        None => name.to_owned(),
    };
    agent::sanitize_activity(&text)
}

impl MessageContent {
    fn text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Blocks(blocks) => message_text(blocks),
        }
    }
}

impl PiMessage {
    fn display_message(&self) -> Option<Message> {
        match self {
            Self::User { content } => {
                let text = content.text();
                (!text.is_empty()).then_some(Message::User(text))
            }
            Self::Assistant { content, .. } => {
                let text = message_text(content);
                (!text.is_empty()).then_some(Message::Assistant(text))
            }
            Self::Other => None,
        }
    }
}

fn message_text(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            ContentBlock::Other => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::unix::fs::PermissionsExt as _,
        path::Path,
        time::{Duration, Instant},
    };

    use super::*;
    use crate::{
        agent::{ModelChoice, PromptRequest},
        test_support::TempWorkspace,
    };

    const FAKE_PI: &str = r#"#!/bin/sh
dir=$(dirname "$0")
provider=prov-a
model_id=model-a
model_name='Model A'
effort=off
while IFS= read -r request; do
  id=$(printf '%s\n' "$request" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$request" in
    *'"type":"get_state"'*)
      printf '%s\n' '{"type":"response","command":"get_state","id":"'"$id"'","success":true,"data":{"sessionId":"session-1","model":{"id":"'"$model_id"'","name":"'"$model_name"'","provider":"'"$provider"'"},"thinkingLevel":"'"$effort"'"}}'
      ;;
    *'"type":"get_available_models"'*)
      printf '%s\n' '{"type":"response","command":"get_available_models","id":"'"$id"'","success":true,"data":{"models":[{"id":"model-a","name":"Model A","provider":"prov-a"},{"id":"model-b","name":"Model B","provider":"prov-b"}]}}'
      ;;
    *'"type":"set_model"'*)
      printf '%s' "$request" > "$dir/set_model.json"
      provider=$(printf '%s\n' "$request" | sed -n 's/.*"provider":"\([^"]*\)".*/\1/p')
      model_id=$(printf '%s\n' "$request" | sed -n 's/.*"modelId":"\([^"]*\)".*/\1/p')
      case "$model_id" in
        model-b) model_name='Model B'; effort=high ;;
        *) model_name='Model A'; effort=off ;;
      esac
      printf '%s\n' '{"type":"response","command":"set_model","id":"'"$id"'","success":true,"data":{}}'
      ;;
    *'"type":"prompt"'*)
      printf '%s' "$request" > "$dir/prompt.json"
      ;;
  esac
done
"#;

    fn fake_pi(ws: &TempWorkspace) -> std::path::PathBuf {
        let executable = ws.write("pi", FAKE_PI);
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        executable
    }

    fn next_event(events: &async_channel::Receiver<AgentEvent>) -> AgentEvent {
        let events = events.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(events.recv_blocking());
        });
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("timed out waiting for pi event")
            .expect("pi event channel closed")
    }

    fn wait_for_file(path: &Path) -> String {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(contents) = fs::read_to_string(path)
                && !contents.is_empty()
            {
                return contents;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {}", path.display());
            std::thread::yield_now();
        }
    }

    #[test]
    fn model_commands_map_to_pi_rpc() {
        let ws = TempWorkspace::new("pi-models");
        let executable = fake_pi(&ws);
        let OpenedChat { mut agent, .. } =
            connect(&ws.dir, Command::new(executable), ChatStart::New).unwrap();
        let commands = agent.command_sender();
        let events = agent.take_results().unwrap();

        commands
            .try_send(AgentCommand::ListModels { request_id: 7 })
            .unwrap();
        let AgentEvent::ModelsListed { request_id, result } = next_event(&events) else {
            panic!("expected ModelsListed");
        };
        assert_eq!(request_id, 7);
        let models = result.unwrap();
        assert_eq!(
            models,
            vec![
                ModelChoice {
                    id: "prov-a/model-a".into(),
                    label: "prov-a · Model A".into(),
                },
                ModelChoice {
                    id: "prov-b/model-b".into(),
                    label: "prov-b · Model B".into(),
                },
            ]
        );

        let chosen = models[1].clone();
        commands
            .try_send(AgentCommand::SetModel {
                request_id: 8,
                model: chosen.clone(),
            })
            .unwrap();
        let AgentEvent::ModelChanged { request_id, result } = next_event(&events) else {
            panic!("expected ModelChanged");
        };
        assert_eq!(request_id, 8);
        assert_eq!(
            result.unwrap(),
            ModelStatus {
                model: Some(chosen),
                effort: Some("high".into()),
            }
        );

        let recorded: Value =
            serde_json::from_str(&wait_for_file(&ws.dir.join("set_model.json"))).unwrap();
        assert_eq!(recorded["type"], "set_model");
        assert_eq!(recorded["provider"], "prov-b");
        assert_eq!(recorded["modelId"], "model-b");
    }

    #[test]
    fn default_pi_session_does_not_send_a_model() {
        let ws = TempWorkspace::new("pi-model-default");
        let executable = fake_pi(&ws);
        let OpenedChat { agent, .. } =
            connect(&ws.dir, Command::new(executable), ChatStart::New).unwrap();
        agent
            .command_sender()
            .try_send(AgentCommand::Prompt(PromptRequest {
                text: "hello".into(),
            }))
            .unwrap();
        let prompt: Value =
            serde_json::from_str(&wait_for_file(&ws.dir.join("prompt.json"))).unwrap();
        assert_eq!(prompt["message"], "hello");
        assert!(!ws.dir.join("set_model.json").exists());
    }
}
