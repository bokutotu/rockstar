use std::{
    collections::VecDeque,
    path::Path,
    process::Stdio,
    sync::mpsc,
    thread,
};

use anyhow::{Context as _, anyhow, bail};
use async_channel::{Receiver, RecvError, TryRecvError};
use chrono::{DateTime, Utc};
use futures_lite::future::{block_on, or};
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

const DEVELOPER_INSTRUCTIONS: &str = "Never request interactive user input via question tools or dialogs. If clarification is essential, ask concisely in plain assistant text; otherwise decide autonomously and proceed.";

struct CodexAgent {
    transport: LineTransport<IncomingFrame>,
    next_request_id: u64,
    thread_id: String,
    queued: VecDeque<PromptRequest>,
    active: Option<ActiveTurn>,
    selected_model: Option<ModelChoice>,
    effort: Option<String>,
    pending_model_lists: Vec<PendingModelList>,
}

struct Startup {
    messages: Vec<Message>,
    status: ModelStatus,
}

struct PendingModelList {
    rpc_id: u64,
    request_id: u64,
    models: Vec<ModelChoice>,
}

struct ActiveTurn {
    request_id: u64,
    turn_id: Option<String>,
    accepted: bool,
    settled: Option<TurnOutcome>,
    cancel_requested: bool,
    interrupt_sent: bool,
}

enum TurnOutcome {
    Finished,
    Cancelled,
    Failed(String),
}

impl ActiveTurn {
    fn new(request_id: u64) -> Self {
        Self {
            request_id,
            turn_id: None,
            accepted: false,
            settled: None,
            cancel_requested: false,
            interrupt_sent: false,
        }
    }

    fn take_final_event_if_ready(&mut self) -> Option<AgentEvent> {
        if !self.accepted {
            return None;
        }
        let settled = self.settled.take()?;
        Some(match settled {
            TurnOutcome::Finished if self.cancel_requested => AgentEvent::PromptCancelled,
            TurnOutcome::Finished => AgentEvent::PromptFinished,
            TurnOutcome::Cancelled => AgentEvent::PromptCancelled,
            TurnOutcome::Failed(_) if self.cancel_requested => AgentEvent::PromptCancelled,
            TurnOutcome::Failed(message) => AgentEvent::Error(anyhow!("{message}")),
        })
    }
}

enum Incoming {
    Command(Result<AgentCommand, RecvError>),
    Frame(Result<Result<IncomingFrame, AgentError>, RecvError>),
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
        ChatStart::Resume(ResumeTarget::Codex(id)) => Some(id),
        ChatStart::Resume(_) => bail!("Selected session does not belong to codex"),
    };

    let mut codex = spawn_app_server(&canonical_cwd, env, Stdio::inherit())?;
    let (agent, backend) = agent::channel();
    let (ready, initialized) = mpsc::channel();
    thread::Builder::new()
        .name("codex-rpc".into())
        .spawn(move || {
            let startup =
                block_on(codex.initialize_thread(&canonical_cwd, resume_id.as_deref(), &backend));
            match startup {
                Ok(Startup { messages, status }) => {
                    codex.effort = status.effort.clone();
                    if ready.send(Ok(Startup { messages, status })).is_ok() {
                        codex.run(backend);
                    }
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            }
        })?;
    let Startup { messages, status } = initialized
        .recv_timeout(OPEN_TIMEOUT)
        .context("Timed out or disconnected while opening the codex session")??;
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
    let mut codex = spawn_app_server(&root, env, Stdio::null())?;
    let (done_tx, done_rx) = mpsc::channel();
    let (_cancel_tx, cancel_rx) = async_channel::bounded::<()>(1);
    let root_for_rpc = root.clone();
    thread::Builder::new()
        .name("codex-list".into())
        .spawn(move || {
            let result = block_on(async {
                codex.initialize_handshake(None, Some(&cancel_rx)).await?;
                let id = codex.next_id();
                codex.send_request(
                    id,
                    "thread/list",
                    json!({
                        "cwd": root_for_rpc.to_string_lossy(),
                        "sortKey": "updated_at",
                        "sortDirection": "desc",
                        "limit": 100,
                        "sourceKinds": ["cli", "vscode", "exec", "appServer"],
                        "useStateDbOnly": true,
                    }),
                )?;
                let response = codex.read_response(id, None, Some(&cancel_rx)).await?;
                parse_thread_list(&response, &root_for_rpc)
            });
            let _ = done_tx.send(result);
        })?;
    done_rx
        .recv_timeout(LIST_TIMEOUT)
        .context("Timed out while listing codex sessions")?
}

fn spawn_app_server(
    cwd: &Path,
    env: &crate::devshell::ResolutionOutcome,
    stderr: Stdio,
) -> Result<CodexAgent, AgentError> {
    let mut command = env.command("codex")?;
    command
        .args(["app-server", "--listen", "stdio://"])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr);
    let transport = LineTransport::spawn(
        command,
        "Could not start codex. Make sure codex is installed and available on PATH.",
        "codex-stdout",
        "codex closed its output",
        |line| parse_jsonrpc_frame(line, "codex"),
    )?;
    Ok(CodexAgent {
        transport,
        next_request_id: 0,
        thread_id: String::new(),
        queued: VecDeque::new(),
        active: None,
        selected_model: None,
        effort: None,
        pending_model_lists: Vec::new(),
    })
}

impl CodexAgent {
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
                "clientInfo": {
                    "name": "rockstar",
                    "title": "Rockstar",
                    "version": env!("CARGO_PKG_VERSION"),
                },
                "capabilities": null,
            }),
        )?;
        self.read_response(id, backend, cancel).await?;
        self.send_notification("initialized", None)?;
        Ok(())
    }

    async fn initialize_thread(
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
                    "thread/start",
                    json!({
                        "cwd": cwd_str,
                        "approvalPolicy": "never",
                        "sandbox": "danger-full-access",
                        "developerInstructions": DEVELOPER_INSTRUCTIONS,
                    }),
                )?;
                let response = self.read_response(id, Some(backend), None).await?;
                let thread_id = response["thread"]["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| anyhow!("codex did not return a thread id"))?;
                self.thread_id = thread_id.to_owned();
                let status = self.resolve_initial_status(&response, backend).await;
                Ok(Startup {
                    messages: Vec::new(),
                    status,
                })
            }
            Some(target_id) => {
                self.thread_id = target_id.to_owned();
                let id = self.next_id();
                self.send_request(
                    id,
                    "thread/resume",
                    json!({
                        "threadId": target_id,
                        "cwd": cwd_str,
                        "approvalPolicy": "never",
                        "sandbox": "danger-full-access",
                        "developerInstructions": DEVELOPER_INSTRUCTIONS,
                        "excludeTurns": false,
                    }),
                )?;
                let response = self.read_response(id, Some(backend), None).await?;
                let thread = &response["thread"];
                let loaded_id = thread["id"].as_str().unwrap_or(target_id);
                if loaded_id != target_id {
                    bail!("codex opened a different thread; the original chat has been kept");
                }
                if let Some(thread_cwd) = thread["cwd"].as_str()
                    && !cwd_belongs_to(thread_cwd, cwd)
                {
                    bail!("The selected session belongs to another workspace");
                }
                self.thread_id = loaded_id.to_owned();
                let messages = if turns_have_full_items(&thread["turns"]) {
                    messages_from_turns(&thread["turns"])
                } else {
                    self.load_paginated_items(backend).await?
                };
                let status = self.resolve_initial_status(&response, backend).await;
                Ok(Startup { messages, status })
            }
        }
    }

    async fn resolve_initial_status(
        &mut self,
        response: &Value,
        backend: &AgentBackend,
    ) -> ModelStatus {
        let model_id = response
            .get("model")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let effort = response
            .get("reasoningEffort")
            .and_then(Value::as_str)
            .filter(|effort| !effort.is_empty())
            .map(str::to_owned);
        let Some(model_id) = model_id else {
            return ModelStatus {
                model: None,
                effort,
            };
        };
        let mut label = model_id.clone();
        let id = self.next_id();
        if self
            .send_request(id, "model/list", json!({ "limit": 100 }))
            .is_ok()
            && let Ok(response) = self.read_response(id, Some(backend), None).await
            && let Some(model) = parse_codex_models(&response)
                .into_iter()
                .find(|model| model.id == model_id)
        {
            label = model.label;
        }
        ModelStatus {
            model: Some(ModelChoice {
                id: model_id,
                label,
            }),
            effort,
        }
    }

    async fn load_paginated_items(
        &mut self,
        backend: &AgentBackend,
    ) -> Result<Vec<Message>, AgentError> {
        let mut messages = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let id = self.next_id();
            self.send_request(
                id,
                "thread/items/list",
                json!({
                    "threadId": self.thread_id,
                    "sortDirection": "asc",
                    "limit": 200,
                    "cursor": cursor,
                }),
            )?;
            let page = self.read_response(id, Some(backend), None).await?;
            if let Some(entries) = page.get("data").and_then(Value::as_array) {
                for entry in entries {
                    if let Some(message) = item_to_message(&entry["item"]) {
                        messages.push(message);
                    }
                }
            }
            cursor = page
                .get("nextCursor")
                .and_then(Value::as_str)
                .filter(|next| !next.is_empty())
                .map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        Ok(messages)
    }

    async fn read_response(
        &mut self,
        expected_id: u64,
        backend: Option<&AgentBackend>,
        cancel: Option<&Receiver<()>>,
    ) -> Result<Value, AgentError> {
        let mut context_events = Vec::new();
        loop {
            let frame = match (backend, cancel) {
                (Some(backend), _) => {
                    or(
                        async {
                            self.transport
                                .incoming
                                .recv()
                                .await
                                .context("codex disconnected during startup")?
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
                                .context("codex disconnected")?
                        },
                        async {
                            let _ = cancel.recv().await;
                            Err(anyhow!("Listing codex sessions was cancelled"))
                        },
                    )
                    .await?
                }
                (None, None) => self
                    .transport
                    .incoming
                    .recv()
                    .await
                    .context("codex disconnected")??,
            };
            match frame {
                IncomingFrame::ServerRequest { id, method, params } => {
                    let reply = handle_server_request(&method, &params);
                    self.send_reply(id, reply)?;
                }
                IncomingFrame::Response { id, result } if id == expected_id => {
                    let response = result.map_err(|error| anyhow!("{error}"))?;
                    if let Some(backend) = backend {
                        let thread_id =
                            response["thread"]["id"].as_str().unwrap_or(&self.thread_id);
                        for (params, event) in context_events {
                            if !thread_id.is_empty()
                                && notification_matches_thread(&params, thread_id)
                            {
                                backend
                                    .events
                                    .try_send(event)
                                    .map_err(|_| anyhow!("Opening the chat was cancelled"))?;
                            }
                        }
                    }
                    return Ok(response);
                }
                IncomingFrame::Notification { method, params } => {
                    if backend.is_some()
                        && let Some(event) = decode_context_event(&method, &params)
                    {
                        context_events.push((params, event));
                    }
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
                        && let Some(prompt) = self.queued.pop_front()
                    {
                        self.start_turn(prompt, backend)?;
                    }
                    or(
                        async {
                            backend.events.closed().await;
                            Incoming::ResultsClosed
                        },
                        or(
                            async { Incoming::Command(backend.commands.recv().await) },
                            async { Incoming::Frame(self.transport.incoming.recv().await) },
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
                    let id = self.next_id();
                    self.send_request(id, "model/list", json!({ "limit": 100 }))?;
                    self.pending_model_lists.push(PendingModelList {
                        rpc_id: id,
                        request_id,
                        models: Vec::new(),
                    });
                    continue;
                }
                Incoming::Command(Ok(AgentCommand::SetModel { request_id, model })) => {
                    self.selected_model = Some(model.clone());
                    let status = ModelStatus {
                        model: Some(model),
                        effort: self.effort.clone(),
                    };
                    if backend
                        .events
                        .try_send(AgentEvent::ModelChanged {
                            request_id,
                            result: Ok(status),
                        })
                        .is_err()
                    {
                        return Ok(());
                    }
                    continue;
                }
                Incoming::Command(Ok(AgentCommand::Cancel)) => {
                    let pending = self.queued.drain(..).map(|prompt| prompt.text).collect();
                    agent::return_pending_prompts(backend, pending);
                    self.request_interrupt()?;
                    continue;
                }
                Incoming::Command(Err(_)) => return Ok(()),
                Incoming::Frame(result) => result.context("codex disconnected")??,
                Incoming::ResultsClosed => return Ok(()),
            };
            match frame {
                IncomingFrame::ServerRequest { id, method, params } => {
                    let reply = handle_server_request(&method, &params);
                    self.send_reply(id, reply)?;
                }
                IncomingFrame::Notification { method, params } => {
                    if !notification_matches_thread(&params, &self.thread_id) {
                        continue;
                    }
                    if method == "turn/started"
                        && let Some(turn_id) = params["turn"]["id"].as_str()
                    {
                        if let Some(active) = &mut self.active
                            && active.turn_id.is_none()
                        {
                            active.turn_id = Some(turn_id.to_owned());
                        }
                        self.maybe_send_pending_interrupt()?;
                    }
                    if let Some(event) = decode_notification(&method, &params)
                        && backend.events.try_send(event).is_err()
                    {
                        return Ok(());
                    }
                    if method == "turn/completed"
                        && let Some(active) = &mut self.active
                    {
                        active.settled = Some(decode_turn_outcome(&params["turn"]));
                        if let Some(final_event) = active.take_final_event_if_ready() {
                            self.active = None;
                            if backend.events.try_send(final_event).is_err() {
                                return Ok(());
                            }
                        }
                    }
                }
                IncomingFrame::Response { id, result } => {
                    if let Some(index) = self
                        .pending_model_lists
                        .iter()
                        .position(|pending| pending.rpc_id == id)
                    {
                        let mut pending = self.pending_model_lists.remove(index);
                        match result {
                            Ok(value) => {
                                pending.models.extend(parse_codex_models(&value));
                                let cursor = value
                                    .get("nextCursor")
                                    .and_then(Value::as_str)
                                    .filter(|cursor| !cursor.is_empty())
                                    .map(str::to_owned);
                                if let Some(cursor) = cursor {
                                    let next_id = self.next_id();
                                    self.send_request(
                                        next_id,
                                        "model/list",
                                        json!({ "limit": 100, "cursor": cursor }),
                                    )?;
                                    pending.rpc_id = next_id;
                                    self.pending_model_lists.push(pending);
                                } else if backend
                                    .events
                                    .try_send(AgentEvent::ModelsListed {
                                        request_id: pending.request_id,
                                        result: Ok(pending.models),
                                    })
                                    .is_err()
                                {
                                    return Ok(());
                                }
                            }
                            Err(error) => {
                                if backend
                                    .events
                                    .try_send(AgentEvent::ModelsListed {
                                        request_id: pending.request_id,
                                        result: Err(error),
                                    })
                                    .is_err()
                                {
                                    return Ok(());
                                }
                            }
                        }
                        continue;
                    }
                    if self
                        .active
                        .as_ref()
                        .is_some_and(|active| active.request_id == id)
                    {
                        match result {
                            Ok(value) => {
                                if let Some(active) = &mut self.active {
                                    active.accepted = true;
                                    if active.turn_id.is_none()
                                        && let Some(turn_id) = value["turn"]["id"].as_str()
                                    {
                                        active.turn_id = Some(turn_id.to_owned());
                                    }
                                }
                                self.maybe_send_pending_interrupt()?;
                                if let Some(final_event) = self
                                    .active
                                    .as_mut()
                                    .and_then(ActiveTurn::take_final_event_if_ready)
                                {
                                    self.active = None;
                                    if backend.events.try_send(final_event).is_err() {
                                        return Ok(());
                                    }
                                }
                            }
                            Err(error) => {
                                let active = self.active.take().expect("checked active turn");
                                let event = if active.cancel_requested {
                                    AgentEvent::PromptCancelled
                                } else {
                                    AgentEvent::Error(anyhow!("{error}"))
                                };
                                if backend.events.try_send(event).is_err() {
                                    return Ok(());
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    fn start_turn(
        &mut self,
        prompt: PromptRequest,
        backend: &AgentBackend,
    ) -> Result<(), AgentError> {
        let id = self.next_id();
        let _ = backend
            .events
            .try_send(AgentEvent::UserMessage(prompt.text.clone()));
        let mut params = json!({
            "threadId": self.thread_id,
            "input": [{
                "type": "text",
                "text": prompt.text,
                "text_elements": [],
            }],
            "approvalPolicy": "never",
            "sandboxPolicy": { "type": "dangerFullAccess" },
        });
        if let Some(model) = &self.selected_model {
            params["model"] = json!(model.id);
        }
        self.send_request(id, "turn/start", params)?;
        self.active = Some(ActiveTurn::new(id));
        Ok(())
    }

    fn request_interrupt(&mut self) -> Result<(), AgentError> {
        if let Some(active) = &mut self.active {
            active.cancel_requested = true;
        }
        self.maybe_send_pending_interrupt()
    }

    fn maybe_send_pending_interrupt(&mut self) -> Result<(), AgentError> {
        let turn_id = match &mut self.active {
            Some(active) if active.cancel_requested && !active.interrupt_sent => {
                match active.turn_id.clone() {
                    Some(turn_id) => {
                        active.interrupt_sent = true;
                        turn_id
                    }
                    None => return Ok(()),
                }
            }
            _ => return Ok(()),
        };
        let interrupt_id = self.next_id();
        self.send_request(
            interrupt_id,
            "turn/interrupt",
            json!({
                "threadId": self.thread_id,
                "turnId": turn_id,
            }),
        )
    }

    fn next_id(&mut self) -> u64 {
        self.next_request_id += 1;
        self.next_request_id
    }

    fn send_request(&mut self, id: u64, method: &str, params: Value) -> Result<(), AgentError> {
        send_jsonrpc_request(&mut self.transport, id, method, params)
    }

    fn send_notification(&mut self, method: &str, params: Option<Value>) -> Result<(), AgentError> {
        send_jsonrpc_notification(&mut self.transport, method, params)
    }

    fn send_reply(&mut self, id: Value, reply: ServerReply) -> Result<(), AgentError> {
        send_jsonrpc_reply(&mut self.transport, id, reply)
    }
}

fn parse_codex_models(response: &Value) -> Vec<ModelChoice> {
    response
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| {
            if model.get("hidden").and_then(Value::as_bool) == Some(true) {
                return None;
            }
            let id = model
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())?;
            let label = model
                .get("displayName")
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

fn notification_matches_thread(params: &Value, thread_id: &str) -> bool {
    match params
        .get("threadId")
        .or_else(|| params.get("thread")?.get("id"))
        .and_then(Value::as_str)
    {
        Some(id) => id == thread_id,
        None => true,
    }
}

fn decode_context_event(method: &str, params: &Value) -> Option<AgentEvent> {
    match method {
        "item/completed" if params["item"]["type"].as_str() == Some("contextCompaction") => {
            Some(AgentEvent::ContextUsageUpdated(None))
        }
        "thread/compacted" => Some(AgentEvent::ContextUsageUpdated(None)),
        "thread/tokenUsage/updated" => {
            let usage = &params["tokenUsage"];
            let context_usage = usage["last"]["totalTokens"]
                .as_u64()
                .zip(
                    usage["modelContextWindow"]
                        .as_u64()
                        .filter(|&limit| limit > 0),
                )
                .map(|(used_tokens, limit_tokens)| ContextUsage {
                    used_tokens,
                    limit_tokens,
                });
            Some(AgentEvent::ContextUsageUpdated(context_usage))
        }
        _ => None,
    }
}

fn decode_notification(method: &str, params: &Value) -> Option<AgentEvent> {
    if let Some(event) = decode_context_event(method, params) {
        return Some(event);
    }
    match method {
        "item/started" => {
            let item = &params["item"];
            match item.get("type").and_then(Value::as_str)? {
                "agentMessage" => Some(AgentEvent::AssistantStarted),
                _ => item_tool_activity(item).map(AgentEvent::ToolActivity),
            }
        }
        "item/agentMessage/delta" => {
            let delta = params.get("delta").and_then(Value::as_str)?;
            (!delta.is_empty()).then(|| AgentEvent::AssistantTextDelta(delta.to_owned()))
        }
        "item/completed" => {
            let item = &params["item"];
            match item.get("type").and_then(Value::as_str)? {
                "agentMessage" => {
                    let text = item.get("text").and_then(Value::as_str).unwrap_or_default();
                    Some(AgentEvent::AssistantFinished(text.to_owned()))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn decode_turn_outcome(turn: &Value) -> TurnOutcome {
    match turn.get("status").and_then(Value::as_str) {
        Some("interrupted") => TurnOutcome::Cancelled,
        Some("failed") => {
            let message = turn["error"]["message"]
                .as_str()
                .filter(|msg| !msg.is_empty())
                .unwrap_or("codex could not complete the turn")
                .to_owned();
            TurnOutcome::Failed(message)
        }
        _ => TurnOutcome::Finished,
    }
}

/// Show the operation's target, never file contents, diffs, or command output.
fn item_tool_activity(item: &Value) -> Option<String> {
    let kind = item.get("type").and_then(Value::as_str)?;
    let raw = match kind {
        "commandExecution" => match item
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|cmd| !cmd.is_empty())
        {
            Some(cmd) => format!("bash {cmd}"),
            None => "bash".into(),
        },
        "fileChange" => {
            let paths: Vec<&str> = item
                .get("changes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|change| change.get("path").and_then(Value::as_str))
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .collect();
            if paths.is_empty() {
                "edit".into()
            } else {
                format!("edit {}", paths.join(", "))
            }
        }
        "mcpToolCall" => {
            let server = item
                .get("server")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let tool = item
                .get("tool")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty());
            match (server, tool) {
                (Some(server), Some(tool)) => format!("{server}.{tool}"),
                (_, Some(tool)) => tool.to_owned(),
                _ => "mcp".into(),
            }
        }
        "dynamicToolCall" => item
            .get("tool")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or("tool")
            .to_owned(),
        "webSearch" => match item
            .get("query")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|q| !q.is_empty())
        {
            Some(query) => format!("search {query}"),
            None => "search".into(),
        },
        "imageView" => match item
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            Some(path) => format!("view {path}"),
            None => "view".into(),
        },
        _ => return None,
    };
    Some(agent::sanitize_activity(&raw))
}

fn handle_server_request(method: &str, params: &Value) -> ServerReply {
    match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            ServerReply::Result(json!({ "decision": "acceptForSession" }))
        }
        "execCommandApproval" | "applyPatchApproval" => {
            ServerReply::Result(json!({ "decision": "approved_for_session" }))
        }
        "item/permissions/requestApproval" => ServerReply::Result(json!({
            "permissions": params.get("permissions").cloned().unwrap_or_else(|| json!({})),
            "scope": "session",
        })),
        "item/tool/requestUserInput" => ServerReply::Result(json!({ "answers": {} })),
        "mcpServer/elicitation/request" => ServerReply::Result(json!({
            "action": "decline",
            "content": null,
            "_meta": null,
        })),
        "item/tool/call" => ServerReply::Result(json!({
            "contentItems": [],
            "success": false,
        })),
        _ => ServerReply::Error {
            code: -32601,
            message: "Interactive client requests are disabled in Rockstar.".into(),
        },
    }
}

fn turns_have_full_items(turns: &Value) -> bool {
    let Some(turns) = turns.as_array() else {
        return false;
    };
    !turns.is_empty()
        && turns.iter().all(|turn| {
            turn.get("itemsView")
                .and_then(Value::as_str)
                .is_none_or(|view| view == "full")
        })
}

fn messages_from_turns(turns: &Value) -> Vec<Message> {
    turns
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|turn| {
            turn.get("items")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter_map(item_to_message)
        .collect()
}

fn item_to_message(item: &Value) -> Option<Message> {
    match item.get("type").and_then(Value::as_str)? {
        "userMessage" => {
            let text: String = item
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            (!text.is_empty()).then_some(Message::User(text))
        }
        "agentMessage" => {
            let text = item.get("text").and_then(Value::as_str)?;
            (!text.is_empty()).then_some(Message::Assistant(text.to_owned()))
        }
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadSummary {
    id: String,
    parent_thread_id: Option<String>,
    #[serde(default)]
    ephemeral: bool,
    preview: Option<String>,
    name: Option<String>,
    updated_at: i64,
    cwd: Option<String>,
    path: Option<String>,
}

fn parse_thread_list(response: &Value, root: &Path) -> Result<Vec<SavedSession>, AgentError> {
    let entries: Vec<ThreadSummary> = response
        .get("data")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .context("Invalid codex thread list")?
        .unwrap_or_default();
    let mut sessions = Vec::new();
    for entry in entries {
        if entry.id.is_empty() || entry.ephemeral || entry.parent_thread_id.is_some() {
            continue;
        }
        if let Some(cwd) = entry.cwd.as_deref() {
            if !cwd_belongs_to(cwd, root) {
                continue;
            }
        } else {
            continue;
        }
        let raw_title = entry
            .name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
            .or_else(|| {
                entry
                    .preview
                    .as_deref()
                    .filter(|preview| !preview.trim().is_empty())
            });
        let updated_at = DateTime::<Utc>::from_timestamp(entry.updated_at, 0)
            .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
        let detail = entry
            .path
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| format!("codex · {}", entry.id));
        sessions.push(SavedSession {
            target: ResumeTarget::Codex(entry.id),
            detail,
            title: agent::summarize_title(raw_title),
            updated_at,
        });
    }
    agent::sort_sessions(&mut sessions);
    Ok(sessions)
}

fn cwd_belongs_to(raw_cwd: &str, root: &Path) -> bool {
    agent::path_belongs_to(Path::new(raw_cwd), root)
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

    const FAKE_CODEX: &str = r#"#!/bin/sh
dir=$(dirname "$0")
while IFS= read -r request; do
  id=$(printf '%s\n' "$request" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$request" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{}}'
      ;;
    *'"method":"thread/start"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{"thread":{"id":"thread-1"},"model":"model-a","reasoningEffort":"off"}}'
      ;;
    *'"method":"model/list"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{"data":[{"id":"model-a","displayName":"Model A","hidden":false},{"id":"model-b","displayName":"Model B"},{"id":"secret","displayName":"Secret","hidden":true}],"nextCursor":null}}'
      ;;
    *'"method":"turn/start"'*)
      printf '%s' "$request" > "$dir/turn_start.json"
      printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{"turn":{"id":"turn-1"}}}'
      ;;
  esac
done
"#;

    fn fake_env(ws: &TempWorkspace) -> ResolutionOutcome {
        let executable = ws.write("codex", FAKE_CODEX);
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
            .expect("timed out waiting for codex event")
            .expect("codex event channel closed")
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
    fn model_commands_map_to_codex_rpc() {
        let ws = TempWorkspace::new("codex-models");
        let env = fake_env(&ws);
        let OpenedChat { mut agent, .. } = connect(&ws.dir, &env, ChatStart::New).unwrap();
        let commands = agent.command_sender();
        let events = agent.take_results().unwrap();

        commands
            .try_send(AgentCommand::ListModels { request_id: 11 })
            .unwrap();
        let AgentEvent::ModelsListed { request_id, result } = next_event(&events) else {
            panic!("expected ModelsListed");
        };
        assert_eq!(request_id, 11);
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
                request_id: 12,
                model: chosen.clone(),
            })
            .unwrap();
        let AgentEvent::ModelChanged { request_id, result } = next_event(&events) else {
            panic!("expected ModelChanged");
        };
        assert_eq!(request_id, 12);
        assert_eq!(
            result.unwrap(),
            ModelStatus {
                model: Some(chosen),
                effort: Some("off".into()),
            }
        );

        commands
            .try_send(AgentCommand::Prompt(PromptRequest {
                text: "hello".into(),
            }))
            .unwrap();
        let recorded: Value =
            serde_json::from_str(&wait_for_file(&ws.dir.join("turn_start.json"))).unwrap();
        assert_eq!(recorded["method"], "turn/start");
        assert_eq!(recorded["params"]["model"], "model-b");
        assert_eq!(recorded["params"]["threadId"], "thread-1");
    }

    #[test]
    fn default_codex_session_does_not_set_a_model() {
        let ws = TempWorkspace::new("codex-model-default");
        let env = fake_env(&ws);
        let OpenedChat { agent, .. } = connect(&ws.dir, &env, ChatStart::New).unwrap();
        agent
            .command_sender()
            .try_send(AgentCommand::Prompt(PromptRequest {
                text: "hello".into(),
            }))
            .unwrap();
        let recorded: Value =
            serde_json::from_str(&wait_for_file(&ws.dir.join("turn_start.json"))).unwrap();
        assert_eq!(recorded["method"], "turn/start");
        assert!(recorded["params"].get("model").is_none());
    }
}
