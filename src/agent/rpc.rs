//! Shared stdio JSON-line subprocess transport and JSON-RPC 2.0 frame helpers.
use std::{
    io::{BufRead, BufReader, BufWriter, Write},
    process::{Child, ChildStdin, Command},
    thread,
    time::Duration,
};

use anyhow::{Context as _, anyhow, bail};
use async_channel::Receiver;
use serde::Serialize;
use serde_json::{Value, json};

use super::{AgentError, arm_parent_death_signal};

pub(crate) const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const LIST_TIMEOUT: Duration = Duration::from_secs(15);

pub(crate) struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(crate) struct LineTransport<T> {
    _child: ChildGuard,
    input: BufWriter<ChildStdin>,
    pub(crate) incoming: Receiver<Result<T, AgentError>>,
}

impl<T: Send + 'static> LineTransport<T> {
    pub(crate) fn spawn<F>(
        mut command: Command,
        spawn_error: &str,
        reader_thread_name: &str,
        eof_error: &'static str,
        mut decode: F,
    ) -> Result<Self, AgentError>
    where
        F: FnMut(&str) -> Result<Option<T>, AgentError> + Send + 'static,
    {
        arm_parent_death_signal(&mut command);
        let mut child = command.spawn().with_context(|| spawn_error.to_owned())?;
        let input = BufWriter::new(child.stdin.take().expect("piped agent stdin"));
        let output = child.stdout.take().expect("piped agent stdout");
        // Wrap the child immediately so a reader-thread spawn failure still reaps it.
        let child_guard = ChildGuard(child);
        let (sender, incoming) = async_channel::unbounded();
        thread::Builder::new()
            .name(reader_thread_name.into())
            .spawn(move || {
                let result = (|| -> Result<(), AgentError> {
                    let mut reader = BufReader::new(output);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        let read = reader.read_line(&mut line)?;
                        if read == 0 {
                            break;
                        }
                        if line.ends_with('\n') {
                            line.pop();
                            if line.ends_with('\r') {
                                line.pop();
                            }
                        }
                        if let Some(item) = decode(&line)?
                            && sender.send_blocking(Ok(item)).is_err()
                        {
                            return Ok(());
                        }
                    }
                    bail!("{eof_error}")
                })();
                if let Err(error) = result {
                    let _ = sender.send_blocking(Err(error));
                }
            })?;
        Ok(Self {
            _child: child_guard,
            input,
            incoming,
        })
    }

    pub(crate) fn write_json_line<S: Serialize>(&mut self, record: &S) -> Result<(), AgentError> {
        serde_json::to_writer(&mut self.input, record)?;
        self.input.write_all(b"\n")?;
        self.input.flush()?;
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) enum JsonRpcFrame {
    Response {
        id: u64,
        result: Result<Value, String>,
    },
    Notification {
        method: String,
        params: Value,
    },
    ServerRequest {
        id: Value,
        method: String,
        params: Value,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ServerReply {
    Result(Value),
    Error { code: i64, message: String },
}

pub(crate) fn parse_jsonrpc_frame(
    line: &str,
    agent_name: &str,
) -> Result<Option<JsonRpcFrame>, AgentError> {
    if line.trim().is_empty() {
        return Ok(None);
    }
    let mut value: Value = serde_json::from_str(line)
        .with_context(|| format!("{agent_name} returned an invalid JSON record"))?;
    let Some(map) = value.as_object_mut() else {
        bail!("{agent_name} returned a JSON-RPC record with neither method nor id");
    };
    let method = match map.remove("method") {
        Some(Value::String(method)) => Some(method),
        _ => None,
    };
    let id = map.remove("id").filter(|id| !id.is_null());
    let frame = match (method, id) {
        (Some(method), Some(id)) => JsonRpcFrame::ServerRequest {
            id,
            method,
            params: map.remove("params").unwrap_or(Value::Null),
        },
        (Some(method), None) => JsonRpcFrame::Notification {
            method,
            params: map.remove("params").unwrap_or(Value::Null),
        },
        (None, Some(id)) => {
            let id = id
                .as_u64()
                .ok_or_else(|| anyhow!("{agent_name} returned a non-numeric response id"))?;
            let result = if let Some(error) = map.remove("error").filter(|e| !e.is_null()) {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| error.to_string());
                Err(message)
            } else {
                Ok(map.remove("result").unwrap_or(Value::Null))
            };
            JsonRpcFrame::Response { id, result }
        }
        (None, None) => bail!("{agent_name} returned a JSON-RPC record with neither method nor id"),
    };
    Ok(Some(frame))
}

pub(crate) fn send_jsonrpc_request(
    transport: &mut LineTransport<JsonRpcFrame>,
    id: u64,
    method: &str,
    params: Value,
) -> Result<(), AgentError> {
    transport.write_json_line(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    }))
}

pub(crate) fn send_jsonrpc_notification(
    transport: &mut LineTransport<JsonRpcFrame>,
    method: &str,
    params: Option<Value>,
) -> Result<(), AgentError> {
    let payload = match params {
        Some(params) => json!({ "jsonrpc": "2.0", "method": method, "params": params }),
        None => json!({ "jsonrpc": "2.0", "method": method }),
    };
    transport.write_json_line(&payload)
}

pub(crate) fn send_jsonrpc_reply(
    transport: &mut LineTransport<JsonRpcFrame>,
    id: Value,
    reply: ServerReply,
) -> Result<(), AgentError> {
    let payload = match reply {
        ServerReply::Result(result) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }),
        ServerReply::Error { code, message } => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
            },
        }),
    };
    transport.write_json_line(&payload)
}
