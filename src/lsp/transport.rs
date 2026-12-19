//! A bounded, non-blocking-for-GPUI stdio JSON-RPC client. No shell is involved.
#[cfg(test)]
mod e2e;

use super::{
    adapter::ServerAdapter,
    language::{self, Encoding, ServerKind},
};
use anyhow::{Context as _, Result, anyhow, bail};
use async_channel::{Receiver, Sender};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::{Arc, LazyLock, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const INIT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_BODY: usize = 64 * 1024 * 1024;
static NULL_VALUE: LazyLock<Arc<Value>> = LazyLock::new(|| Arc::new(Value::Null));
type Reply = Sender<std::result::Result<Value, String>>;

#[derive(Clone, Debug)]
pub(crate) struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
}
impl From<ServerKind> for CommandSpec {
    fn from(kind: ServerKind) -> Self {
        let (program, args) = kind.command();
        Self {
            program: program.into(),
            args: args.iter().map(|s| (*s).into()).collect(),
        }
    }
}
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct SessionKey {
    pub kind: ServerKind,
    pub root: PathBuf,
}

#[derive(Clone, Debug)]
pub(crate) enum ServerState {
    Starting,
    Ready {
        capabilities: Arc<Value>,
        encoding: Encoding,
    },
    Failed(String),
    Stopped,
}
#[derive(Debug)]
pub(crate) enum Event {
    State(SessionKey),
    Notification(SessionKey, String, Value),
    Request(SessionKey, Value, String, Value),
}
struct Pending {
    reply: Reply,
    deadline: Instant,
}
enum Mail {
    Send(String, Value, Option<Reply>),
    Respond(Value, Value),
    Incoming(Value),
    CheckCancelled,
    End(String),
    Stop,
}

pub(crate) struct ServerSession {
    pub kind: ServerKind,
    devshell: Arc<crate::devshell::WorkspaceEnv>,
    state: Arc<Mutex<ServerState>>,
    mail: mpsc::Sender<Mail>,
    finished: Receiver<()>,
}
impl Drop for ServerSession {
    fn drop(&mut self) {
        let _ = self.mail.send(Mail::Stop);
    }
}
pub(crate) struct Response {
    rx: Receiver<std::result::Result<Value, String>>,
    mail: mpsc::Sender<Mail>,
    done: bool,
}
impl Drop for Response {
    fn drop(&mut self) {
        if !self.done {
            self.rx.close();
            let _ = self.mail.send(Mail::CheckCancelled);
        }
    }
}
impl Response {
    pub(crate) async fn recv(mut self) -> Result<Value> {
        let result = self.rx.recv().await;
        self.done = true;
        result
            .map_err(|_| anyhow!("Language server disconnected"))?
            .map_err(anyhow::Error::msg)
    }
}
impl ServerSession {
    pub(crate) fn start(
        key: SessionKey,
        devshell: Arc<crate::devshell::WorkspaceEnv>,
        adapter: Box<dyn ServerAdapter>,
        events: Sender<Event>,
    ) -> Arc<Self> {
        let (mail, rx) = mpsc::channel();
        let state = Arc::new(Mutex::new(ServerState::Starting));
        let (done, finished) = async_channel::bounded(1);
        let session = Arc::new(Self {
            kind: key.kind,
            devshell: devshell.clone(),
            state: state.clone(),
            mail: mail.clone(),
            finished,
        });
        thread::spawn(move || {
            let spec = adapter.command(&key.root);
            let result = run(&key, &devshell, &spec, adapter, mail, rx, &state, &events);
            if let Err(error) = result {
                *state.lock().unwrap() = ServerState::Failed(format!(
                    "{} ({}): {error:#}",
                    spec.program,
                    key.root.display()
                ));
            } else {
                *state.lock().unwrap() = ServerState::Stopped;
            }
            let _ = events.try_send(Event::State(key));
            drop(done);
        });
        session
    }
    pub(crate) fn should_retry_devshell(&self) -> bool {
        self.devshell.should_retry_consumer()
    }
    pub(crate) fn stop(&self) -> Receiver<()> {
        let _ = self.mail.send(Mail::Stop);
        self.finished.clone()
    }
    pub(crate) fn state(&self) -> ServerState {
        self.state.lock().unwrap().clone()
    }
    pub(crate) fn encoding(&self) -> Encoding {
        match &*self.state.lock().unwrap() {
            ServerState::Ready { encoding, .. } => *encoding,
            _ => Encoding::Utf16,
        }
    }
    pub(crate) fn capabilities(&self) -> Arc<Value> {
        match &*self.state.lock().unwrap() {
            ServerState::Ready { capabilities, .. } => Arc::clone(capabilities),
            _ => Arc::clone(&NULL_VALUE),
        }
    }
    pub(crate) fn supports(&self, name: &str) -> bool {
        match &*self.state.lock().unwrap() {
            ServerState::Ready { capabilities, .. } => capabilities
                .get(name)
                .is_some_and(|v| !v.is_null() && v != &Value::Bool(false)),
            _ => false,
        }
    }
    pub(crate) fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.mail
            .send(Mail::Send(method.into(), params, None))
            .map_err(|_| anyhow!("Language server disconnected"))
    }
    pub(crate) fn request(&self, method: &str, params: Value) -> Response {
        let (tx, rx) = async_channel::bounded(1);
        let failed = match &*self.state.lock().unwrap() {
            ServerState::Failed(error) => Some(error.clone()),
            _ => None,
        };
        if let Some(error) = failed {
            let _ = tx.try_send(Err(error));
        } else if let Err(mpsc::SendError(Mail::Send(_, _, Some(reply)))) =
            self.mail.send(Mail::Send(method.into(), params, Some(tx)))
        {
            let _ = reply.try_send(Err("Language server disconnected".into()));
        }
        Response {
            rx,
            mail: self.mail.clone(),
            done: false,
        }
    }
    pub(crate) fn respond(&self, id: Value, result: Value) {
        let _ = self.mail.send(Mail::Respond(id, result));
    }
}

pub(crate) fn read_message(reader: &mut impl BufRead) -> Result<Option<Value>> {
    let mut length = None;
    let mut total = 0;
    loop {
        let mut line = String::new();
        let read = reader.take(8193).read_line(&mut line)?;
        if read == 0 {
            if total == 0 {
                return Ok(None);
            }
            bail!("EOF inside LSP header");
        }
        total += read;
        if total > 8192 {
            bail!("LSP header exceeds 8 KiB");
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| anyhow!("Malformed LSP header"))?;
        if name.eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                bail!("Duplicate Content-Length");
            }
            length = Some(value.trim().parse::<usize>()?);
        }
    }
    let length = length.ok_or_else(|| anyhow!("Missing Content-Length"))?;
    if length > MAX_BODY {
        bail!("LSP message exceeds 64 MiB");
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(Some(serde_json::from_slice(&body)?))
}
pub(crate) fn write_message(writer: &mut impl Write, value: &Value) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()?;
    Ok(())
}
fn workspace_folders(root: &Path) -> Result<Value> {
    let uri = language::uri(root)?;
    Ok(json!([{
        "uri": uri,
        "name": root.file_name().unwrap_or_default().to_string_lossy()
    }]))
}

fn initialization(root: &Path, adapter: &mut dyn ServerAdapter) -> Result<Value> {
    let uri = language::uri(root)?;
    let folders = workspace_folders(root)?;
    let mut params = json!({"processId":std::process::id(),"clientInfo":{"name":"rockstar","version":env!("CARGO_PKG_VERSION")},"rootUri":uri,"rootPath":root,"workspaceFolders":folders,
        "capabilities":{
            "general":{"positionEncodings":["utf-16","utf-8","utf-32"]},"offsetEncoding":["utf-16","utf-8","utf-32"],
            "workspace":{"configuration":true,"workspaceFolders":true,"applyEdit":false,"semanticTokens":{"refreshSupport":true},"inlayHint":{"refreshSupport":true},"codeLens":{"refreshSupport":true}},
            "window":{"workDoneProgress":true},
            "textDocument":{
                "synchronization":{"didSave":true},
                "completion":{"completionItem":{"snippetSupport":false,"documentationFormat":["markdown","plaintext"]}},
                "hover":{"contentFormat":["markdown","plaintext"]},"definition":{"linkSupport":true},"callHierarchy":{},"documentHighlight":{},"codeLens":{},
                "inlayHint":{"resolveSupport":{"properties":["tooltip","label.tooltip","label.location","label.command","textEdits"]}},
                "publishDiagnostics":{"versionSupport":true,"relatedInformation":true,"tagSupport":{"valueSet":[1,2]}},"diagnostic":{},
                "semanticTokens":{"requests":{"range":true,"full":true},"tokenTypes":["namespace","type","class","enum","interface","struct","typeParameter","parameter","variable","property","enumMember","event","function","method","macro","keyword","modifier","comment","string","number","regexp","operator","decorator"],"tokenModifiers":["declaration","definition","readonly","static","deprecated","abstract","async","modification","documentation","defaultLibrary"],"formats":["relative"],"overlappingTokenSupport":false,"multilineTokenSupport":false}
            }
        },"initializationOptions":Value::Null});
    adapter.customize_initialize(root, &mut params);
    Ok(params)
}

struct Process {
    child: Child,
}
impl Drop for Process {
    fn drop(&mut self) {
        // Reclaim compiler children even if the language server has already exited.
        #[cfg(unix)]
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
        }
        let _ = self.child.wait();
    }
}
pub(crate) fn queue_message(writer: &mpsc::SyncSender<Value>, value: Value) -> Result<()> {
    writer
        .try_send(value)
        .map_err(|error| anyhow!("Language server write queue: {error}"))
}
#[allow(clippy::too_many_arguments)]
fn run(
    key: &SessionKey,
    devshell: &crate::devshell::WorkspaceEnv,
    spec: &CommandSpec,
    mut adapter: Box<dyn ServerAdapter>,
    mail: mpsc::Sender<Mail>,
    rx: mpsc::Receiver<Mail>,
    state: &Mutex<ServerState>,
    events: &Sender<Event>,
) -> Result<()> {
    let root = key.root.as_path();
    let outcome = devshell.resolve();
    let mut command = match (key.kind, option_env!("ROCKSTAR_BUNDLED_TERRAFORM_LS")) {
        (ServerKind::Terraform, Some(bundled)) => {
            outcome.command_with_fallback(&spec.program, root, Path::new(bundled))?
        }
        _ => outcome.command(&spec.program)?,
    };
    command
        .args(&spec.args)
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let child = command.spawn().with_context(|| match outcome.failure() {
        Some(nix_error) => format!(
            "Cannot start {} (nix develop failed: {nix_error})",
            spec.program
        ),
        None => format!(
            "Cannot start language server. Provide {} on the workspace PATH",
            spec.program
        ),
    })?;
    let mut process = Process { child };
    let mut stdin = process.child.stdin.take().unwrap();
    // A server that stops reading stdin must not block cancellation or shutdown.
    let (writer, output) = mpsc::sync_channel::<Value>(128);
    let errors = mail.clone();
    thread::spawn(move || {
        for value in output {
            if let Err(error) = write_message(&mut stdin, &value) {
                let _ = errors.send(Mail::End(error.to_string()));
                break;
            }
        }
    });
    let stdout = process.child.stdout.take().unwrap();
    let stderr = process.child.stderr.take().unwrap();
    let tail = Arc::new(Mutex::new(String::new()));
    let log = tail.clone();
    thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut bytes = [0u8; 1024];
        while let Ok(n) = reader.read(&mut bytes) {
            if n == 0 {
                break;
            }
            let mut log = log.lock().unwrap();
            log.push_str(&String::from_utf8_lossy(&bytes[..n]));
            if log.len() > 4096 {
                let offset = log.ceil_char_boundary(log.len() - 4096);
                log.drain(..offset);
            }
        }
    });
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            match read_message(&mut reader) {
                Ok(Some(value)) => {
                    if mail.send(Mail::Incoming(value)).is_err() {
                        break;
                    }
                }
                Ok(None) => {
                    let _ = mail.send(Mail::End("Language server closed stdout".into()));
                    break;
                }
                Err(error) => {
                    let _ = mail.send(Mail::End(error.to_string()));
                    break;
                }
            }
        }
    });
    queue_message(
        &writer,
        json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":initialization(root, adapter.as_mut())?}),
    )?;
    let init_deadline = Instant::now() + INIT_TIMEOUT;
    let mut ready = false;
    let mut queue = VecDeque::new();
    let mut pending: HashMap<u64, Pending> = HashMap::new();
    let mut next = 1u64;
    let result = (|| -> Result<()> {
        loop {
            let now = Instant::now();
            if !ready && now >= init_deadline {
                bail!("initialize timed out");
            }
            if !pending.is_empty() {
                let expired: Vec<_> = pending
                    .iter()
                    .filter(|(_, p)| p.reply.is_closed() || now >= p.deadline)
                    .map(|(&id, _)| id)
                    .collect();
                for id in expired {
                    if let Some(p) = pending.remove(&id) {
                        let _ = p.reply.try_send(Err("LSP request timed out".into()));
                    }
                    queue_message(
                        &writer,
                        json!({"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":id}}),
                    )?;
                }
            }
            let message = if ready && !queue.is_empty() {
                queue.pop_front().unwrap()
            } else {
                let next_deadline = (!ready)
                    .then_some(init_deadline)
                    .into_iter()
                    .chain(pending.values().map(|p| p.deadline))
                    .min();
                match next_deadline {
                    Some(deadline) => {
                        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                            Ok(m) => m,
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(_) => Mail::Stop,
                        }
                    }
                    None => match rx.recv() {
                        Ok(m) => m,
                        Err(_) => Mail::Stop,
                    },
                }
            };
            match message {
                Mail::Send(method, params, reply) => {
                    if !ready {
                        queue.push_back(Mail::Send(method, params, reply));
                        continue;
                    }
                    let mut value = json!({"jsonrpc":"2.0","method":method,"params":params});
                    if let Some(reply) = reply {
                        if reply.is_closed() {
                            continue;
                        }
                        let id = next;
                        next += 1;
                        value["id"] = json!(id);
                        pending.insert(
                            id,
                            Pending {
                                reply,
                                deadline: Instant::now() + REQUEST_TIMEOUT,
                            },
                        );
                    }
                    queue_message(&writer, value)?;
                    adapter.on_client_message(&method, &writer);
                }
                Mail::Respond(id, result) => {
                    queue_message(&writer, json!({"jsonrpc":"2.0","id":id,"result":result}))?
                }
                Mail::CheckCancelled => {}
                Mail::Incoming(value) => {
                    if let Some(method) = value.get("method").and_then(Value::as_str) {
                        let params = value.get("params").cloned().unwrap_or(Value::Null);
                        if let Some(id) = value.get("id") {
                            let response = match method {
                                "workspace/configuration" => Some(Value::Array(
                                    params["items"]
                                        .as_array()
                                        .map(|items| {
                                            items
                                                .iter()
                                                .map(|item| {
                                                    adapter.configuration(item["section"].as_str())
                                                })
                                                .collect()
                                        })
                                        .unwrap_or_default(),
                                )),
                                "workspace/workspaceFolders" => Some(workspace_folders(root)?),
                                "window/workDoneProgress/create" => Some(Value::Null),
                                "workspace/applyEdit" => Some(
                                    json!({"applied":false,"failureReason":"Unsolicited workspace edits are not supported"}),
                                ),
                                "workspace/semanticTokens/refresh"
                                | "workspace/inlayHint/refresh"
                                | "workspace/codeLens/refresh" => {
                                    let _ = events.try_send(Event::Notification(
                                        key.clone(),
                                        method.into(),
                                        params.clone(),
                                    ));
                                    Some(Value::Null)
                                }
                                "window/showDocument" => {
                                    let _ = events.try_send(Event::Request(
                                        key.clone(),
                                        id.clone(),
                                        method.into(),
                                        params,
                                    ));
                                    continue;
                                }
                                _ => adapter.handle_client_request(method, &params),
                            };
                            let message = if let Some(result) = response {
                                json!({"jsonrpc":"2.0","id":id,"result":result})
                            } else {
                                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":format!("Unsupported client method: {method}")}})
                            };
                            queue_message(&writer, message)?;
                        } else {
                            let _ = events.try_send(Event::Notification(
                                key.clone(),
                                method.into(),
                                params,
                            ));
                        }
                    } else if value.get("id") == Some(&json!(0)) && !ready {
                        if let Some(error) = value.get("error") {
                            bail!("initialize: {error}");
                        }
                        let result = &value["result"];
                        if !result["capabilities"].is_object() {
                            bail!("initialize returned no server capabilities");
                        }
                        let encoding = Encoding::from_initialize(result)?;
                        *state.lock().unwrap() = ServerState::Ready {
                            capabilities: Arc::new(result["capabilities"].clone()),
                            encoding,
                        };
                        queue_message(
                            &writer,
                            json!({"jsonrpc":"2.0","method":"initialized","params":{}}),
                        )?;
                        adapter.on_initialized(root, result, &writer)?;
                        ready = true;
                        let _ = events.try_send(Event::State(key.clone()));
                    } else if let Some(id) = value.get("id").and_then(Value::as_u64)
                        && let Some(p) = pending.remove(&id)
                    {
                        let response = if let Some(error) = value.get("error") {
                            Err(error.to_string())
                        } else {
                            Ok(value.get("result").cloned().unwrap_or(Value::Null))
                        };
                        let _ = p.reply.try_send(response);
                    }
                }
                Mail::End(error) => bail!("{error}\n{}", tail.lock().unwrap()),
                Mail::Stop => {
                    if ready {
                        let _ = queue_message(
                            &writer,
                            json!({"jsonrpc":"2.0","id":-1,"method":"shutdown","params":null}),
                        );
                        let deadline = Instant::now() + Duration::from_millis(500);
                        while Instant::now() < deadline {
                            if let Ok(Mail::Incoming(value)) =
                                rx.recv_timeout(Duration::from_millis(20))
                                && value.get("id") == Some(&json!(-1))
                            {
                                break;
                            }
                        }
                        let _ = queue_message(
                            &writer,
                            json!({"jsonrpc":"2.0","method":"exit","params":null}),
                        );
                        let deadline = Instant::now() + Duration::from_millis(300);
                        while Instant::now() < deadline && process.child.try_wait()?.is_none() {
                            thread::sleep(Duration::from_millis(10));
                        }
                    }
                    return Ok(());
                }
            }
        }
    })();
    let error = result
        .as_ref()
        .err()
        .map_or_else(|| "Language server stopped".into(), |e| format!("{e:#}"));
    for (_, p) in pending {
        let _ = p.reply.try_send(Err(error.clone()));
    }
    for message in queue {
        if let Mail::Send(_, _, Some(reply)) = message {
            let _ = reply.try_send(Err(error.clone()));
        }
    }
    result
}
