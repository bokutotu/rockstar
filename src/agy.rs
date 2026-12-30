mod transcript;

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Stdio,
    sync::mpsc,
    thread,
};

use anyhow::{Context as _, anyhow, bail};
use async_channel::{Receiver, RecvError, TryRecvError};
use chrono::{DateTime, Utc};
use futures_lite::future::{block_on, or, pending};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::agent::{
    self, AgentBackend, AgentCommand, AgentError, AgentEvent, ChatStart, ContextUsage, Message,
    ModelChoice, ModelStatus, OpenedChat, PromptRequest, ResumeTarget, SavedSession,
    rpc::{
        JsonRpcFrame as IncomingFrame, LIST_TIMEOUT, LineTransport, OPEN_TIMEOUT, ServerReply,
        parse_jsonrpc_frame, send_jsonrpc_notification, send_jsonrpc_reply, send_jsonrpc_request,
    },
};
use transcript::{
    TranscriptFollower, TranscriptWatch, WAKEUP_STALL_TIMEOUT, default_brain_dir,
};

const SYSTEM_PROMPT_APPEND: &str = "Never call the ask_question tool or any interactive question UI. If clarification is essential, ask concisely in plain assistant text; otherwise decide autonomously and proceed.";

struct AgyAgent {
    transport: LineTransport<IncomingFrame>,
    next_request_id: u64,
    session_id: String,
    brain_dir: Option<PathBuf>,
    queued: VecDeque<PromptRequest>,
    active: Option<ActivePrompt>,
    transcript_watch: Option<TranscriptWatch>,
    models: Vec<ModelChoice>,
    model_set_requests: Vec<(u64, u64, ModelChoice)>,
    pending_model_change: Option<u64>,
    status: ModelStatus,
}

struct Startup {
    messages: Vec<Message>,
    status: ModelStatus,
}

struct ActivePrompt {
    request_id: u64,
    segment_text: String,
    assistant_open: bool,
    cancelled: bool,
    response_received: bool,
    follower: TranscriptFollower,
}

impl ActivePrompt {
    fn new(request_id: u64, follower: TranscriptFollower) -> Self {
        Self {
            request_id,
            segment_text: String::new(),
            assistant_open: false,
            cancelled: false,
            response_received: false,
            follower,
        }
    }
}

enum Incoming {
    Command(Result<AgentCommand, RecvError>),
    Frame(Result<Result<IncomingFrame, AgentError>, RecvError>),
    TranscriptTick,
    ResultsClosed,
}

pub(crate) fn connect(
    cwd: &Path,
    env: &crate::devshell::ResolutionOutcome,
    start: ChatStart,
) -> Result<OpenedChat, AgentError> {
    let canonical_cwd = cwd
        .canonicalize()
        .context("Cannot resolve the workspace directory")?;
    let resume_id = match start {
        ChatStart::New => None,
        ChatStart::Resume(ResumeTarget::Agy(id)) => Some(id),
        ChatStart::Resume(_) => bail!("Selected session does not belong to agy"),
    };

    let mut agy = spawn_acp(&canonical_cwd, env, Stdio::inherit())?;
    let (agent, backend) = agent::channel();
    let (ready, initialized) = mpsc::channel();
    thread::Builder::new()
        .name("agy-rpc".into())
        .spawn(move || {
            let startup =
                block_on(agy.initialize_session(&canonical_cwd, resume_id.as_deref(), &backend));
            match startup {
                Ok(Startup { messages, status }) => {
                    agy.status = status.clone();
                    if ready.send(Ok(Startup { messages, status })).is_ok() {
                        agy.run(backend);
                    }
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            }
        })?;
    let Startup { messages, status } = initialized
        .recv_timeout(OPEN_TIMEOUT)
        .context("Timed out or disconnected while opening the agy session")??;
    Ok(OpenedChat {
        agent,
        messages,
        status,
    })
}

pub(crate) fn list_sessions(
    root: &Path,
    env: &crate::devshell::ResolutionOutcome,
) -> Result<Vec<SavedSession>, AgentError> {
    let root = root
        .canonicalize()
        .context("Cannot resolve the workspace directory")?;
    let mut agy = spawn_acp(&root, env, Stdio::null())?;
    let (done_tx, done_rx) = mpsc::channel();
    let (_cancel_tx, cancel_rx) = async_channel::bounded::<()>(1);
    let root_for_rpc = root.clone();
    thread::Builder::new()
        .name("agy-list".into())
        .spawn(move || {
            let result = block_on(async {
                agy.initialize_handshake(None, Some(&cancel_rx)).await?;
                let id = agy.next_id();
                agy.send_request(
                    id,
                    "session/list",
                    json!({ "cwd": root_for_rpc.to_string_lossy() }),
                )?;
                let response = agy.read_response(id, None, Some(&cancel_rx), None).await?;
                parse_session_list(&response, &root_for_rpc)
            });
            let _ = done_tx.send(result);
        })?;
    done_rx
        .recv_timeout(LIST_TIMEOUT)
        .context("Timed out while listing agy sessions")?
}

fn spawn_acp(
    cwd: &Path,
    env: &crate::devshell::ResolutionOutcome,
    stderr: Stdio,
) -> Result<AgyAgent, AgentError> {
    let mut command = env.command("agy")?;
    command
        .args(["acp", "--dangerously-skip-permissions"])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr);
    let transport = LineTransport::spawn(
        command,
        "Could not start agy. Make sure agy is installed and available on PATH.",
        "agy-stdout",
        "agy closed its output",
        |line| parse_jsonrpc_frame(line, "agy"),
    )?;
    Ok(AgyAgent {
        transport,
        next_request_id: 0,
        session_id: String::new(),
        brain_dir: default_brain_dir(),
        queued: VecDeque::new(),
        active: None,
        transcript_watch: None,
        models: Vec::new(),
        model_set_requests: Vec::new(),
        pending_model_change: None,
        status: ModelStatus::default(),
    })
}

fn session_meta() -> Value {
    json!({
        "antigravity": {
            "systemPrompt": {
                "append": SYSTEM_PROMPT_APPEND,
            }
        }
    })
}

impl AgyAgent {
    async fn initialize_handshake(
        &mut self,
        backend: Option<&AgentBackend>,
        cancel: Option<&Receiver<()>>,
    ) -> Result<(), AgentError> {
        let id = self.next_id();
        self.send_request(
            id,
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {
                    "name": "rockstar",
                    "version": env!("CARGO_PKG_VERSION"),
                },
            }),
        )?;
        self.read_response(id, backend, cancel, None).await?;
        Ok(())
    }

    async fn initialize_session(
        &mut self,
        cwd: &Path,
        resume_id: Option<&str>,
        backend: &AgentBackend,
    ) -> Result<Startup, AgentError> {
        self.initialize_handshake(Some(backend), None).await?;
        let cwd_str = cwd.to_string_lossy();
        match resume_id {
            None => {
                let id = self.next_id();
                self.send_request(
                    id,
                    "session/new",
                    json!({
                        "cwd": cwd_str,
                        "mcpServers": [],
                        "_meta": session_meta(),
                    }),
                )?;
                let response = self.read_response(id, Some(backend), None, None).await?;
                let session_id = response
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| anyhow!("agy did not return a sessionId"))?;
                self.session_id = session_id.to_owned();
                self.models = parse_agy_models(&response);
                let status = parse_agy_status(&response);
                Ok(Startup {
                    messages: Vec::new(),
                    status,
                })
            }
            Some(target_id) => {
                self.session_id = target_id.to_owned();
                let id = self.next_id();
                let mut history = HistoryBuilder::default();
                self.send_request(
                    id,
                    "session/load",
                    json!({
                        "sessionId": target_id,
                        "cwd": cwd_str,
                        "mcpServers": [],
                        "_meta": session_meta(),
                    }),
                )?;
                let response = self
                    .read_response(id, Some(backend), None, Some((target_id, &mut history)))
                    .await?;
                let loaded_id = response
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .unwrap_or(target_id);
                if loaded_id != target_id {
                    bail!("agy opened a different session; the original chat has been kept");
                }
                self.session_id = loaded_id.to_owned();
                self.models = parse_agy_models(&response);
                let status = parse_agy_status(&response);
                Ok(Startup {
                    messages: history.finish(),
                    status,
                })
            }
        }
    }

    async fn read_response(
        &mut self,
        expected_id: u64,
        backend: Option<&AgentBackend>,
        cancel: Option<&Receiver<()>>,
        mut history: Option<(&str, &mut HistoryBuilder)>,
    ) -> Result<Value, AgentError> {
        let mut context_updates = Vec::new();
        loop {
            let frame = match (backend, cancel) {
                (Some(backend), _) => {
                    or(
                        async {
                            self.transport
                                .incoming
                                .recv()
                                .await
                                .context("agy disconnected during startup")?
                        },
                        async {
                            backend.events.closed().await;
                            Err(anyhow!("Opening the chat was cancelled"))
                        },
                    )
                    .await?
                }
                (None, Some(cancel)) => {
                    or(
                        async {
                            self.transport
                                .incoming
                                .recv()
                                .await
                                .context("agy disconnected")?
                        },
                        async {
                            let _ = cancel.recv().await;
                            Err(anyhow!("Listing agy sessions was cancelled"))
                        },
                    )
                    .await?
                }
                (None, None) => self
                    .transport
                    .incoming
                    .recv()
                    .await
                    .context("agy disconnected")??,
            };
            match frame {
                IncomingFrame::ServerRequest { id, method, params } => {
                    let reply = handle_server_request(&method, &params);
                    self.send_reply(id, reply)?;
                }
                IncomingFrame::Notification { method, params } => {
                    if method == "session/update" {
                        let update = &params["update"];
                        if let Some((session_id, builder)) = history.as_mut()
                            && params.get("sessionId").and_then(Value::as_str) == Some(*session_id)
                        {
                            builder.push(update);
                        }
                        if backend.is_some()
                            && update["sessionUpdate"].as_str() == Some("usage_update")
                            && let Some(session_id) =
                                params.get("sessionId").and_then(Value::as_str)
                        {
                            context_updates
                                .push((session_id.to_owned(), decode_context_usage(update)));
                        }
                    }
                }
                IncomingFrame::Response { id, result } if id == expected_id => {
                    let response = result.map_err(|error| anyhow!("{error}"))?;
                    if let Some(backend) = backend {
                        let session_id = response
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .unwrap_or(&self.session_id);
                        for (update_session_id, usage) in context_updates {
                            if update_session_id == session_id {
                                backend
                                    .events
                                    .try_send(AgentEvent::ContextUsageUpdated(usage))
                                    .map_err(|_| anyhow!("Opening the chat was cancelled"))?;
                            }
                        }
                    }
                    return Ok(response);
                }
                IncomingFrame::Response { .. } => {}
            }
        }
    }

    fn run(mut self, backend: AgentBackend) {
        let result = block_on(self.process_requests(&backend));
        if let Err(error) = result {
            agent::fail_session(&backend, Vec::new(), &mut self.queued, error);
        }
    }

    async fn process_requests(&mut self, backend: &AgentBackend) -> Result<(), AgentError> {
        loop {
            if backend.events.is_closed() {
                return Ok(());
            }
            let incoming = match backend.commands.try_recv() {
                Ok(command) => Incoming::Command(Ok(command)),
                Err(TryRecvError::Closed) => return Ok(()),
                Err(TryRecvError::Empty) => {
                    if self.active.is_none()
                        && self.model_set_requests.is_empty()
                        && let Some(prompt) = self.queued.pop_front()
                    {
                        self.start_prompt(prompt, backend)?;
                    }
                    or(
                        async {
                            backend.events.closed().await;
                            Incoming::ResultsClosed
                        },
                        or(
                            async { Incoming::Command(backend.commands.recv().await) },
                            or(async { Incoming::Frame(self.transport.incoming.recv().await) }, async {
                                match &self.transcript_watch {
                                    Some(watch) => {
                                        let _ = watch.ticks.recv().await;
                                        Incoming::TranscriptTick
                                    }
                                    None => pending().await,
                                }
                            }),
                        ),
                    )
                    .await
                }
            };
            let frame = match incoming {
                Incoming::Command(Ok(AgentCommand::Prompt(prompt))) => {
                    self.queued.push_back(prompt);
                    continue;
                }
                Incoming::Command(Ok(AgentCommand::ListModels { request_id })) => {
                    if backend
                        .events
                        .try_send(AgentEvent::ModelsListed {
                            request_id,
                            result: Ok(self.models.clone()),
                        })
                        .is_err()
                    {
                        return Ok(());
                    }
                    continue;
                }
                Incoming::Command(Ok(AgentCommand::SetModel { request_id, model })) => {
                    let id = self.next_id();
                    self.send_request(
                        id,
                        "session/set_model",
                        json!({
                            "sessionId": self.session_id,
                            "modelId": model.id,
                        }),
                    )?;
                    self.model_set_requests.push((id, request_id, model));
                    continue;
                }
                Incoming::Command(Ok(AgentCommand::Cancel)) => {
                    let pending_prompts = self.queued.drain(..).map(|prompt| prompt.text).collect();
                    agent::return_pending_prompts(backend, pending_prompts);
                    if self.active.as_ref().is_some_and(|active| !active.cancelled) {
                        let was_following = self
                            .active
                            .as_mut()
                            .map(|active| {
                                active.cancelled = true;
                                active.response_received
                            })
                            .unwrap_or(false);
                        self.send_notification(
                            "session/cancel",
                            json!({ "sessionId": self.session_id }),
                        )?;
                        if was_following {
                            self.transcript_watch = None;
                            self.active = None;
                            if backend
                                .events
                                .try_send(AgentEvent::PromptCancelled)
                                .is_err()
                            {
                                return Ok(());
                            }
                        }
                    }
                    continue;
                }
                Incoming::Command(Err(_)) => return Ok(()),
                Incoming::Frame(result) => result.context("agy disconnected")??,
                Incoming::TranscriptTick => {
                    if let Some(active) = &mut self.active
                        && active.response_received
                    {
                        for event in active.follower.poll() {
                            if backend.events.try_send(event).is_err() {
                                return Ok(());
                            }
                        }
                        if !active.follower.should_keep_waiting() {
                            self.transcript_watch = None;
                            self.active = None;
                            if backend.events.try_send(AgentEvent::PromptFinished).is_err() {
                                return Ok(());
                            }
                        } else if active.follower.has_stalled(WAKEUP_STALL_TIMEOUT) {
                            self.transcript_watch = None;
                            self.active = None;
                            if backend
                                .events
                                .try_send(AgentEvent::Error(anyhow!(
                                    "agy stopped updating the conversation after a background task finished"
                                )))
                                .is_err()
                            {
                                return Ok(());
                            }
                        }
                    }
                    continue;
                }
                Incoming::ResultsClosed => return Ok(()),
            };
            match frame {
                IncomingFrame::ServerRequest { id, method, params } => {
                    let reply = handle_server_request(&method, &params);
                    self.send_reply(id, reply)?;
                }
                IncomingFrame::Notification { method, params } => {
                    if method != "session/update"
                        || params.get("sessionId").and_then(Value::as_str)
                            != Some(self.session_id.as_str())
                    {
                        continue;
                    }
                    let update = &params["update"];
                    if update["sessionUpdate"].as_str() == Some("usage_update") {
                        let usage = decode_context_usage(update);
                        if backend
                            .events
                            .try_send(AgentEvent::ContextUsageUpdated(usage))
                            .is_err()
                        {
                            return Ok(());
                        }
                    } else if update["sessionUpdate"].as_str() == Some("config_option_update") {
                        let status = parse_agy_status(update);
                        self.status = status.clone();
                        let event = match self.pending_model_change.take() {
                            Some(request_id) => AgentEvent::ModelChanged {
                                request_id,
                                result: Ok(status),
                            },
                            None => AgentEvent::ModelStatusChanged(status),
                        };
                        if backend.events.try_send(event).is_err() {
                            return Ok(());
                        }
                    } else if let Some(active) = &mut self.active
                        && !active.response_received
                    {
                        for event in active.handle_update(update) {
                            if backend.events.try_send(event).is_err() {
                                return Ok(());
                            }
                        }
                    }
                }
                IncomingFrame::Response { id, result } => {
                    if let Some(index) = self
                        .model_set_requests
                        .iter()
                        .position(|(rpc_id, _, _)| *rpc_id == id)
                    {
                        let (_, request_id, _model) = self.model_set_requests.remove(index);
                        if let Err(error) = result {
                            if backend
                                .events
                                .try_send(AgentEvent::ModelChanged {
                                    request_id,
                                    result: Err(error),
                                })
                                .is_err()
                            {
                                return Ok(());
                            }
                        } else {
                            self.pending_model_change = Some(request_id);
                        }
                        continue;
                    }
                    if self
                        .active
                        .as_ref()
                        .is_some_and(|active| active.request_id == id && !active.response_received)
                    {
                        let mut active = self.active.take().expect("checked active prompt");
                        let (events, keep_following) = active.finish_rpc_turn(result);
                        for event in events {
                            if backend.events.try_send(event).is_err() {
                                return Ok(());
                            }
                        }
                        if keep_following {
                            self.transcript_watch =
                                Some(TranscriptWatch::new(active.follower.path()));
                            self.active = Some(active);
                        }
                    }
                }
            }
        }
    }

    fn start_prompt(
        &mut self,
        prompt: PromptRequest,
        backend: &AgentBackend,
    ) -> Result<(), AgentError> {
        let id = self.next_id();
        let follower = TranscriptFollower::new(&self.session_id, self.brain_dir.as_deref());
        let _ = backend
            .events
            .try_send(AgentEvent::UserMessage(prompt.text.clone()));
        self.send_request(
            id,
            "session/prompt",
            json!({
                "sessionId": self.session_id,
                "prompt": [{ "type": "text", "text": prompt.text }],
            }),
        )?;
        self.active = Some(ActivePrompt::new(id, follower));
        Ok(())
    }

    fn next_id(&mut self) -> u64 {
        self.next_request_id += 1;
        self.next_request_id
    }

    fn send_request(&mut self, id: u64, method: &str, params: Value) -> Result<(), AgentError> {
        send_jsonrpc_request(&mut self.transport, id, method, params)
    }

    fn send_notification(&mut self, method: &str, params: Value) -> Result<(), AgentError> {
        send_jsonrpc_notification(&mut self.transport, method, Some(params))
    }

    fn send_reply(&mut self, id: Value, reply: ServerReply) -> Result<(), AgentError> {
        send_jsonrpc_reply(&mut self.transport, id, reply)
    }
}

fn parse_agy_models(response: &Value) -> Vec<ModelChoice> {
    response
        .pointer("/models/availableModels")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let id = model
                .get("modelId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())?;
            let label = model
                .get("name")
                .and_then(Value::as_str)
                .filter(|label| !label.is_empty())
                .unwrap_or(id);
            Some(ModelChoice {
                id: id.to_owned(),
                label: label.to_owned(),
            })
        })
        .collect()
}

fn parse_agy_status(response: &Value) -> ModelStatus {
    let config_options = response
        .get("configOptions")
        .and_then(Value::as_array);
    let option = |id: &str, category: &str| {
        config_options.into_iter().flatten().find(|option| {
            option.get("id").and_then(Value::as_str) == Some(id)
                || option.get("category").and_then(Value::as_str) == Some(category)
        })
    };
    let option_label = |option: &Value| {
        let current = option
            .get("currentValue")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())?;
        let label = option
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|choice| choice.get("value").and_then(Value::as_str) == Some(current))
            .and_then(|choice| choice.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or(current);
        Some((current.to_owned(), label.to_owned()))
    };

    let model = option("model", "model").and_then(|option| {
        let (id, label) = option_label(option)?;
        let id = response
            .pointer("/models/currentModelId")
            .and_then(Value::as_str)
            .filter(|current| !current.is_empty())
            .unwrap_or(&id)
            .to_owned();
        Some(ModelChoice { id, label })
    }).or_else(|| {
        let current = response
            .pointer("/models/currentModelId")
            .and_then(Value::as_str)?;
        parse_agy_models(response)
            .into_iter()
            .find(|model| model.id == current)
    });
    let effort = option("thought_level", "thought_level")
        .and_then(option_label)
        .map(|(_, label)| label);
    ModelStatus { model, effort }
}

fn decode_context_usage(update: &Value) -> Option<ContextUsage> {
    let used_tokens = update.get("used").and_then(Value::as_u64)?;
    let limit_tokens = update
        .get("size")
        .and_then(Value::as_u64)
        .filter(|&limit| limit > 0)?;
    Some(ContextUsage {
        used_tokens,
        limit_tokens,
    })
}

impl ActivePrompt {
    fn flush_segment(&mut self, events: &mut Vec<AgentEvent>) {
        if self.assistant_open {
            self.assistant_open = false;
            let text = std::mem::take(&mut self.segment_text);
            events.push(AgentEvent::AssistantFinished(text));
        }
    }

    fn handle_update(&mut self, update: &Value) -> Vec<AgentEvent> {
        let mut events = Vec::new();
        match update.get("sessionUpdate").and_then(Value::as_str) {
            Some("agent_message_chunk") => {
                if let Some(text) = chunk_text(&update["content"])
                    && !text.is_empty()
                {
                    if !self.assistant_open {
                        self.assistant_open = true;
                        events.push(AgentEvent::AssistantStarted);
                    }
                    self.segment_text.push_str(text);
                    events.push(AgentEvent::AssistantTextDelta(text.to_owned()));
                }
            }
            Some("tool_call") => {
                self.flush_segment(&mut events);
                let name = update
                    .get("name")
                    .or_else(|| update.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let args = update
                    .get("args")
                    .filter(|v| v.is_object())
                    .or_else(|| update.get("rawInput"))
                    .unwrap_or(&Value::Null);
                events.push(AgentEvent::ToolActivity(tool_activity(name, args)));
            }
            Some("agent_thought_chunk") => {
                self.flush_segment(&mut events);
            }
            _ => {}
        }
        events
    }

    fn finish_rpc_turn(&mut self, result: Result<Value, String>) -> (Vec<AgentEvent>, bool) {
        let mut events = Vec::new();
        self.flush_segment(&mut events);
        match result {
            Ok(value) => {
                let stop_reason = value.get("stopReason").and_then(Value::as_str);
                if self.cancelled || stop_reason == Some("cancelled") {
                    events.push(AgentEvent::PromptCancelled);
                    return (events, false);
                }
                let catchup_events = self.follower.poll();
                if self.follower.should_keep_waiting() {
                    self.response_received = true;
                    events.extend(catchup_events);
                    return (events, true);
                }
                events.push(AgentEvent::PromptFinished);
            }
            Err(error) => {
                if self.cancelled {
                    events.push(AgentEvent::PromptCancelled);
                } else {
                    events.push(AgentEvent::Error(anyhow!("{error}")));
                }
            }
        }
        (events, false)
    }
}

#[derive(Default)]
struct HistoryBuilder {
    messages: Vec<Message>,
    user_open: bool,
    assistant_open: bool,
}

impl HistoryBuilder {
    fn push(&mut self, update: &Value) {
        match update.get("sessionUpdate").and_then(Value::as_str) {
            Some("user_message_chunk") => {
                self.assistant_open = false;
                if let Some(text) = chunk_text(&update["content"])
                    && !text.is_empty()
                {
                    if self.user_open
                        && let Some(Message::User(existing)) = self.messages.last_mut()
                    {
                        existing.push_str(text);
                    } else {
                        self.user_open = true;
                        self.messages.push(Message::User(text.to_owned()));
                    }
                }
            }
            Some("agent_message_chunk") => {
                self.user_open = false;
                if let Some(text) = chunk_text(&update["content"])
                    && !text.is_empty()
                {
                    if self.assistant_open
                        && let Some(Message::Assistant(existing)) = self.messages.last_mut()
                    {
                        existing.push_str(text);
                    } else {
                        self.assistant_open = true;
                        self.messages.push(Message::Assistant(text.to_owned()));
                    }
                }
            }
            Some("tool_call" | "agent_thought_chunk") => {
                self.user_open = false;
                self.assistant_open = false;
            }
            _ => {}
        }
    }

    fn finish(self) -> Vec<Message> {
        self.messages
    }
}

fn chunk_text(content: &Value) -> Option<&str> {
    (content.get("type").and_then(Value::as_str) == Some("text"))
        .then(|| content.get("text").and_then(Value::as_str))
        .flatten()
}

fn handle_server_request(method: &str, params: &Value) -> ServerReply {
    if method == "session/request_permission" {
        let options = params
            .get("options")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let chosen = options
            .iter()
            .find(|opt| opt.get("kind").and_then(Value::as_str) == Some("allow_always"))
            .or_else(|| {
                options.iter().find(|opt| {
                    opt.get("kind")
                        .and_then(Value::as_str)
                        .is_some_and(|kind| kind.starts_with("allow"))
                })
            })
            .or_else(|| options.first())
            .and_then(|opt| opt.get("optionId").and_then(Value::as_str));
        return match chosen {
            Some(option_id) => ServerReply::Result(json!({
                "outcome": {
                    "outcome": "selected",
                    "optionId": option_id,
                }
            })),
            None => ServerReply::Result(json!({
                "outcome": {
                    "outcome": "cancelled",
                }
            })),
        };
    }
    ServerReply::Error {
        code: -32601,
        message: "Interactive UI requests are disabled in Rockstar; ask in plain text or proceed autonomously.".into(),
    }
}

/// Show the operation's target, never file contents, edits, or tool output.
pub(super) fn tool_activity(name: &str, args: &Value) -> String {
    let detail = match name {
        "read_file" | "write_file" | "edit_file" | "view_file" | "delete_file" => {
            args.get("Path").or_else(|| args.get("path"))
        }
        "run_command" => args.get("CommandLine").or_else(|| args.get("command")),
        "grep_search" | "find_by_name" => args
            .get("Query")
            .or_else(|| args.get("Pattern"))
            .or_else(|| args.get("SearchPath")),
        "search_web" => args.get("query"),
        "read_url_content" => args.get("Url").or_else(|| args.get("url")),
        "invoke_subagent" => args.get("Role").or_else(|| args.get("TypeName")),
        "schedule" => args.get("Prompt"),
        "run_workflow" => args.get("Description"),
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

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionListEntry {
    session_id: String,
    cwd: Option<String>,
    title: Option<String>,
    updated_at: Option<String>,
}

fn parse_session_list(response: &Value, root: &Path) -> Result<Vec<SavedSession>, AgentError> {
    let entries: Vec<SessionListEntry> = response
        .get("sessions")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .context("Invalid agy session list")?
        .unwrap_or_default();
    let mut sessions = Vec::new();
    for entry in entries {
        if entry.session_id.is_empty() {
            continue;
        }
        let Some(cwd) = entry.cwd.as_deref() else {
            continue;
        };
        if !cwd_belongs_to(cwd, root) {
            continue;
        }
        let updated_at = entry
            .updated_at
            .as_deref()
            .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
            .map(|time| time.with_timezone(&Utc))
            .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
        let detail = format!("agy · {}", entry.session_id);
        sessions.push(SavedSession {
            target: ResumeTarget::Agy(entry.session_id),
            detail,
            title: agent::summarize_title(entry.title.as_deref()),
            updated_at,
        });
    }
    agent::sort_sessions(&mut sessions);
    Ok(sessions)
}

fn cwd_belongs_to(raw_cwd: &str, root: &Path) -> bool {
    if agent::path_belongs_to(Path::new(raw_cwd), root) {
        return true;
    }
    if raw_cwd.contains('%')
        && let Ok(url) = url::Url::parse(&format!("file://{raw_cwd}"))
        && let Ok(decoded) = url.to_file_path()
    {
        return agent::path_belongs_to(&decoded, root);
    }
    false
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsString,
        fs,
        os::unix::fs::PermissionsExt as _,
        path::Path,
        sync::Arc,
        time::{Duration, Instant},
    };

    use super::*;
    use crate::{
        agent::{ModelChoice, PromptRequest},
        devshell::{EnvMap, ResolutionOutcome},
        test_support::TempWorkspace,
    };

    const FAKE_AGY: &str = r#"#!/bin/sh
dir=$(dirname "$0")
while IFS= read -r request; do
  id=$(printf '%s\n' "$request" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$request" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{}}'
      ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{"sessionId":"session-1","models":{"availableModels":[{"modelId":"model-a","name":"Model A"},{"modelId":"model-b","name":"Model B"}],"currentModelId":"model-a"},"configOptions":[{"id":"model","category":"model","currentValue":"model-a","options":[{"value":"model-a","name":"Model A"},{"value":"model-b","name":"Model B"}]},{"id":"thought_level","category":"thought_level","currentValue":"off","options":[{"value":"off","name":"Off"},{"value":"high","name":"High"}]}]}}'
      ;;
    *'"method":"session/set_model"'*)
      printf '%s' "$request" > "$dir/set_model.json"
      printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"config_option_update","configOptions":[{"id":"model","category":"model","currentValue":"model-b","options":[{"value":"model-a","name":"Model A"},{"value":"model-b","name":"Model B"}]},{"id":"thought_level","category":"thought_level","currentValue":"high","options":[{"value":"off","name":"Off"},{"value":"high","name":"High"}]}]}}}'
      ;;
    *'"method":"session/prompt"'*)
      printf '%s' "$request" > "$dir/session_prompt.json"
      printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{"stopReason":"end_turn"}}'
      ;;
  esac
done
"#;

    fn fake_env(ws: &TempWorkspace) -> ResolutionOutcome {
        let executable = ws.write("agy", FAKE_AGY);
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let path = format!(
            "{}:{}",
            ws.dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        ResolutionOutcome::Activated(Arc::new(EnvMap::from_pairs(vec![(
            OsString::from("PATH"),
            OsString::from(path),
        )])))
    }

    fn next_event(events: &async_channel::Receiver<AgentEvent>) -> AgentEvent {
        let events = events.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(events.recv_blocking());
        });
        receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("timed out waiting for agy event")
            .expect("agy event channel closed")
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
    fn model_commands_map_to_agy_acp() {
        let ws = TempWorkspace::new("agy-models");
        let env = fake_env(&ws);
        let OpenedChat { mut agent, .. } = connect(&ws.dir, &env, ChatStart::New).unwrap();
        let commands = agent.command_sender();
        let events = agent.take_results().unwrap();

        commands
            .try_send(AgentCommand::ListModels { request_id: 21 })
            .unwrap();
        let AgentEvent::ModelsListed { request_id, result } = next_event(&events) else {
            panic!("expected ModelsListed");
        };
        assert_eq!(request_id, 21);
        assert_eq!(
            result.unwrap(),
            vec![
                ModelChoice {
                    id: "model-a".into(),
                    label: "Model A".into(),
                },
                ModelChoice {
                    id: "model-b".into(),
                    label: "Model B".into(),
                },
            ]
        );

        let chosen = ModelChoice {
            id: "model-b".into(),
            label: "Model B".into(),
        };
        commands
            .try_send(AgentCommand::SetModel {
                request_id: 22,
                model: chosen.clone(),
            })
            .unwrap();
        let AgentEvent::ModelChanged { request_id, result } = next_event(&events) else {
            panic!("expected ModelChanged");
        };
        assert_eq!(request_id, 22);
        assert_eq!(
            result.unwrap(),
            ModelStatus {
                model: Some(ModelChoice {
                    id: "model-b".into(),
                    label: "Model B".into(),
                }),
                effort: Some("High".into()),
            }
        );

        let recorded: Value =
            serde_json::from_str(&wait_for_file(&ws.dir.join("set_model.json"))).unwrap();
        assert_eq!(recorded["method"], "session/set_model");
        assert_eq!(recorded["params"]["sessionId"], "session-1");
        assert_eq!(recorded["params"]["modelId"], "model-b");
    }

    #[test]
    fn default_agy_session_does_not_set_a_model() {
        let ws = TempWorkspace::new("agy-model-default");
        let env = fake_env(&ws);
        let OpenedChat { agent, .. } = connect(&ws.dir, &env, ChatStart::New).unwrap();
        agent
            .command_sender()
            .try_send(AgentCommand::Prompt(PromptRequest {
                text: "hello".into(),
            }))
            .unwrap();
        let recorded: Value =
            serde_json::from_str(&wait_for_file(&ws.dir.join("session_prompt.json"))).unwrap();
        assert_eq!(recorded["method"], "session/prompt");
        assert!(!ws.dir.join("set_model.json").exists());
    }
}
