//! The JSON-RPC client that runs an agent process, for the agents that
//! speak JSON-RPC over stdio, one message per line: those behind `acp` and
//! Codex's app-server.

use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use anyhow::{Result, anyhow, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::agent::stderr_tail;

/// `T` from a result or params.
pub fn parse<T: DeserializeOwned>(v: Value) -> Result<T> {
    Ok(serde_json::from_value(v)?)
}

/// A JSON-RPC request id. The client's are numbers. An agent's may be
/// numbers too, counted on their own: a message with a method is a
/// request, whatever its id.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Number(u64),
    String(String),
}

impl std::fmt::Display for RequestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RequestId::Number(n) => write!(f, "{n}"),
            RequestId::String(s) => f.write_str(s),
        }
    }
}

/// A message the agent writes, one per line.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Incoming {
    /// A request the agent makes of the client.
    Request(Request),
    /// The answer to one of the client's requests.
    Response(Response),
    /// A notification, such as `session/update` or one of the agent's
    /// own.
    Notification(Notification),
}

#[derive(Debug, Deserialize)]
pub struct Request {
    pub id: RequestId,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// A response; its id is matched against the client's requests, whatever
/// its shape.
#[derive(Debug, Deserialize)]
pub struct Response {
    pub id: RequestId,
    #[serde(default)]
    pub result: Value,
    #[serde(default)]
    pub error: Option<RpcError>,
}

#[derive(Debug, Deserialize)]
pub struct Notification {
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Deserialize)]
pub struct RpcError {
    #[serde(default)]
    pub message: String,
}

/// An agent process's stdin, shared by the turn and the tasks that
/// answer its requests.
pub struct Peer {
    writer: mpsc::UnboundedSender<Value>,
    /// The next request id.
    next: AtomicU64,
}

impl Peer {
    /// Sends one JSON message.
    pub fn send(&self, message: Value) {
        let _ = self.writer.send(message);
    }

    /// Sends a request and returns its id.
    pub fn request(&self, method: &str, params: Value) -> u64 {
        let id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        id
    }

    /// Sends a notification.
    pub fn notify(&self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Answers a request the agent made.
    pub fn respond(&self, id: &RequestId, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    /// Answers a request the agent made with an error.
    pub fn respond_error(&self, id: &RequestId, code: i64, message: &str) {
        self.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message},
        }));
    }
}

/// A running agent: its stdin behind a writer task, its stdout as
/// parsed messages and its stderr's tail.
pub struct Rpc {
    /// What errors call the agent.
    name: &'static str,
    child: tokio::process::Child,
    pub peer: Arc<Peer>,
    incoming: mpsc::UnboundedReceiver<Incoming>,
    stderr: tokio::task::JoinHandle<String>,
    /// Closes stdin.
    close: oneshot::Sender<()>,
}

impl Rpc {
    /// Starts `cmd`, the agent `name` with its stdio
    /// piped.
    pub fn spawn(mut cmd: tokio::process::Command, name: &'static str) -> std::io::Result<Rpc> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let stderr = stderr_tail(child.stderr.take().unwrap());
        let mut stdin = child.stdin.take().unwrap();
        let (writer, mut write_rx) = mpsc::unbounded_channel::<Value>();
        let (close, closed) = oneshot::channel::<()>();
        tokio::spawn(async move {
            let mut closed = std::pin::pin!(closed);
            loop {
                tokio::select! {
                    m = write_rx.recv() => {
                        let Some(m) = m else { return };
                        if stdin.write_all(format!("{m}\n").as_bytes()).await.is_err() {
                            return;
                        }
                    }
                    _ = &mut closed => return,
                }
            }
        });
        let stdout = child.stdout.take().unwrap();
        let (tx, incoming) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                match serde_json::from_str::<Incoming>(&line) {
                    Ok(m) => {
                        if tx.send(m).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        tracing::warn!("{name} wrote a line that isn't JSON-RPC ({e}): {line}")
                    }
                }
            }
        });
        Ok(Rpc {
            name,
            child,
            peer: Arc::new(Peer {
                writer,
                next: AtomicU64::new(0),
            }),
            incoming,
            stderr,
            close,
        })
    }

    /// Sends `method` and returns its result. Requests the agent makes
    /// meanwhile are declined, and anything else is dropped.
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.call_with(method, params, decline).await
    }

    /// Sends `method` and returns its result; whatever else arrives
    /// meanwhile goes to `other`.
    pub async fn call_with(
        &mut self,
        method: &str,
        params: Value,
        mut other: impl FnMut(&Arc<Peer>, Incoming) -> Result<()>,
    ) -> Result<Value> {
        let id = self.peer.request(method, params);
        while let Some(m) = self.incoming.recv().await {
            match m {
                Incoming::Response(r) if r.id == RequestId::Number(id) => {
                    return match r.error {
                        Some(e) if e.message.is_empty() => Err(anyhow!("{method} failed")),
                        Some(e) => Err(anyhow!("{method}: {}", e.message)),
                        None => Ok(r.result),
                    };
                }
                m => other(&self.peer, m)?,
            }
        }
        bail!("{} closed its stdout", self.name)
    }

    /// The next message the agent sends; `None` once its stdout closed.
    pub async fn next(&mut self) -> Option<Incoming> {
        self.incoming.recv().await
    }

    /// Kills the agent; returns its stderr's tail.
    pub async fn kill(mut self) -> String {
        let _ = self.child.kill().await;
        self.stderr.await.unwrap_or_default()
    }

    /// Closes stdin, which lets the agent exit on its own, and kills it
    /// if it doesn't in time; returns how it exited and its stderr's tail.
    pub async fn close(mut self) -> Result<(std::process::ExitStatus, String)> {
        let _ = self.close.send(());
        let exit = tokio::select! {
            s = self.child.wait() => s?,
            _ = tokio::time::sleep(crate::agent::STOP_TIMEOUT) => {
                let _ = self.child.kill().await;
                self.child.wait().await?
            }
        };
        Ok((exit, self.stderr.await.unwrap_or_default()))
    }
}

/// Declines whatever the agent asks while nothing else answers it.
fn decline(peer: &Arc<Peer>, m: Incoming) -> Result<()> {
    if let Incoming::Request(r) = m {
        peer.respond_error(&r.id, -32601, "unknown method");
    }
    Ok(())
}
