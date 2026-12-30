use std::{
    collections::VecDeque,
    io,
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
    process,
};

use async_channel::{Receiver, Sender};
use chrono::{DateTime, Utc};

pub(crate) mod rpc;

pub type AgentError = anyhow::Error;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AgentKind {
    #[default]
    Pi,
    Agy,
    Codex,
}

impl AgentKind {
    pub const ALL: [Self; 3] = [Self::Pi, Self::Agy, Self::Codex];

    pub fn name(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Agy => "agy",
            Self::Codex => "codex",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Pi => "Pi",
            Self::Agy => "Agy",
            Self::Codex => "Codex",
        }
    }

    pub(crate) fn disconnected_message(self) -> String {
        format!(
            "{} is no longer connected. Use :resume to reopen a saved chat or :new to start a new one.",
            self.name()
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResumeTarget {
    Pi(PathBuf),
    Agy(String),
    Codex(String),
}

impl ResumeTarget {
    pub fn kind(&self) -> AgentKind {
        match self {
            Self::Pi(_) => AgentKind::Pi,
            Self::Agy(_) => AgentKind::Agy,
            Self::Codex(_) => AgentKind::Codex,
        }
    }
}

/// A saved conversation offered by the resume picker.
pub struct SavedSession {
    pub target: ResumeTarget,
    pub detail: String,
    pub title: String,
    pub updated_at: DateTime<Utc>,
}

impl SavedSession {
    pub fn kind(&self) -> AgentKind {
        self.target.kind()
    }
}

#[derive(Clone, Debug)]
pub enum ChatStart {
    New,
    Resume(ResumeTarget),
}

/// A connection whose initial history has been loaded successfully.
pub struct OpenedChat {
    pub agent: Agent,
    pub messages: Vec<Message>,
    pub status: ModelStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    User(String),
    Assistant(String),
}

#[derive(Debug)]
pub struct PromptRequest {
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChoice {
    /// Backend-private identifier. Rockstar never interprets this value.
    pub id: String,
    /// Human-readable label for pickers and status display.
    pub label: String,
}

/// The model and effort currently selected in an agent session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelStatus {
    pub model: Option<ModelChoice>,
    pub effort: Option<String>,
}

/// One ordered stream keeps cancellation behind earlier submissions and ahead
/// of prompts explicitly submitted after it.
#[derive(Debug)]
pub enum AgentCommand {
    Prompt(PromptRequest),
    Cancel,
    ListModels {
        request_id: u64,
    },
    SetModel {
        request_id: u64,
        model: ModelChoice,
    },
}

/// Current context-window usage, not cumulative session token consumption.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextUsage {
    pub used_tokens: u64,
    pub limit_tokens: u64,
}

#[derive(Debug)]
pub enum AgentEvent {
    UserMessagePending(String),
    UserMessage(String),
    AssistantStarted,
    AssistantTextDelta(String),
    AssistantFinished(String),
    ToolActivity(String),
    CompactionStarted,
    CompactionEnded,
    ContextUsageUpdated(Option<ContextUsage>),
    PromptFinished,
    PromptCancelled,
    PendingPromptsReturned(Vec<String>),
    ModelsListed {
        request_id: u64,
        result: Result<Vec<ModelChoice>, String>,
    },
    ModelChanged {
        request_id: u64,
        result: Result<ModelStatus, String>,
    },
    ModelStatusChanged(ModelStatus),
    Error(AgentError),
}

pub struct Agent {
    commands: Sender<AgentCommand>,
    results: Option<Receiver<AgentEvent>>,
}

pub struct AgentBackend {
    pub commands: Receiver<AgentCommand>,
    pub events: Sender<AgentEvent>,
}

pub fn channel() -> (Agent, AgentBackend) {
    let (command_sender, commands) = async_channel::unbounded();
    let (result_sender, results) = async_channel::unbounded();
    (
        Agent {
            commands: command_sender,
            results: Some(results),
        },
        AgentBackend {
            commands,
            events: result_sender,
        },
    )
}

impl Agent {
    pub fn command_sender(&self) -> Sender<AgentCommand> {
        self.commands.clone()
    }

    pub fn take_results(&mut self) -> Option<Receiver<AgentEvent>> {
        self.results.take()
    }
}

pub(crate) fn arm_parent_death_signal_in_child(parent_pid: libc::pid_t) -> io::Result<()> {
    unsafe {
        if libc::prctl(
            libc::PR_SET_PDEATHSIG,
            libc::SIGKILL as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
            0 as libc::c_ulong,
        ) == -1
        {
            return Err(io::Error::last_os_error());
        }
        // Do not start the agent if Rockstar exited before the signal was armed.
        if libc::getppid() != parent_pid {
            return Err(io::Error::from_raw_os_error(libc::ESRCH));
        }
    }
    Ok(())
}

pub(crate) fn arm_parent_death_signal(command: &mut process::Command) {
    let parent_pid = process::id() as libc::pid_t;
    // SAFETY: The child-side hook only makes syscalls and constructs OS-code
    // errors; it does not allocate or acquire locks after fork.
    unsafe {
        command.pre_exec(move || arm_parent_death_signal_in_child(parent_pid));
    }
}

pub(crate) fn path_belongs_to(candidate: &Path, canonical_root: &Path) -> bool {
    candidate == canonical_root || candidate.canonicalize().is_ok_and(|path| path == canonical_root)
}

pub(crate) fn return_pending_prompts(backend: &AgentBackend, prompts: Vec<String>) {
    if !prompts.is_empty() {
        let _ = backend
            .events
            .try_send(AgentEvent::PendingPromptsReturned(prompts));
    }
}

/// Close the command channel, return any unsent prompts in FIFO order (starting
/// with `prefix`, then `queued`, then unread channel commands), and emit `error`.
pub(crate) fn fail_session(
    backend: &AgentBackend,
    mut pending: Vec<String>,
    queued: &mut VecDeque<PromptRequest>,
    error: AgentError,
) {
    backend.commands.close();
    pending.extend(queued.drain(..).map(|prompt| prompt.text));
    while let Ok(command) = backend.commands.try_recv() {
        if let AgentCommand::Prompt(prompt) = command {
            pending.push(prompt.text);
        }
    }
    return_pending_prompts(backend, pending);
    let _ = backend.events.try_send(AgentEvent::Error(error));
}

/// Preserve ordinary spaces, including those inside quoted shell arguments,
/// while replacing line breaks and control characters so activity stays single-line.
pub(crate) fn sanitize_activity(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

pub(crate) fn sort_sessions(sessions: &mut [SavedSession]) {
    sessions.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.detail.cmp(&b.detail))
    });
}

pub(crate) fn summarize_title(raw: Option<&str>) -> String {
    let title = raw
        .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "(no messages)".into());
    title.chars().take(160).collect()
}
