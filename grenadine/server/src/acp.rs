//! The client for agents that speak the Agent Client Protocol (ACP),
//! like `devin acp`. Every prompt runs one such process that speaks
//! JSON-RPC 2.0, one message per line: the session is created or resumed
//! (which replays its updates), the mode and model are set, and
//! `session/prompt` streams `session/update` notifications until its
//! response ends the turn. Tool uses that need the user arrive as
//! `session/request_permission` and `elicitation/create` requests, which
//! the page answers through the same approval flow as Claude's. What the
//! agents do differently is each one's `Dialect`.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::Path;
#[cfg(test)]
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use futures::future::BoxFuture;
use grenadine_core::api::{
    AgentBackend, AgentEventKind, AgentModelInfo, AgentSession, AgentStatus, ApprovalKind,
    ApprovalOption, PermissionMode, SessionKind,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

use crate::agent::{
    Budget, Decision, JobSpec, JobTools, Stopper, Turn, TurnSink, await_approval,
    await_approval_of, backend_command, queue_next, set_turn_mode, stderr_tail,
};
use crate::mcp::ALLOWED_TOOLS;
use crate::sync::State;

/// The `initialize` params: the ACP version and that the client can't
/// read or write files, has no terminal, and answers form elicitations.
fn initialize_params() -> Value {
    json!({
        "protocolVersion": 1,
        "clientCapabilities": {
            "fs": {"readTextFile": false, "writeTextFile": false},
            "terminal": false,
            "elicitation": {"form": {}},
        }
    })
}

/// What the agents that speak ACP do differently: how each names its
/// tools, reports what it spent and presents its plans.
pub trait Dialect: Send + Sync {
    /// The backend it is.
    fn backend(&self) -> AgentBackend;

    /// What errors and logs call the agent, e.g. "devin".
    fn name(&self) -> &'static str;

    /// The subagent a message's `_meta` says it's about, by its id; `None`
    /// for the session's own agent.
    fn subagent<'a>(&self, meta: &'a Value) -> Option<&'a str>;

    /// The transcript's name for a tool call, e.g. "Bash".
    fn tool_name(&self, call: &ToolCall) -> String;

    /// The transcript's input for a call of the tool `name`, from the
    /// call's `rawInput` and `_meta`.
    fn tool_input(&self, name: &str, raw_input: &Value, meta: &Value) -> Value;

    /// What the agent has spent so far, in the backend's cost unit, if a
    /// `usage_update`'s `_meta` says.
    fn spent(&self, usage_meta: &Value) -> Option<f64>;

    /// What the whole turn cost, subagents included, if `n` is the
    /// session's own agent saying so.
    fn turn_cost(&self, n: &Notification) -> Option<f64>;

    /// The permission rule a permission request's `_meta` says it falls
    /// under.
    fn permission_rule<'a>(&self, meta: &'a Value) -> Option<&'a str>;

    /// The command a permission request's `_meta` says the user could
    /// edit before it runs.
    fn editable_command(&self, meta: &Value) -> Option<String>;

    /// The `optionId` a plan approved to go on in `mode` picks, and a
    /// mode to switch to after the answer when the agent offers no option
    /// for it.
    fn plan_option(
        &self,
        mode: &PermissionMode,
        options: &[ApprovalOption],
    ) -> Option<(String, Option<PermissionMode>)>;

    /// Whether the agent ends its prompt once it has presented a plan and
    /// waits for the next prompt to approve it, rather than asking in a
    /// permission request. The turn then asks the user itself, and goes on
    /// with their answer as its next prompt.
    fn plans_end_prompts(&self) -> bool {
        false
    }

    /// The tool call an elicitation's `_meta` says it asks for, when the
    /// request itself doesn't.
    fn elicitation_tool_call<'a>(&self, meta: &'a Value) -> Option<&'a str>;

    /// An elicitation's `content`: the user's `answers`, which are keyed
    /// by each question's text, in the shape its `requestedSchema` asks
    /// for. None when the form has no place for one of them; the request
    /// is then declined, so the agent asks again in text.
    fn elicitation_content(
        &self,
        schema: &Value,
        answers: &BTreeMap<String, Vec<String>>,
    ) -> Option<serde_json::Map<String, Value>>;

    /// The `_meta` of `session/new` and `session/load` that tells the
    /// agent the turn's `notes`. Without one, the notes are the prompt's
    /// first block.
    fn session_meta(&self, _notes: &[String]) -> Option<Value> {
        None
    }

    /// The model the session runs on, from the answer to `session/new` or
    /// `session/load`.
    fn current_model(&self, result: &Value) -> Option<String>;

    /// The request, as its method and params, that has `session` run on
    /// `model`.
    fn set_model(&self, session: &str, model: &str) -> (&'static str, Value);

    /// The model the session runs on now, from `set_model`'s answer.
    fn model_set(&self, result: &Value, requested: &str) -> Option<String>;

    /// What a prompt cost, in the backend's cost unit, if the answer to
    /// `session/prompt` says.
    fn prompt_cost(&self, _result: &Value) -> Option<f64> {
        None
    }

    /// Removes `session` of the agent `exe` from the user's history; `rpc`
    /// is the process that ran it.
    fn forget<'a>(&'a self, rpc: &'a mut Rpc, exe: &'a Path, session: &'a str)
    -> BoxFuture<'a, ()>;

    /// Extra arguments passed after `acp` when starting an interactive or
    /// auto-review turn in `worktree`. Background jobs don't receive them.
    fn turn_args(&self, _worktree: &Path) -> Vec<OsString> {
        Vec::new()
    }

    /// Whether a permission request for `tool_name` with the non-null raw
    /// inputs seen so far should be answered automatically with `AllowOnce`
    /// while the turn is in `mode`.
    fn auto_allow_in_mode(
        &self,
        _mode: &PermissionMode,
        _tool_name: &str,
        _raw_inputs: &[&Value],
    ) -> bool {
        false
    }

    /// The mode background jobs run in: one that asks before it changes
    /// anything.
    fn job_mode(&self) -> &'static str;

    /// What a background job may spend of `budget`, and the unit's name.
    fn job_budget(&self, budget: &Budget) -> (f64, &'static str);
}

/// A JSON-RPC request id. The client's are numbers and the agents' are
/// strings, so they can't collide.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum RequestId {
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
enum Incoming {
    /// A request the agent makes of the client.
    Request(Request),
    /// The answer to one of the client's requests.
    Response(Response),
    /// A notification, such as `session/update` or one of the agent's
    /// own.
    Notification(Notification),
}

#[derive(Debug, Deserialize)]
struct Request {
    id: RequestId,
    method: String,
    #[serde(default)]
    params: Value,
}

/// A response; its id is matched against the client's requests, whatever
/// its shape.
#[derive(Debug, Deserialize)]
struct Response {
    id: RequestId,
    #[serde(default)]
    result: Value,
    #[serde(default)]
    error: Option<RpcError>,
}

#[derive(Debug, Deserialize)]
pub struct Notification {
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Deserialize)]
struct RpcError {
    #[serde(default)]
    message: String,
}

/// `T`, or its default for `null`.
fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// A count that may come as any JSON number.
fn count<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    Ok(Option::<f64>::deserialize(d)?.map(|n| n as u64))
}

/// `T` from a result or params.
fn parse<T: DeserializeOwned>(v: Value) -> Result<T> {
    Ok(serde_json::from_value(v)?)
}

/// A `session/update` notification's params.
#[derive(Debug, Deserialize)]
struct SessionNotification {
    update: SessionUpdate,
}

/// What a `session/update` reports. `_meta` holds the agent's own
/// extensions.
#[derive(Debug, Deserialize)]
#[serde(tag = "sessionUpdate", rename_all = "snake_case")]
enum SessionUpdate {
    AgentMessageChunk {
        content: ContentBlock,
        #[serde(rename = "_meta", default)]
        meta: Value,
    },
    AgentThoughtChunk {
        content: ContentBlock,
        #[serde(rename = "_meta", default)]
        meta: Value,
    },
    ToolCall(ToolCall),
    ToolCallUpdate(ToolCallUpdate),
    UsageUpdate(UsageUpdate),
    /// The commands a prompt can start with, which ACP agents send
    /// whenever they change.
    #[serde(rename_all = "camelCase")]
    AvailableCommandsUpdate {
        available_commands: Vec<AvailableCommand>,
    },
    /// The mode the session runs in now. ACP agents send it when they
    /// switch modes on their own, and may also send it after a
    /// `session/set_mode`.
    #[serde(rename_all = "camelCase")]
    CurrentModeUpdate {
        current_mode_id: String,
        #[serde(rename = "_meta", default)]
        meta: Value,
    },
    /// Plans and whatever else the transcript doesn't show.
    #[serde(other)]
    Other,
}

impl SessionUpdate {
    fn meta(&self) -> Option<&Value> {
        match self {
            SessionUpdate::AgentMessageChunk { meta, .. }
            | SessionUpdate::AgentThoughtChunk { meta, .. }
            | SessionUpdate::CurrentModeUpdate { meta, .. } => Some(meta),
            SessionUpdate::ToolCall(c) => Some(&c.meta),
            SessionUpdate::ToolCallUpdate(u) => Some(&u.meta),
            SessionUpdate::UsageUpdate(u) => Some(&u.meta),
            SessionUpdate::AvailableCommandsUpdate { .. } | SessionUpdate::Other => None,
        }
    }

    /// The subagent the update is about, by its id; `None` for the
    /// session's own agent.
    fn subagent(&self, dialect: &dyn Dialect) -> Option<&str> {
        self.meta().and_then(|m| dialect.subagent(m))
    }
}

/// One of `available_commands_update`'s commands.
#[derive(Debug, Deserialize)]
struct AvailableCommand {
    name: String,
}

/// A piece of content; only text is shown.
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
pub struct ToolCall {
    pub tool_call_id: String,
    /// What the agent calls the tool, if it says so outside of `_meta`.
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub raw_input: Value,
    #[serde(rename = "_meta", default)]
    pub meta: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ToolCallUpdate {
    tool_call_id: String,
    #[serde(default)]
    status: Option<ToolCallStatus>,
    /// The call's input, when the update changes it.
    #[serde(default)]
    raw_input: Value,
    #[serde(default, deserialize_with = "null_default")]
    content: Vec<ToolCallContent>,
    #[serde(rename = "_meta", default)]
    meta: Value,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ToolCallStatus {
    Completed,
    Failed,
    /// Pending, in progress, or one ACP adds.
    #[serde(other)]
    Other,
}

/// What a tool call produced; only content is shown, not diffs.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ToolCallContent {
    Content {
        content: ContentBlock,
    },
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct UsageUpdate {
    #[serde(default, deserialize_with = "count")]
    used: Option<u64>,
    #[serde(default, deserialize_with = "count")]
    size: Option<u64>,
    #[serde(rename = "_meta", default)]
    meta: Value,
}

/// The answer to `session/new`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewSessionResponse {
    session_id: String,
    /// Read leniently: only the model option matters, and the others may
    /// come in shapes this doesn't know.
    #[serde(default, deserialize_with = "null_default")]
    config_options: Vec<Value>,
}

/// A model the `model` config option offers.
#[derive(Debug, Deserialize)]
struct ConfigValue {
    value: String,
    name: String,
    #[serde(default)]
    description: Option<String>,
}

/// The `model` config option among a session answer's.
fn model_option(options: &[Value]) -> Option<&Value> {
    options
        .iter()
        .find(|o| o.get("id").and_then(Value::as_str) == Some("model"))
}

/// The models the session's `model` config option offers; entries that
/// aren't models are skipped, and grouped ones are taken out of their
/// groups.
fn models(options: &[Value]) -> Vec<AgentModelInfo> {
    fn entries<'a>(options: &'a Value, out: &mut Vec<&'a Value>) {
        for o in options.as_array().into_iter().flatten() {
            match o.get("options") {
                Some(group) => entries(group, out),
                None => out.push(o),
            }
        }
    }
    let mut found = Vec::new();
    if let Some(o) = model_option(options).and_then(|o| o.get("options")) {
        entries(o, &mut found);
    }
    found
        .into_iter()
        .filter_map(|m| serde_json::from_value::<ConfigValue>(m.clone()).ok())
        .map(|m| AgentModelInfo {
            value: m.value,
            display_name: m.name,
            description: m.description.unwrap_or_default(),
        })
        .collect()
}

/// The model the session's `model` config option is set to.
fn current_model(options: &[Value]) -> Option<String> {
    model_option(options)?
        .get("currentValue")?
        .as_str()
        .map(str::to_owned)
}

/// The model the `model` config option is set to in an answer that has
/// the session's `configOptions`; `None` for one without them.
pub fn config_model(result: &Value) -> Option<String> {
    current_model(result.get("configOptions")?.as_array()?)
}

/// The answer to `session/prompt`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptResponse {
    stop_reason: String,
}

/// A `session/request_permission` request's params.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionRequest {
    tool_call: PermissionToolCall,
    options: Vec<PermissionOption>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionToolCall {
    tool_call_id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    raw_input: Value,
    #[serde(rename = "_meta", default)]
    meta: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionOption {
    option_id: String,
    name: String,
    kind: ApprovalKind,
}

/// An `elicitation/create` request's params: a form whose properties are
/// the questions.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Elicitation {
    /// The tool call it asks for.
    #[serde(default)]
    tool_call_id: Option<String>,
    #[serde(default)]
    requested_schema: Value,
    #[serde(rename = "_meta", default)]
    meta: Value,
}

/// An agent process's stdin, shared by the turn and the tasks that
/// answer its requests.
struct Acp {
    writer: mpsc::UnboundedSender<Value>,
    /// The next request id.
    next: AtomicU64,
}

impl Acp {
    /// Sends one JSON message.
    fn send(&self, message: Value) {
        let _ = self.writer.send(message);
    }

    /// Sends a request and returns its id.
    fn request(&self, method: &str, params: Value) -> u64 {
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
    fn notify(&self, method: &str, params: Value) {
        self.send(json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Answers a request the agent made.
    fn respond(&self, id: &RequestId, result: Value) {
        self.send(json!({"jsonrpc": "2.0", "id": id, "result": result}));
    }

    /// Answers a request the agent made with an error.
    fn respond_error(&self, id: &RequestId, code: i64, message: &str) {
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
    acp: Arc<Acp>,
    incoming: mpsc::UnboundedReceiver<Incoming>,
    stderr: tokio::task::JoinHandle<String>,
    /// Closes stdin.
    close: oneshot::Sender<()>,
}

impl Rpc {
    /// Starts `cmd`, the agent `name` as an ACP server, with its stdio
    /// piped.
    fn spawn(mut cmd: tokio::process::Command, name: &'static str) -> std::io::Result<Rpc> {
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
            acp: Arc::new(Acp {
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
    async fn call_with(
        &mut self,
        method: &str,
        params: Value,
        mut other: impl FnMut(&Arc<Acp>, Incoming) -> Result<()>,
    ) -> Result<Value> {
        let id = self.acp.request(method, params);
        while let Some(m) = self.incoming.recv().await {
            match m {
                Incoming::Response(r) if r.id == RequestId::Number(id) => {
                    return match r.error {
                        Some(e) if e.message.is_empty() => Err(anyhow!("{method} failed")),
                        Some(e) => Err(anyhow!("{method}: {}", e.message)),
                        None => Ok(r.result),
                    };
                }
                m => other(&self.acp, m)?,
            }
        }
        bail!("{} closed its stdout", self.name)
    }

    /// The next message the agent sends; `None` once its stdout closed.
    async fn next(&mut self) -> Option<Incoming> {
        self.incoming.recv().await
    }

    /// Kills the agent; returns its stderr's tail.
    async fn kill(mut self) -> String {
        let _ = self.child.kill().await;
        self.stderr.await.unwrap_or_default()
    }

    /// Closes stdin, which lets the agent exit on its own, and kills it
    /// if it doesn't in time; returns how it exited and its stderr's tail.
    async fn close(mut self) -> Result<(std::process::ExitStatus, String)> {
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
fn decline(acp: &Arc<Acp>, m: Incoming) -> Result<()> {
    if let Incoming::Request(r) = m {
        acp.respond_error(&r.id, -32601, "unknown method");
    }
    Ok(())
}

/// How long a turn with subagents waits for the turn's whole cost after
/// the prompt's answer.
const TURN_COST_WAIT: Duration = Duration::from_millis(500);

/// How long listing the models may take.
const LIST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a throwaway session gets to be removed from the history.
pub const FORGET_TIMEOUT: Duration = Duration::from_secs(5);

/// The models the agent offers, from a throwaway session's model config
/// option; the session is deleted again so it doesn't stay in the user's
/// history.
pub async fn list_models(dialect: &dyn Dialect, exe: &Path) -> Result<Vec<AgentModelInfo>> {
    list_models_within(dialect, exe, LIST_TIMEOUT).await
}

/// `list_models`, giving up after `timeout`.
async fn list_models_within(
    dialect: &dyn Dialect,
    exe: &Path,
    timeout: Duration,
) -> Result<Vec<AgentModelInfo>> {
    // It goes away with the listing, however that ends.
    let dir = crate::agent::private_dir().with_context(|| {
        format!(
            "can't create a directory for listing {}'s models",
            dialect.backend().label()
        )
    })?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("acp").current_dir(dir.path());
    let mut rpc =
        Rpc::spawn(cmd, dialect.name()).with_context(|| format!("running {}", exe.display()))?;
    let mut session = None;
    let listed = tokio::time::timeout(timeout, async {
        rpc.call("initialize", initialize_params()).await?;
        let result = rpc
            .call("session/new", json!({"cwd": dir.path(), "mcpServers": []}))
            .await?;
        let created: NewSessionResponse = parse(result)?;
        session = Some(created.session_id);
        Ok(models(&created.config_options))
    })
    .await;
    // The session only existed to ask; it doesn't belong in the user's
    // history, whether or not the listing worked. An error here doesn't
    // fail the listing.
    if let Some(session) = session {
        dialect.forget(&mut rpc, exe, &session).await;
    }
    let listed = listed
        .map_err(|_| anyhow!("{} didn't list its models in time", dialect.name()))
        .and_then(|r| r);
    match listed {
        Ok(models) => Ok(models),
        // What the agent said explains it, e.g. that the user isn't logged
        // in.
        Err(e) => {
            let stderr = rpc.kill().await;
            if stderr.is_empty() {
                Err(e)
            } else {
                Err(anyhow!("{e:#}:\n{stderr}"))
            }
        }
    }
}

/// What the turn remembers of a tool call: the transcript's name and
/// input for it, every non-null raw input reported for it, and the text
/// its updates have reported.
#[derive(Clone, Default)]
struct Tool {
    name: String,
    /// What the agent calls the call, e.g. "Ran echo".
    title: Option<String>,
    input: Value,
    raw_inputs: Vec<Value>,
    content: String,
}

/// The turn's tool calls by their ids, shared with the tasks that answer
/// the requests about them.
type Tools = Arc<Mutex<HashMap<String, Tool>>>;

/// The permission mode a turn runs in, shared with the tasks that answer
/// the agent's permission requests.
type SharedMode = Arc<Mutex<TurnMode>>;

/// The permission mode a turn is currently running in, and whether a plan
/// approval is still settling it.
#[derive(Debug)]
struct TurnMode {
    /// The mode permission requests are judged in, the same as
    /// `turn_settings` has.
    mode: PermissionMode,
    /// The mode the agent runs in. It differs from `mode` once the agent
    /// switched on its own to one that `AgentBackend::only_user_picks`.
    agent: PermissionMode,
    /// The id of the follow-up `session/set_mode` that `permission` sent
    /// after approving an `ExitPlanMode` request, until it's answered.
    /// Until then, the modes the agent reports are the approval's own
    /// steps (e.g. Devin applying `plan_accept_edits` on the way to
    /// `smart`), not changes of the agent's own.
    settling: Option<u64>,
}

impl TurnMode {
    /// Goes on in `mode`, which the user picked.
    fn pick(&mut self, mode: PermissionMode) {
        self.agent = mode.clone();
        self.mode = mode;
    }
}

/// The events a `session/update` means for the transcript, tracked across
/// a turn.
struct Updates {
    dialect: &'static dyn Dialect,
    /// The agent's answer so far, flushed as one Text when something else
    /// happens.
    text: String,
    /// The agent's thinking so far, flushed as one Thinking when the
    /// answer or something else follows it.
    thought: String,
    tools: Tools,
    /// The turn process's running cost, from the root's latest usage; it
    /// leaves out what subagents spent.
    spent: Option<f64>,
    /// The turn's whole cost as the agent reported it, which counts the
    /// subagents too.
    turn_cost: Option<f64>,
    /// Whether a subagent has reported anything.
    subagents: bool,
    /// What the turn's prompts cost, for an agent that says with each
    /// prompt's answer.
    prompted: Option<f64>,
    /// The latest plan of an agent that ends its prompt to have it
    /// approved, until the turn has asked the user about it or the agent
    /// has called another tool.
    plan: Option<Plan>,
}

/// A plan the agent presented: the tool call that carries it and that
/// call's input.
struct Plan {
    tool_call: String,
    input: Value,
}

impl Updates {
    fn new(dialect: &'static dyn Dialect) -> Updates {
        Updates {
            dialect,
            text: String::new(),
            thought: String::new(),
            tools: Tools::default(),
            spent: None,
            turn_cost: None,
            subagents: false,
            prompted: None,
            plan: None,
        }
    }

    /// What the turn has cost so far: the agent's total for the turn
    /// once it came, else the root's, and never less than the root's.
    fn total(&self) -> Option<f64> {
        let running = match (self.turn_cost, self.spent) {
            (Some(s), Some(a)) => Some(s.max(a)),
            (s, a) => s.or(a),
        };
        match (running, self.prompted) {
            (Some(r), Some(p)) => Some(r + p),
            (r, p) => r.or(p),
        }
    }

    /// Ends the thinking and answer in progress; the `Thinking` and
    /// `Text` events for whatever they hold. Only one can hold anything,
    /// since each flush ends both.
    fn flush(&mut self) -> Vec<AgentEventKind> {
        let mut events = Vec::new();
        if !self.thought.is_empty() {
            events.push(AgentEventKind::Thinking(std::mem::take(&mut self.thought)));
        }
        if !self.text.is_empty() {
            events.push(AgentEventKind::Text(std::mem::take(&mut self.text)));
        }
        events
    }

    /// The events one `session/update` means; updates of subagents are
    /// skipped, except their tool calls, which name the subagent.
    fn update(&mut self, u: &SessionUpdate) -> Vec<AgentEventKind> {
        let parent = u.subagent(self.dialect);
        self.subagents |= parent.is_some();
        if parent.is_some() && !matches!(u, SessionUpdate::ToolCall(_)) {
            return Vec::new();
        }
        match u {
            SessionUpdate::AgentMessageChunk {
                content: ContentBlock::Text { text },
                ..
            } => {
                // An answer after thinking ends the thought in progress.
                let mut events = if self.thought.is_empty() {
                    Vec::new()
                } else {
                    vec![AgentEventKind::Thinking(std::mem::take(&mut self.thought))]
                };
                self.text += text;
                events.push(AgentEventKind::TextDelta(text.clone()));
                events
            }
            SessionUpdate::AgentThoughtChunk {
                content: ContentBlock::Text { text },
                ..
            } => {
                // Thinking after an answer ends the answer in progress.
                let mut events = if self.text.is_empty() {
                    Vec::new()
                } else {
                    vec![AgentEventKind::Text(std::mem::take(&mut self.text))]
                };
                self.thought += text;
                events.push(AgentEventKind::ThinkingDelta(text.clone()));
                events
            }
            SessionUpdate::ToolCall(call) => {
                let name = self.dialect.tool_name(call);
                let input = self.dialect.tool_input(&name, &call.raw_input, &call.meta);
                // A subagent's calls never get updates.
                if parent.is_none() {
                    // A plan the agent goes on past isn't waiting for
                    // approval anymore.
                    if self.dialect.plans_end_prompts() {
                        self.plan = (name == PLAN).then(|| Plan {
                            tool_call: call.tool_call_id.clone(),
                            input: input.clone(),
                        });
                    }
                    self.tools.lock().unwrap().insert(
                        call.tool_call_id.clone(),
                        Tool {
                            name: name.clone(),
                            title: call.title.clone(),
                            input: input.clone(),
                            raw_inputs: (!call.raw_input.is_null())
                                .then(|| call.raw_input.clone())
                                .into_iter()
                                .collect(),
                            content: String::new(),
                        },
                    );
                }
                // A subagent's call doesn't end the root's answer.
                let text = if parent.is_none() {
                    self.flush()
                } else {
                    Vec::new()
                };
                text.into_iter()
                    .chain([AgentEventKind::ToolUse {
                        id: call.tool_call_id.clone(),
                        name,
                        input: input.to_string(),
                        parent: parent.map(str::to_owned),
                    }])
                    .collect()
            }
            SessionUpdate::ToolCallUpdate(update) => {
                let mut events = self.flush();
                let mut tools = self.tools.lock().unwrap();
                let Some(tool) = tools.get_mut(&update.tool_call_id) else {
                    return events;
                };
                if !update.raw_input.is_null() {
                    tool.raw_inputs.push(update.raw_input.clone());
                }
                // An agent may repeat the full output across updates, so
                // the latest non-empty text wins over accumulation.
                let text = update
                    .content
                    .iter()
                    .filter_map(|c| match c {
                        ToolCallContent::Content {
                            content: ContentBlock::Text { text },
                        } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    tool.content = text;
                }
                if let Some(status @ (ToolCallStatus::Completed | ToolCallStatus::Failed)) =
                    &update.status
                {
                    events.push(AgentEventKind::ToolResult {
                        id: update.tool_call_id.clone(),
                        content: tool.content.clone(),
                        is_error: *status == ToolCallStatus::Failed,
                        patch: Vec::new(),
                        images: Vec::new(),
                    });
                }
                events
            }
            SessionUpdate::UsageUpdate(usage) => {
                self.spent = self.dialect.spent(&usage.meta);
                vec![AgentEventKind::Usage {
                    tokens: usage.used,
                    window: usage.size,
                }]
            }
            SessionUpdate::AgentMessageChunk { .. }
            | SessionUpdate::AgentThoughtChunk { .. }
            | SessionUpdate::AvailableCommandsUpdate { .. }
            | SessionUpdate::CurrentModeUpdate { .. }
            | SessionUpdate::Other => Vec::new(),
        }
    }
}

/// What a turn tracks while it talks to the agent.
struct TurnCtx<'a, 'b> {
    dialect: &'static dyn Dialect,
    state: &'b Arc<State>,
    id: &'b str,
    sink: &'b mut TurnSink<'a>,
    /// The update→event mapping's state.
    updates: Updates,
    /// The tasks that answer the agent's requests, and the one that stops
    /// the turn when the server shuts down; they end with the turn.
    tasks: JoinSet<()>,
    /// While a `session/load` replays the conversation, its updates are
    /// discarded.
    loading: bool,
    /// Whether the agent has answered the turn's first
    /// `session/set_mode`. The modes it reports before that are the ones
    /// a `session/load` replays or the one its session starts in, not
    /// changes of its own.
    mode_set: bool,
    /// The agent's session id, once session/new or session/load has
    /// answered.
    session: Option<String>,
    /// The permission mode the turn is currently running in. It follows
    /// the agent's `current_mode_update`s, so a turn whose agent leaves
    /// plan mode on its own stops auto-allowing what
    /// `Dialect::auto_allow_in_mode` allows there. An agent that enters a
    /// mode that `AgentBackend::only_user_picks` leaves it as it was. It
    /// also follows the `session/set_mode` that `run_turn` sends when a
    /// plan ends the prompt and the mode `permission` approves an
    /// `ExitPlanMode` request in, which is why it's shared with those
    /// tasks.
    mode: SharedMode,
}

impl TurnCtx<'_, '_> {
    /// Takes what the agent sent while the turn waited for a response.
    fn handle(&mut self, acp: &Arc<Acp>, m: Incoming) -> Result<()> {
        match m {
            Incoming::Notification(n) if n.method == "session/update" => {
                let n = match serde_json::from_value::<SessionNotification>(n.params) {
                    Ok(n) => n,
                    Err(e) => {
                        tracing::warn!("agent {}: an update that doesn't parse: {e}", self.id);
                        return Ok(());
                    }
                };
                // The commands count even while a load replays the
                // conversation, which is when the agent may send them.
                if let SessionUpdate::AvailableCommandsUpdate { available_commands } = &n.update {
                    let mut names: Vec<String> =
                        available_commands.iter().map(|c| c.name.clone()).collect();
                    names.sort();
                    names.dedup();
                    self.sink.commands(self.dialect.backend(), &names)?;
                } else if let SessionUpdate::CurrentModeUpdate {
                    current_mode_id, ..
                } = &n.update
                {
                    // A subagent's mode isn't the session's.
                    if n.update.subagent(self.dialect).is_some() {
                        return Ok(());
                    }
                    // Until the turn has set its mode, the agent may
                    // report the one its session starts in, or a load's
                    // replay the ones from before. A mode the turn is
                    // already in is Grenadine's own `set_mode` echoed, and
                    // while a plan approval settles, the agent reports
                    // the steps to the mode the user approved it in.
                    // A mode in which Grenadine asks less is only the
                    // user's to pick, so requests, handoffs and feedback
                    // go on by the mode from before.
                    let followed = !self
                        .dialect
                        .backend()
                        .only_user_picks(current_mode_id.as_str());
                    let changed = {
                        let mut m = self.mode.lock().unwrap();
                        let changed = self.mode_set
                            && m.settling.is_none()
                            && current_mode_id != m.agent.as_str();
                        if changed {
                            m.agent = PermissionMode::new(current_mode_id.clone());
                            if followed {
                                m.mode = m.agent.clone();
                            }
                        }
                        changed.then(|| m.agent.clone())
                    };
                    if let Some(mode) = changed {
                        // What the agent wrote before it switched comes
                        // first in the transcript.
                        for e in self.updates.flush() {
                            self.sink.event(e)?;
                        }
                        if followed {
                            set_turn_mode(self.state, self.id, &mode);
                        }
                        self.sink.event(AgentEventKind::ModeChanged(mode))?;
                    }
                } else if !self.loading {
                    for e in self.updates.update(&n.update) {
                        self.sink.event(e)?;
                    }
                    self.bill()?;
                }
            }
            Incoming::Notification(n) => {
                if !self.loading
                    && let Some(cost) = self.dialect.turn_cost(&n)
                {
                    self.updates.turn_cost = Some(cost);
                    self.bill()?;
                }
            }
            Incoming::Request(r) => self.request(acp, r),
            // The answer to `permission`'s follow-up `set_mode` ends its
            // approval's settling; others nothing waits on are ignored.
            Incoming::Response(r) => {
                let mut m = self.mode.lock().unwrap();
                if m.settling.is_some_and(|s| r.id == RequestId::Number(s)) {
                    m.settling = None;
                }
            }
        }
        Ok(())
    }

    /// Bills what the turn has cost so far. Costs are billed as they're
    /// reported, so a turn that never ends pays for what it used too, and
    /// the agent's total for the turn only adds what the subagents spent.
    fn bill(&mut self) -> Result<()> {
        match self.updates.total() {
            Some(total) => self.sink.bill(total),
            None => Ok(()),
        }
    }

    /// Answers the request `r` the agent made, on a task of its own.
    fn request(&mut self, acp: &Arc<Acp>, r: Request) {
        let (dialect, acp, state, id, session, mode, tools) = (
            self.dialect,
            acp.clone(),
            self.state.clone(),
            self.id.to_owned(),
            self.session.clone(),
            self.mode.clone(),
            self.updates.tools.clone(),
        );
        match r.method.as_str() {
            "session/request_permission" => match parse::<PermissionRequest>(r.params) {
                Ok(p) => {
                    self.tasks.spawn(permission(
                        dialect, acp, state, id, session, mode, tools, r.id, p,
                    ));
                }
                Err(e) => acp.respond_error(&r.id, -32602, &format!("{e}")),
            },
            "elicitation/create" => match parse::<Elicitation>(r.params) {
                Ok(e) => {
                    self.tasks
                        .spawn(elicitation(dialect, acp, state, id, tools, r.id, e));
                }
                Err(e) => acp.respond_error(&r.id, -32602, &format!("{e}")),
            },
            _ => acp.respond_error(&r.id, -32601, "unknown method"),
        }
    }
}

/// Runs `t` as a turn of `session` on `exe`, an agent that speaks
/// `dialect`, and returns the status the session ends up in; `sink` gets
/// what the turn's output means for the transcript.
pub async fn turn(
    dialect: &'static dyn Dialect,
    exe: &Path,
    state: &Arc<State>,
    session: &AgentSession,
    t: Turn<'_>,
    mut sink: TurnSink<'_>,
) -> Result<AgentStatus> {
    let mut cmd = backend_command(state, session, exe);
    cmd.arg("acp");
    cmd.args(dialect.turn_args(Path::new(&session.worktree)));
    let mut rpc =
        Rpc::spawn(cmd, dialect.name()).with_context(|| format!("can't run {}", exe.display()))?;
    let (result, cost) = {
        let mut ctx = TurnCtx {
            dialect,
            state,
            id: &session.id,
            sink: &mut sink,
            updates: Updates::new(dialect),
            tasks: JoinSet::new(),
            loading: false,
            mode_set: false,
            session: None,
            mode: Arc::new(Mutex::new(TurnMode {
                mode: t.mode.clone(),
                agent: t.mode.clone(),
                settling: None,
            })),
        };
        let result = run_turn(&mut rpc, session, &t, &mut ctx).await;
        (result, ctx.updates.total())
    };
    // The turn is over; stdin closing lets the agent go on its own.
    let (exit, stderr) = rpc.close().await?;
    // What the agent said on its way out explains why it went, e.g. that
    // the user isn't logged in.
    let explain = |message: String| {
        if stderr.is_empty() {
            format!("{message} ({exit})")
        } else {
            format!("{message} ({exit}):\n{stderr}")
        }
    };
    let error = match result.map_err(|e| anyhow!(explain(format!("{e:#}"))))? {
        Prompted::No => None,
        Prompted::Stopped(reason) if reason == "end_turn" => Some(None),
        Prompted::Stopped(reason) => Some(Some(reason)),
        Prompted::Failed(e) => Some(Some(explain(format!("{e:#}")))),
    };
    if let Some(error) = error {
        sink.event(AgentEventKind::TurnEnded { error, cost })?;
    }
    sink.finish(|| explain(format!("{} didn't finish the turn", dialect.name())))
}

/// How a turn's prompt went.
enum Prompted {
    /// It didn't run, or it was cancelled; `TurnSink::finish` tells which.
    No,
    /// The agent answered it with this stop reason.
    Stopped(String),
    /// The agent went away, or answered with an error.
    Failed(anyhow::Error),
}

/// The handshake and the prompt of one turn.
async fn run_turn(
    rpc: &mut Rpc,
    session: &AgentSession,
    t: &Turn<'_>,
    ctx: &mut TurnCtx<'_, '_>,
) -> Result<Prompted> {
    let (dialect, state) = (ctx.dialect, ctx.state.clone());
    let id = &session.id;
    rpc.call_with("initialize", initialize_params(), |acp, m| {
        ctx.handle(acp, m)
    })
    .await?;
    let mcp = json!([{
        "type": "http",
        "name": "grenadine",
        "url": t.mcp_url,
        "headers": [],
    }]);
    // An agent that takes the notes with the session gets them here,
    // each turn's anew.
    let meta = dialect.session_meta(t.notes);
    let with_meta = |mut params: Value| {
        if let Some(meta) = &meta {
            params["_meta"] = meta.clone();
        }
        params
    };
    let (backend_session, mut model) = if let Some(backend) = state.db.backend_session(id)? {
        // Resuming replays the whole conversation as updates; the
        // transcript already has them.
        ctx.loading = true;
        let result = rpc
            .call_with(
                "session/load",
                with_meta(
                    json!({"sessionId": backend, "cwd": session.worktree, "mcpServers": mcp}),
                ),
                |acp, m| ctx.handle(acp, m),
            )
            .await?;
        ctx.loading = false;
        (backend, dialect.current_model(&result))
    } else {
        let result = rpc
            .call_with(
                "session/new",
                with_meta(json!({"cwd": session.worktree, "mcpServers": mcp})),
                |acp, m| ctx.handle(acp, m),
            )
            .await?;
        let model = dialect.current_model(&result);
        let created: NewSessionResponse = parse(result)?;
        (created.session_id, model)
    };
    ctx.session = Some(backend_session.clone());
    // Interrupts and shutdown now stop the turn with session/cancel; an
    // agent ignores one with nothing running, so stopping again is
    // harmless.
    // A wait for the user between two prompts ends with it too.
    let interrupt = Arc::new(tokio::sync::Notify::new());
    let stopper = {
        let (acp, backend_session) = (rpc.acp.clone(), backend_session.clone());
        let interrupt = interrupt.clone();
        Stopper::new(move || {
            acp.notify("session/cancel", json!({"sessionId": backend_session}));
            interrupt.notify_one();
        })
    };
    state.agents.set_stopper(id, stopper.clone());
    ctx.tasks.spawn({
        let state = state.clone();
        async move {
            state.shutdown.cancelled().await;
            stopper.stop();
        }
    });
    // An interrupt, or a shutdown, that came before the prompt started had
    // nothing to cancel, so the prompt doesn't start.
    let stopped = || state.agents.interrupted(id) || state.shutdown.is_cancelled();
    if stopped() {
        return Ok(Prompted::No);
    }
    rpc.call_with(
        "session/set_mode",
        json!({"sessionId": backend_session, "modeId": t.mode.as_str()}),
        |acp, m| ctx.handle(acp, m),
    )
    .await?;
    ctx.mode_set = true;
    if let Some(m) = t.model.as_deref().filter(|m| *m != "default") {
        let (method, params) = dialect.set_model(&backend_session, m);
        let result = rpc
            .call_with(method, params, |acp, m| ctx.handle(acp, m))
            .await?;
        model = dialect.model_set(&result, m).or(model);
    }
    ctx.sink.started(&backend_session, model)?;
    if stopped() {
        return Ok(Prompted::No);
    }

    // The prompt's blocks: the notes first, unless the session took them,
    // then the images, then what it's told about the attached files, then
    // the text.
    let mut blocks = Vec::new();
    if meta.is_none() && !t.notes.is_empty() {
        blocks.push(json!({"type": "text", "text": t.notes.join("\n\n")}));
    }
    for name in t.images {
        let bytes = tokio::fs::read(state.agents.images().join(id).join(name))
            .await
            .with_context(|| format!("can't read the image {name}"))?;
        blocks.push(json!({
            "type": "image",
            "mimeType": crate::agent::media_type(name).unwrap_or("image/png"),
            "data": base64::engine::general_purpose::STANDARD.encode(bytes),
        }));
    }
    if let Some(attached) = t.attached {
        blocks.push(json!({"type": "text", "text": attached}));
    }
    if !t.prompt.trim().is_empty() {
        blocks.push(json!({"type": "text", "text": t.prompt}));
    }
    let result = loop {
        let result = rpc
            .call_with(
                "session/prompt",
                json!({"sessionId": backend_session, "prompt": blocks}),
                |acp, m| ctx.handle(acp, m),
            )
            .await;
        if let Ok(r) = &result
            && let Some(cost) = dialect.prompt_cost(r)
        {
            ctx.updates.prompted = Some(ctx.updates.prompted.unwrap_or_default() + cost);
            ctx.bill()?;
        }
        // With subagents, only the agent's total has the turn's whole
        // cost, and it may come after the prompt's answer.
        if result.is_ok() && ctx.updates.subagents && ctx.updates.turn_cost.is_none() {
            let acp = rpc.acp.clone();
            let drained = tokio::time::timeout(TURN_COST_WAIT, async {
                while ctx.updates.turn_cost.is_none() {
                    match rpc.next().await {
                        Some(m) => ctx.handle(&acp, m)?,
                        None => break,
                    }
                }
                anyhow::Ok(())
            })
            .await;
            if let Ok(drained) = drained {
                drained?;
            }
        }
        for e in ctx.updates.flush() {
            ctx.sink.event(e)?;
        }
        // A plan the agent ended its prompt for is the user's to answer,
        // and their answer is the turn's next prompt.
        let ended = matches!(&result, Ok(r) if r["stopReason"] == "end_turn");
        let Some(plan) = ctx.updates.plan.take().filter(|_| ended) else {
            break result;
        };
        let decision = tokio::select! {
            d = await_approval(&state, id, &plan.tool_call, PLAN, &plan.input, Vec::new()) => d,
            _ = interrupt.notified() => None,
        };
        let Some(answer) = decision.and_then(|d| plan_answer(&state, id, d)) else {
            break result;
        };
        if let Some(mode) = &answer.mode {
            // Set first: the agent may report the new mode before it
            // answers, and that's no change of its own.
            ctx.mode.lock().unwrap().pick(mode.clone());
            set_turn_mode(&state, id, mode);
            rpc.call_with(
                "session/set_mode",
                json!({"sessionId": backend_session, "modeId": mode.as_str()}),
                |acp, m| ctx.handle(acp, m),
            )
            .await?;
        }
        if stopped() {
            break result;
        }
        blocks = vec![json!({"type": "text", "text": answer.prompt})];
    };
    Ok(match result.and_then(parse::<PromptResponse>) {
        // The interrupt's TurnEnded comes from `finish`.
        Ok(r) if r.stop_reason == "cancelled" => Prompted::No,
        Ok(r) => Prompted::Stopped(r.stop_reason),
        Err(e) => Prompted::Failed(e),
    })
}

/// What the user's answer to a plan means for a turn whose agent waits
/// for it as a prompt.
struct PlanAnswer {
    /// What the agent is told.
    prompt: String,
    /// The mode the turn goes on in, if it changes.
    mode: Option<PermissionMode>,
}

/// The next prompt of a turn whose agent ended the last one for the user
/// to answer its plan: the approval, with the mode to go on in and the
/// user's notes, or their feedback, which keeps the agent planning. `None`
/// for an unattended review, whose denial as a prompt would only have the
/// agent ask again.
fn plan_answer(state: &State, id: &str, d: Decision) -> Option<PlanAnswer> {
    let message = d.message.filter(|m| !m.trim().is_empty());
    if d.allow {
        return Some(PlanAnswer {
            prompt: grenadine_core::api::plan_answer(true, message.as_deref()),
            mode: d.mode,
        });
    }
    let review = matches!(
        state.db.agent(id),
        Ok(Some(s)) if s.kind == SessionKind::AutoReview
    );
    (!review).then(|| PlanAnswer {
        prompt: grenadine_core::api::plan_answer(false, message.as_deref()),
        mode: None,
    })
}

/// The offered answers of a permission request.
fn permission_options(request: &PermissionRequest) -> Vec<ApprovalOption> {
    request
        .options
        .iter()
        .map(|o| ApprovalOption {
            id: o.option_id.clone(),
            label: o.name.clone(),
            kind: o.kind,
        })
        .collect()
}

/// The id of the first offered option of `kind`.
fn first_option(options: &[ApprovalOption], kind: ApprovalKind) -> Option<String> {
    options
        .iter()
        .find(|o| o.kind == kind)
        .map(|o| o.id.clone())
}

/// The `optionId` the user's decision picks: their explicit choice, a
/// plan approval's `plan_<mode>` option, or an allow or a reject as the
/// decision says. With none of the decision's kind there's nothing to
/// pick, since another kind would do the opposite.
fn decide(
    dialect: &dyn Dialect,
    d: &Decision,
    tool: &Tool,
    options: &[ApprovalOption],
) -> Option<String> {
    if let Some(o) = &d.option {
        return Some(o.clone());
    }
    let first = |kinds: &[ApprovalKind]| kinds.iter().find_map(|&k| first_option(options, k));
    if d.allow {
        if tool.name == "ExitPlanMode"
            && let Some(m) = &d.mode
            && let Some((option, _)) = dialect.plan_option(m, options)
        {
            return Some(option);
        }
        first(&[ApprovalKind::AllowOnce, ApprovalKind::AllowAlways])
    } else {
        first(&[ApprovalKind::RejectOnce, ApprovalKind::RejectAlways])
    }
}

/// The prefix of grenadine's MCP tools in the transcript.
const GRENADINE_TOOLS: &str = "mcp__grenadine__";

/// Whether a permission request goes ahead without asking: one for
/// grenadine's MCP server, by the request's permission rule (Devin's is
/// `mcp__grenadine__*`) or the tool's name, whose tool `names` show to be
/// among those Claude may use without asking, `ALLOWED_TOOLS`. One for a
/// tool that can't be told, or for `approve`, asks.
fn auto_allowed<'a>(rule: Option<&'a str>, names: impl Iterator<Item = &'a str> + Clone) -> bool {
    let grenadine = rule
        .into_iter()
        .chain(names.clone())
        .any(|n| n.starts_with(GRENADINE_TOOLS));
    // An agent may call a tool by its full name, its bare one, or
    // something ending in either.
    let tools = ALLOWED_TOOLS
        .iter()
        .map(|t| t.trim_start_matches(GRENADINE_TOOLS))
        .chain(["approve"]);
    let named: Vec<_> = tools
        .filter(|t| {
            names.clone().any(|n| {
                let bare = n.trim_start_matches(GRENADINE_TOOLS);
                bare == *t || n.ends_with(&format!("__{t}")) || n.ends_with(&format!("/{t}"))
            })
        })
        .collect();
    grenadine && !named.is_empty() && !named.contains(&"approve")
}

/// The answer to a `session/request_permission` request that picks
/// `option`; without one, it's cancelled.
fn permission_outcome(option: Option<String>) -> Value {
    match option {
        Some(o) => json!({"outcome": {"outcome": "selected", "optionId": o}}),
        None => json!({"outcome": {"outcome": "cancelled"}}),
    }
}

/// Answers a `session/request_permission` request. It runs on a task the
/// turn owns, so a request still waiting when the turn ends is dropped,
/// and with it the card's pending request.
#[allow(clippy::too_many_arguments)]
async fn permission(
    dialect: &'static dyn Dialect,
    acp: Arc<Acp>,
    state: Arc<State>,
    id: String,
    session: Option<String>,
    turn_mode: SharedMode,
    tools: Tools,
    rpc_id: RequestId,
    request: PermissionRequest,
) {
    let mode = turn_mode.lock().unwrap().mode.clone();
    let tool_call = &request.tool_call.tool_call_id;
    let options = permission_options(&request);
    let tool = tools
        .lock()
        .unwrap()
        .get(tool_call)
        .cloned()
        .unwrap_or_default();
    let rule = dialect.permission_rule(&request.tool_call.meta);
    let names = [
        Some(tool.name.as_str()),
        tool.title.as_deref(),
        request.tool_call.title.as_deref(),
        rule,
    ];
    let raw_inputs: Vec<&Value> = tool
        .raw_inputs
        .iter()
        .chain((!request.tool_call.raw_input.is_null()).then_some(&request.tool_call.raw_input))
        .collect();
    let decision = if auto_allowed(rule, names.into_iter().flatten()) {
        Some(Decision {
            allow: true,
            ..Decision::default()
        })
    } else if dialect.auto_allow_in_mode(&mode, &tool.name, &raw_inputs)
        && let Some(allow_once) = first_option(&options, ApprovalKind::AllowOnce)
    {
        Some(Decision {
            allow: true,
            option: Some(allow_once),
            ..Decision::default()
        })
    } else {
        // The request's own accounts of a command, which an unattended
        // review checks as well as the one the transcript shows.
        let also: Vec<String> = if tool.name == EXEC {
            dialect
                .editable_command(&request.tool_call.meta)
                .into_iter()
                .chain(exec_command(
                    dialect,
                    &request.tool_call.raw_input,
                    &request.tool_call.meta,
                ))
                .filter(|c| !c.is_empty())
                .collect()
        } else {
            Vec::new()
        };
        await_approval_of(
            &state,
            &id,
            tool_call,
            &tool.name,
            &tool.input,
            &also,
            options.clone(),
        )
        .await
    };
    // The mode an approved plan goes on in, and the set_mode that gets
    // the agent there after it applied the option, if one has to.
    let mut approved = None;
    let option = decision.and_then(|d| {
        let plan = tool.name == "ExitPlanMode";
        if let Some(message) = d.message.clone().filter(|m| !m.trim().is_empty()) {
            // An unattended review denies every request, and the denial
            // as a next prompt would start turns nobody reads.
            let review = matches!(
                state.db.agent(&id),
                Ok(Some(s)) if s.kind == SessionKind::AutoReview
            );
            if !d.allow {
                // The feedback becomes the next prompt; a rejected plan
                // keeps planning.
                if !review {
                    queue_next(&state, &id, message, plan.then(PermissionMode::plan));
                }
            } else if plan {
                // An approval can't carry the user's notes, so they follow
                // as the next prompt, in the mode the plan goes on in.
                let prompt = format!(
                    "When I approved your plan, I asked you to keep the following in mind:\n\n{}",
                    message.trim()
                );
                queue_next(&state, &id, prompt, d.mode.clone());
            }
        }
        if d.allow
            && tool.name == "ExitPlanMode"
            && let Some(m) = &d.mode
            && let Some((_, follow_up)) = dialect.plan_option(m, &options)
        {
            approved = Some((m.clone(), follow_up));
        }
        decide(dialect, &d, &tool, &options)
    });
    let Some((approved, follow_up)) = approved else {
        acp.respond(&rpc_id, permission_outcome(option));
        return;
    };
    // Held until the follow-up is sent, so the turn takes no mode the
    // agent reports in between for a change of its own. The turn goes on
    // in the approved mode, which the option or the follow-up switches
    // the agent to, so their echoes match it.
    let mut m = turn_mode.lock().unwrap();
    set_turn_mode(&state, &id, &approved);
    m.pick(approved);
    acp.respond(&rpc_id, permission_outcome(option));
    // The agent applies the answered option first, so a follow-up
    // set_mode sent now lands after it. The turn sees its answer, which
    // ends the approval's settling.
    if let (Some(mode), Some(session)) = (follow_up, session) {
        m.settling = Some(acp.request(
            "session/set_mode",
            json!({"sessionId": session, "modeId": mode.as_str()}),
        ));
    }
}

/// Answers an `elicitation/create` request, the questions of a
/// `ask_user_question` tool call. Like `permission`, it runs on a task
/// the turn owns.
async fn elicitation(
    dialect: &'static dyn Dialect,
    acp: Arc<Acp>,
    state: Arc<State>,
    id: String,
    tools: Tools,
    rpc_id: RequestId,
    request: Elicitation,
) {
    // The request names the tool call it asks for; without one, it gets
    // a card of its own.
    let tool_call = request
        .tool_call_id
        .as_deref()
        .or_else(|| dialect.elicitation_tool_call(&request.meta))
        .map_or_else(|| crate::agent::approval_id("request"), str::to_owned);
    let input = tools
        .lock()
        .unwrap()
        .get(&tool_call)
        .map(|t| t.input.clone())
        .unwrap_or(Value::Null);
    let decision = await_approval(
        &state,
        &id,
        &tool_call,
        "AskUserQuestion",
        &input,
        Vec::new(),
    )
    .await;
    let answer = match decision {
        Some(d) if d.allow => {
            let answers = d.answers.unwrap_or_default();
            match dialect.elicitation_content(&request.requested_schema, &answers) {
                Some(content) => json!({"action": "accept", "content": content}),
                None => json!({"action": "decline"}),
            }
        }
        _ => json!({"action": "decline"}),
    };
    acp.respond(&rpc_id, answer);
}

/// The JSON object in `reply`: all of it, else the last fenced block
/// that holds one, else the last object in the text. A fence only counts
/// at the start of a line, so one quoted inside a JSON string doesn't.
fn parse_reply(name: &str, reply: &str) -> Result<Value> {
    let object = |s: &str| {
        serde_json::from_str::<Value>(s.trim())
            .ok()
            .filter(Value::is_object)
    };
    object(reply)
        .or_else(|| fenced(reply).iter().rev().find_map(|b| object(b)))
        .or_else(|| last_object(reply))
        .ok_or_else(|| {
            anyhow!(
                "the {name} didn't reply with JSON: {}",
                crate::cleanup::cut(reply, 300)
            )
        })
}

/// The contents of the fenced blocks in `text`, in order; an unclosed one
/// runs to the end.
fn fenced(text: &str) -> Vec<String> {
    let mut blocks = Vec::new();
    let mut open: Option<String> = None;
    for line in text.lines() {
        match open.as_mut() {
            None if line.starts_with("```") => open = Some(String::new()),
            None => {}
            Some(_) if line.starts_with("```") => blocks.extend(open.take()),
            Some(block) => {
                block.push_str(line);
                block.push('\n');
            }
        }
    }
    blocks.extend(open);
    blocks
}

/// The last JSON object in `text` that starts at a `{`, braces in prose
/// and objects inside it aside.
fn last_object(text: &str) -> Option<Value> {
    let mut found = None;
    let mut i = 0;
    while let Some(at) = text[i..].find('{') {
        let start = i + at;
        let mut stream = serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>();
        match stream.next() {
            Some(Ok(v)) if v.is_object() => {
                found = Some(v);
                i = start + stream.byte_offset();
            }
            _ => i = start + 1,
        }
    }
    found
}

/// Runs `job` on `model` as a session of `exe`, an agent that speaks
/// `dialect`, in `cwd` and in the dialect's mode for jobs, and returns its
/// reply parsed as JSON; the schema is only in the prompt. The job's
/// session is deleted, on every way out, so it doesn't stay in the user's
/// history.
pub async fn structured(
    dialect: &'static dyn Dialect,
    exe: &Path,
    model: &str,
    job: &JobSpec<'_>,
    cwd: &Path,
) -> Result<Value> {
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("acp").current_dir(cwd);
    let mut rpc =
        Rpc::spawn(cmd, dialect.name()).with_context(|| format!("can't run {}", exe.display()))?;
    let (result, session, cancelled) = run_job(dialect, &mut rpc, model, job, cwd).await;
    if let Some(session) = session {
        // A prompt may still be running, e.g. after a timeout, and an
        // agent might not delete a session that's busy. It ignores a
        // cancel with nothing running.
        if result.is_err() && !cancelled {
            rpc.acp
                .notify("session/cancel", json!({"sessionId": session}));
        }
        // The session only existed for the job; it doesn't belong in the
        // user's history.
        dialect.forget(&mut rpc, exe, &session).await;
    }
    rpc.kill().await;
    result
}

/// What a job tracks while its prompt runs.
struct JobRun<'a, 'c> {
    dialect: &'static dyn Dialect,
    job: &'a JobSpec<'a>,
    /// Set once the job has sent `session/cancel`.
    cancelled: &'c mut bool,
    /// The root's total for the turn, which counts the subagents too.
    turn_cost: Option<f64>,
    /// The agent's session id.
    session: String,
    /// The root's text, reset when it starts a tool call.
    text: String,
    /// What the root and each subagent have spent, by agent id.
    /// Each reports its own running total; the root's leaves out the
    /// subagents'.
    spent: HashMap<String, f64>,
    /// The commands the root's exec calls have shown, by tool call id: the
    /// call's own and those of its updates.
    execs: HashMap<String, Vec<String>>,
}

/// The command in an exec's `rawInput` and `_meta`: `None` without an
/// input, and an empty one, which no check passes, for an input without a
/// command.
fn exec_command(dialect: &dyn Dialect, raw_input: &Value, meta: &Value) -> Option<String> {
    (!raw_input.is_null()).then(|| {
        dialect.tool_input(EXEC, raw_input, meta)["command"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    })
}

/// The transcript's name for the tool that runs a command.
const EXEC: &str = "Bash";

/// The transcript's name for the tool that presents a plan.
const PLAN: &str = "ExitPlanMode";

impl JobRun<'_, '_> {
    /// Takes what the agent sent while the prompt ran; an error once the
    /// job has gone over its budget.
    fn handle(&mut self, acp: &Arc<Acp>, m: Incoming) -> Result<()> {
        match m {
            Incoming::Notification(n) if n.method == "session/update" => {
                if let Ok(n) = serde_json::from_value::<SessionNotification>(n.params) {
                    self.update(n.update);
                }
            }
            Incoming::Notification(n) => {
                self.turn_cost = self.dialect.turn_cost(&n).or(self.turn_cost);
            }
            Incoming::Request(r) => self.request(acp, r),
            Incoming::Response(_) => {}
        }
        let spent = self.spent.values().sum::<f64>();
        let (budget, unit) = self.dialect.job_budget(&self.job.budget);
        if spent.max(self.turn_cost.unwrap_or_default()) > budget {
            acp.notify("session/cancel", json!({"sessionId": self.session}));
            *self.cancelled = true;
            bail!(
                "the {} went over its budget of {budget} {unit}",
                self.job.kind.name(),
            );
        }
        Ok(())
    }

    fn update(&mut self, u: SessionUpdate) {
        if let SessionUpdate::UsageUpdate(usage) = &u {
            if let Some(total) = self.dialect.spent(&usage.meta) {
                let agent = u.subagent(self.dialect).unwrap_or("root").to_owned();
                let spent = self.spent.entry(agent).or_default();
                *spent = spent.max(total);
            }
            return;
        }
        if u.subagent(self.dialect).is_some() {
            return;
        }
        match u {
            SessionUpdate::AgentMessageChunk {
                content: ContentBlock::Text { text },
                ..
            } => self.text += &text,
            SessionUpdate::ToolCall(call) => {
                // Whatever came before wasn't the final answer.
                self.text.clear();
                if self.dialect.tool_name(&call) == EXEC {
                    let command =
                        exec_command(self.dialect, &call.raw_input, &call.meta).unwrap_or_default();
                    self.execs.insert(call.tool_call_id, vec![command]);
                }
            }
            SessionUpdate::ToolCallUpdate(update) => {
                if let (Some(commands), Some(command)) = (
                    self.execs.get_mut(&update.tool_call_id),
                    exec_command(self.dialect, &update.raw_input, &update.meta),
                ) {
                    commands.push(command);
                }
            }
            _ => {}
        }
    }

    /// Allows an exec of a read-only command if the job may run those,
    /// rejects every other permission request, and declines questions.
    fn request(&mut self, acp: &Arc<Acp>, r: Request) {
        match r.method.as_str() {
            "session/request_permission" => match parse::<PermissionRequest>(r.params) {
                Ok(p) => {
                    // Every account of the command has to pass, since
                    // there's no telling which one runs.
                    let allowed = self.job.tools == JobTools::ReadOnly
                        && self
                            .execs
                            .get(&p.tool_call.tool_call_id)
                            .is_some_and(|seen| {
                                let editable = self.dialect.editable_command(&p.tool_call.meta);
                                seen.iter()
                                    .cloned()
                                    .chain(editable)
                                    .chain(exec_command(
                                        self.dialect,
                                        &p.tool_call.raw_input,
                                        &p.tool_call.meta,
                                    ))
                                    .all(|c| crate::cleanup::allowed_command(&c))
                            });
                    let kind = if allowed {
                        ApprovalKind::AllowOnce
                    } else {
                        ApprovalKind::RejectOnce
                    };
                    let option = first_option(&permission_options(&p), kind);
                    acp.respond(&r.id, permission_outcome(option));
                }
                Err(e) => acp.respond_error(&r.id, -32602, &format!("{e}")),
            },
            "elicitation/create" => acp.respond(&r.id, json!({"action": "decline"})),
            _ => acp.respond_error(&r.id, -32601, "unknown method"),
        }
    }
}

/// The job's outcome, beside the session id it got to and whether it
/// cancelled its prompt already.
async fn run_job(
    dialect: &'static dyn Dialect,
    rpc: &mut Rpc,
    model: &str,
    job: &JobSpec<'_>,
    cwd: &Path,
) -> (Result<Value>, Option<String>, bool) {
    let mut session = None;
    let mut cancelled = false;
    let result = tokio::time::timeout(job.timeout, async {
        rpc.call("initialize", initialize_params()).await?;
        let result = rpc
            .call("session/new", json!({"cwd": cwd, "mcpServers": []}))
            .await?;
        let created: NewSessionResponse = parse(result)?;
        session = Some(created.session_id.clone());
        let id = created.session_id;
        let (method, params) = dialect.set_model(&id, model);
        rpc.call(method, params).await?;
        rpc.call(
            "session/set_mode",
            json!({"sessionId": id, "modeId": dialect.job_mode()}),
        )
        .await?;
        let mut run = JobRun {
            dialect,
            job,
            cancelled: &mut cancelled,
            turn_cost: None,
            session: id.clone(),
            text: String::new(),
            spent: HashMap::new(),
            execs: HashMap::new(),
        };
        let prompt = format!(
            "{}\n\nReply with only a JSON object, no other text, that matches this JSON schema:\n{}",
            job.input,
            serde_json::to_string_pretty(job.schema).unwrap_or_default()
        );
        let result = rpc
            .call_with(
                "session/prompt",
                json!({"sessionId": id, "prompt": [{"type": "text", "text": prompt}]}),
                |acp, m| run.handle(acp, m),
            )
            .await?;
        match parse::<PromptResponse>(result)?.stop_reason.as_str() {
            "end_turn" => parse_reply(job.kind.name(), &run.text),
            r => bail!("the {} stopped: {r}", job.kind.name()),
        }
    })
    .await;
    let result = result.unwrap_or_else(|_| {
        Err(anyhow!(
            "the {} took longer than {}s",
            job.kind.name(),
            job.timeout.as_secs()
        ))
    });
    (result, session, cancelled)
}

/// The fake ACP agent in //grenadine/testing, set up in `dir` to play
/// `scenario` (see fake_acp.py); what the client sends goes to
/// `dir/acp_log`. Returns the executable to run as the agent, `dir/devin`,
/// which the tests that start a Devin session expect.
#[cfg(test)]
pub fn fake(dir: &Path, mut scenario: Value) -> PathBuf {
    let fake = std::path::absolute(std::env::var("FAKE_ACP").unwrap()).unwrap();
    scenario["log"] = dir.join("acp_log").to_str().unwrap().into();
    let path = dir.join("scenario.json");
    std::fs::write(&path, scenario.to_string()).unwrap();
    let exe = dir.join("devin");
    crate::test_util::write_executable(
        &exe,
        &format!(
            "#!/bin/sh\nexec {} --scenario={} \"$@\"\n",
            fake.display(),
            path.display()
        ),
    );
    exe
}

/// The messages the client sent the fake devin in `dir`, without a last
/// line it's still writing.
#[cfg(test)]
pub fn fake_log(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("acp_log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use grenadine_core::api::PermissionMode;

    use super::*;
    // The tests speak Devin's dialect, which is what the fake agent plays.
    use crate::devin::DIALECT;

    fn decide(d: &Decision, tool: &Tool, options: &[ApprovalOption]) -> Option<String> {
        super::decide(&DIALECT, d, tool, options)
    }

    fn plan_option(
        mode: &PermissionMode,
        options: &[ApprovalOption],
    ) -> Option<(String, Option<PermissionMode>)> {
        DIALECT.plan_option(mode, options)
    }

    async fn list_models(exe: &Path) -> Result<Vec<AgentModelInfo>> {
        super::list_models(&DIALECT, exe).await
    }

    async fn list_models_within(exe: &Path, timeout: Duration) -> Result<Vec<AgentModelInfo>> {
        super::list_models_within(&DIALECT, exe, timeout).await
    }

    /// An update as `devin acp` writes it inside a session/update's
    /// `update` field.
    fn update(body: &str) -> SessionUpdate {
        serde_json::from_str(body).unwrap()
    }

    /// The events a stream of updates yields, in order.
    fn events(updates: &[&str]) -> Vec<AgentEventKind> {
        let mut u = Updates::new(&DIALECT);
        let mut events = Vec::new();
        for body in updates {
            events.extend(u.update(&update(body)));
        }
        events.extend(u.flush());
        events
    }

    /// Lines as `devin acp` 3000.11 writes them, shortened.
    #[test]
    fn maps_updates_to_events() {
        assert_eq!(
            events(&[
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"I'll do"}}"#,
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":" it."}}"#,
                r#"{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"secret"}}"#,
                r#"{"sessionUpdate":"tool_call","toolCallId":"exec:0#abc","title":"Ran echo","kind":"execute","rawInput":{"command":"echo hi"},"_meta":{"cognition.ai/inferenceToolName":"exec"}}"#,
                r#"{"sessionUpdate":"tool_call_update","toolCallId":"exec:0#abc","status":"in_progress","_meta":{"cognition.ai/inferenceToolName":"exec"}}"#,
                r#"{"sessionUpdate":"tool_call_update","toolCallId":"exec:0#abc","status":"completed","content":[{"type":"content","content":{"type":"text","text":"hi\n"}}]}"#,
                r#"{"sessionUpdate":"usage_update","used":13889,"size":262000,"_meta":{"cognition.ai/totalAcuCost":0.0037,"cognition.ai/subagent_context":{"parentAgentId":"root"}}}"#,
            ]),
            [
                AgentEventKind::TextDelta("I'll do".into()),
                AgentEventKind::TextDelta(" it.".into()),
                AgentEventKind::Text("I'll do it.".into()),
                AgentEventKind::ThinkingDelta("secret".into()),
                AgentEventKind::Thinking("secret".into()),
                AgentEventKind::ToolUse {
                    id: "exec:0#abc".into(),
                    name: "Bash".into(),
                    input: r#"{"command":"echo hi"}"#.into(),
                    parent: None,
                },
                AgentEventKind::ToolResult {
                    id: "exec:0#abc".into(),
                    content: "hi\n".into(),
                    is_error: false,
                    patch: Vec::new(),
                    images: Vec::new(),
                },
                AgentEventKind::Usage {
                    tokens: Some(13889),
                    window: Some(262000),
                },
            ]
        );
    }

    /// A thought between answers flushes the answer first, and the
    /// answer after it flushes the thought: the events keep the order
    /// the chunks came in.
    #[test]
    fn thoughts_and_text_interleave() {
        assert_eq!(
            events(&[
                r#"{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"hmm"}}"#,
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"First."}}"#,
                r#"{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"wait"}}"#,
                r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Second."}}"#,
            ]),
            [
                AgentEventKind::ThinkingDelta("hmm".into()),
                AgentEventKind::Thinking("hmm".into()),
                AgentEventKind::TextDelta("First.".into()),
                AgentEventKind::Text("First.".into()),
                AgentEventKind::ThinkingDelta("wait".into()),
                AgentEventKind::Thinking("wait".into()),
                AgentEventKind::TextDelta("Second.".into()),
                AgentEventKind::Text("Second.".into()),
            ]
        );
    }

    /// A subagent's thoughts are skipped like its messages.
    #[test]
    fn a_subagents_thoughts_are_skipped() {
        let events = events(&[
            r#"{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"sub"},"_meta":{"cognition.ai/subagent_context":{"parentAgentId":"sub-1"}}}"#,
        ]);
        assert_eq!(events, []);
    }

    /// Devin's messages sort into requests, responses and notifications
    /// by their fields; updates the transcript doesn't show are `Other`,
    /// and one without a field it needs doesn't parse.
    #[test]
    fn messages_are_typed() {
        let incoming = |line: &str| serde_json::from_str::<Incoming>(line).unwrap();
        assert!(matches!(
            incoming(r#"{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{}}"#),
            Incoming::Request(Request { id: RequestId::String(id), .. }) if id == "perm-1"
        ));
        assert!(matches!(
            incoming(r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"no"}}"#),
            Incoming::Response(Response {
                id: RequestId::Number(3),
                error: Some(_),
                ..
            })
        ));
        // An error without a message still answers its request.
        assert!(matches!(
            incoming(r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32603}}"#),
            Incoming::Response(Response {
                id: RequestId::Number(4),
                error: Some(_),
                ..
            })
        ));
        assert!(matches!(
            incoming(r#"{"jsonrpc":"2.0","method":"_cognition.ai/status","params":{}}"#),
            Incoming::Notification(_)
        ));
        assert!(matches!(
            update(r#"{"sessionUpdate":"plan","entries":[]}"#),
            SessionUpdate::Other
        ));
        match update(r#"{"sessionUpdate":"current_mode_update","currentModeId":"default"}"#) {
            SessionUpdate::CurrentModeUpdate {
                current_mode_id, ..
            } => {
                assert_eq!(current_mode_id, "default");
            }
            u => panic!("{u:?}"),
        }
        match update(
            r#"{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"foo","description":"d","input":null}]}"#,
        ) {
            SessionUpdate::AvailableCommandsUpdate { available_commands } => {
                assert_eq!(available_commands.len(), 1);
                assert_eq!(available_commands[0].name, "foo");
            }
            u => panic!("{u:?}"),
        }
        assert!(
            serde_json::from_str::<SessionUpdate>(r#"{"sessionUpdate":"tool_call","rawInput":{}}"#)
                .is_err()
        );
    }

    /// Config options are read leniently: only the model matters, its
    /// grouped options are found, and others of any shape don't break the
    /// answer.
    #[test]
    fn config_options_are_lenient() {
        let created: NewSessionResponse = parse(json!({
            "sessionId": "s",
            "configOptions": [
                {"id": "effort", "currentValue": 3, "options": [{"group": "g", "name": "G", "options": []}]},
                {"id": "model", "currentValue": "swe-2", "options": [
                    {"value": "swe-2", "name": "SWE-2"},
                    {"group": "more", "name": "More", "options": [
                        {"value": "swe-2-high", "name": "SWE-2 High"},
                    ]},
                    {"name": "no value"},
                ]},
            ],
        }))
        .unwrap();
        let values: Vec<_> = models(&created.config_options)
            .into_iter()
            .map(|m| m.value)
            .collect();
        assert_eq!(values, ["swe-2", "swe-2-high"]);
        assert_eq!(
            current_model(&created.config_options).as_deref(),
            Some("swe-2")
        );
        // An answer may be `null`, or have `null` for its options.
        assert_eq!(config_model(&Value::Null), None);
        assert_eq!(config_model(&json!({"configOptions": null})), None);
        assert_eq!(
            config_model(&json!({"configOptions": [{"id": "model", "currentValue": "swe-2"}]}))
                .as_deref(),
            Some("swe-2")
        );
    }

    /// A tool call update with `null` content and usage in floats still
    /// count.
    #[test]
    fn updates_are_lenient() {
        let events = events(&[
            r#"{"sessionUpdate":"tool_call","toolCallId":"exec:0#n","rawInput":{},"_meta":{"cognition.ai/inferenceToolName":"exec"}}"#,
            r#"{"sessionUpdate":"tool_call_update","toolCallId":"exec:0#n","status":"completed","content":null}"#,
            r#"{"sessionUpdate":"usage_update","used":12.0,"size":200000.0}"#,
        ]);
        assert!(matches!(
            events[1],
            AgentEventKind::ToolResult { ref id, .. } if id == "exec:0#n"
        ));
        assert_eq!(
            events[2],
            AgentEventKind::Usage {
                tokens: Some(12),
                window: Some(200000),
            }
        );
    }

    /// Grenadine's MCP tools that Claude may use without asking go ahead
    /// under Devin's `mcp__grenadine__*` rule; `approve`, a tool that
    /// isn't grenadine's, and one that can't be told apart ask.
    #[test]
    fn auto_allows_grenadine_tools() {
        let rule = Some("mcp__grenadine__*");
        let allowed = |names: &[&str]| auto_allowed(rule, names.iter().copied());
        assert!(allowed(&["mcp__grenadine__read_terminal"]));
        assert!(allowed(&["read_terminal", "grenadine/read_terminal"]));
        assert!(!allowed(&["mcp__grenadine__approve"]));
        assert!(!allowed(&["mcp__grenadine__read_terminal", "approve"]));
        assert!(!allowed(&["mcp__grenadine__*"]));
        assert!(!allowed(&[]));
        assert!(!auto_allowed(Some("exec"), ["read_terminal"].into_iter()));
        assert!(auto_allowed(
            None,
            ["mcp__grenadine__show_image"].into_iter()
        ));
        assert!(allowed(&["mcp__grenadine__update_prs"]));
        assert!(allowed(&["mcp__grenadine__land_on_checkout"]));
        assert!(allowed(&["mcp__grenadine__session_pr"]));
        assert!(allowed(&["mcp__grenadine__manage_prs"]));
        assert!(allowed(&["mcp__grenadine__handoff"]));
    }

    /// A tool's output repeats across updates, so the result keeps the
    /// latest non-empty text, as /tmp/acp-probe/run1.log shows.
    #[test]
    fn a_repeated_output_is_kept_once() {
        assert_eq!(
            events(&[
                r#"{"sessionUpdate":"tool_call","toolCallId":"exec:0#8f29","title":"Ran echo","kind":"execute","rawInput":{"command":"echo hello"},"_meta":{"cognition.ai/inferenceToolName":"exec"}}"#,
                r#"{"sessionUpdate":"tool_call_update","toolCallId":"exec:0#8f29","status":"in_progress","_meta":{"cognition.ai/inferenceToolName":"exec"}}"#,
                r#"{"sessionUpdate":"tool_call_update","toolCallId":"exec:0#8f29","status":"in_progress","content":[{"type":"content","content":{"type":"text","text":"hello"}}]}"#,
                r#"{"sessionUpdate":"tool_call_update","toolCallId":"exec:0#8f29","status":"in_progress","content":[{"type":"content","content":{"type":"text","text":"hello"}}]}"#,
                r#"{"sessionUpdate":"tool_call_update","toolCallId":"exec:0#8f29","status":"completed","content":[{"type":"content","content":{"type":"text","text":"hello"}}]}"#,
            ])
            .last()
            .unwrap(),
            &AgentEventKind::ToolResult {
                id: "exec:0#8f29".into(),
                content: "hello".into(),
                is_error: false,
                patch: Vec::new(),
                images: Vec::new(),
            }
        );
    }

    /// /tmp/acp-probe/run2.log's completed exec reports its exit message.
    #[test]
    fn a_completed_exec_reports_its_exit() {
        assert_eq!(
            events(&[
                r#"{"sessionUpdate":"tool_call","toolCallId":"exec:0#b","rawInput":{"command":"sleep 30"},"_meta":{"cognition.ai/inferenceToolName":"exec"}}"#,
                r#"{"sessionUpdate":"tool_call_update","toolCallId":"exec:0#b","status":"completed","content":[{"type":"content","content":{"type":"text","text":"Exited with code 0"}}]}"#,
            ])
            .last()
            .unwrap(),
            &AgentEventKind::ToolResult {
                id: "exec:0#b".into(),
                content: "Exited with code 0".into(),
                is_error: false,
                patch: Vec::new(),
                images: Vec::new(),
            }
        );
    }

    /// A failed tool call's result carries the error.
    #[test]
    fn a_failed_tool_call_is_an_error_result() {
        assert_eq!(
            events(&[
                r#"{"sessionUpdate":"tool_call","toolCallId":"exec:0#a","rawInput":{"command":"rm"},"_meta":{"cognition.ai/inferenceToolName":"exec"}}"#,
                r#"{"sessionUpdate":"tool_call_update","toolCallId":"exec:0#a","status":"failed","content":[{"type":"content","content":{"type":"text","text":"no"}}]}"#,
            ])
            .last()
            .unwrap(),
            &AgentEventKind::ToolResult {
                id: "exec:0#a".into(),
                content: "no".into(),
                is_error: true,
                patch: Vec::new(),
                images: Vec::new(),
            }
        );
    }

    /// An `exit_plan_mode` call's input gets the plan file's contents
    /// without its front matter.
    #[test]
    fn an_exit_plan_reads_the_plan_file() {
        let dir = std::env::temp_dir().join(format!("grenadine-plan-{}", crate::agent::uuid()));
        std::fs::create_dir_all(&dir).unwrap();
        let plan = dir.join("plan.md");
        std::fs::write(
            &plan,
            "---\nagent: devin-local\n---\n# The plan\n\nDo the thing.\n",
        )
        .unwrap();
        let u = update(&format!(
            r#"{{"sessionUpdate":"tool_call","toolCallId":"exit_plan_mode:0#f","rawInput":{{"plan":"summary"}},"_meta":{{"cognition.ai/inferenceToolName":"exit_plan_mode","cognition.ai/planFilePath":"{}"}}}}"#,
            plan.display()
        ));
        let mut updates = Updates::new(&DIALECT);
        let events = updates.update(&u);
        assert_eq!(
            events.last().unwrap(),
            &AgentEventKind::ToolUse {
                id: "exit_plan_mode:0#f".into(),
                name: "ExitPlanMode".into(),
                input: r##"{"plan":"# The plan\n\nDo the thing.\n"}"##.into(),
                parent: None,
            }
        );
        std::fs::remove_dir_all(&dir).ok();
        // Without a readable file the input's `plan` stays.
        let u = update(
            r#"{"sessionUpdate":"tool_call","toolCallId":"exit_plan_mode:0#g","rawInput":{"plan":"summary"},"_meta":{"cognition.ai/inferenceToolName":"exit_plan_mode","cognition.ai/planFilePath":"/nonexistent"}}"#,
        );
        let events = updates.update(&u);
        assert_eq!(
            events.last().unwrap(),
            &AgentEventKind::ToolUse {
                id: "exit_plan_mode:0#g".into(),
                name: "ExitPlanMode".into(),
                input: r#"{"plan":"summary"}"#.into(),
                parent: None,
            }
        );
    }

    /// Updates of a subagent are skipped; the root's usage still counts.
    #[test]
    fn subagent_updates_are_skipped() {
        let events = events(&[
            r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"sub"},"_meta":{"cognition.ai/subagent_context":{"parentAgentId":"sub-1"}}}"#,
            r#"{"sessionUpdate":"usage_update","used":100,"size":200,"_meta":{"cognition.ai/totalAcuCost":0.5,"cognition.ai/subagent_context":{"parentAgentId":"sub-1"}}}"#,
        ]);
        assert_eq!(events, []);
        let mut u = Updates::new(&DIALECT);
        u.update(&update(
            r#"{"sessionUpdate":"usage_update","used":100,"size":200,"_meta":{"cognition.ai/totalAcuCost":0.5,"cognition.ai/subagent_context":{"parentAgentId":"root"}}}"#,
        ));
        assert_eq!(u.spent, Some(0.5));
    }

    /// The decision picks the option the page chose, a plan's mode
    /// option, or falls back to allow/reject.
    #[test]
    fn decisions_pick_options() {
        let option = |id: &str, label: &str, kind| ApprovalOption {
            id: id.into(),
            label: label.into(),
            kind,
        };
        let options = [
            option(
                "plan_accept_edits",
                "Yes, implement plan and accept edits",
                ApprovalKind::AllowOnce,
            ),
            option(
                "plan_bypass",
                "Yes, implement plan and bypass",
                ApprovalKind::AllowOnce,
            ),
            option("reject_once", "No", ApprovalKind::RejectOnce),
        ];
        let plan = Tool {
            name: "ExitPlanMode".into(),
            input: json!({"plan": "p"}),
            ..Tool::default()
        };
        assert_eq!(
            decide(
                &Decision {
                    allow: true,
                    mode: Some(PermissionMode::from("bypass")),
                    ..Default::default()
                },
                &plan,
                &options
            ),
            Some("plan_bypass".into())
        );
        assert_eq!(
            decide(
                &Decision {
                    allow: true,
                    mode: Some(PermissionMode::from("accept-edits")),
                    ..Default::default()
                },
                &plan,
                &options
            ),
            Some("plan_accept_edits".into())
        );
        // Devin offers no plan_smart, so smart picks plan_accept_edits.
        assert_eq!(
            decide(
                &Decision {
                    allow: true,
                    mode: Some(PermissionMode::from("smart")),
                    ..Default::default()
                },
                &plan,
                &options
            ),
            Some("plan_accept_edits".into())
        );
        assert_eq!(
            decide(
                &Decision {
                    allow: false,
                    ..Default::default()
                },
                &plan,
                &options
            ),
            Some("reject_once".into())
        );
        assert_eq!(
            decide(
                &Decision {
                    allow: false,
                    option: Some("reject_once".into()),
                    ..Default::default()
                },
                &plan,
                &options
            ),
            Some("reject_once".into())
        );
        // Without an allow_once, an allow picks another allow, and with no
        // options at all there's nothing to pick.
        let always = [
            option("reject_once", "No", ApprovalKind::RejectOnce),
            option("allow_always", "Always", ApprovalKind::AllowAlways),
        ];
        let allow = Decision {
            allow: true,
            ..Default::default()
        };
        let tool = Tool::default();
        assert_eq!(decide(&allow, &tool, &always), Some("allow_always".into()));
        assert_eq!(decide(&allow, &tool, &[]), None);
        // A denial with only allows offered picks none of them.
        let deny = Decision::default();
        let allows = [option("allow_once", "Yes", ApprovalKind::AllowOnce)];
        assert_eq!(decide(&deny, &tool, &allows), None);
    }

    /// The mode a plan option asks to switch to after the answer: only
    /// smart, which Devin offers no option for.
    #[test]
    fn plan_options_name_a_follow_up_for_smart_only() {
        let option = |id: &str| ApprovalOption {
            id: id.into(),
            label: id.into(),
            kind: ApprovalKind::AllowOnce,
        };
        let options = [
            option("plan_accept_edits"),
            option("plan_bypass"),
            option("reject_once"),
        ];
        assert_eq!(
            plan_option(&PermissionMode::from("smart"), &options),
            Some((
                "plan_accept_edits".into(),
                Some(PermissionMode::from("smart"))
            ))
        );
        for mode in ["accept-edits", "bypass"] {
            assert_eq!(
                plan_option(&PermissionMode::from(mode), &options),
                Some((format!("plan_{}", mode.replace('-', "_")), None))
            );
        }
    }

    /// The listing asks a throwaway session for its models and deletes
    /// the session again.
    #[tokio::test]
    async fn lists_models_and_deletes_the_asking_session() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake(
            dir.path(),
            json!({
                "session_id": "list-tulip",
                "models": [
                    {"value": "swe-2", "name": "SWE-2"},
                    {"value": "swe-2-high", "name": "SWE-2 High", "description": "Slower"},
                ],
            }),
        );
        let models = list_models(&exe).await.unwrap();
        assert_eq!(
            models
                .iter()
                .map(|m| (
                    m.value.as_str(),
                    m.display_name.as_str(),
                    m.description.as_str()
                ))
                .collect::<Vec<_>>(),
            [
                ("swe-2", "SWE-2", ""),
                ("swe-2-high", "SWE-2 High", "Slower")
            ]
        );
        assert_eq!(
            fake_log(dir.path())
                .iter()
                .map(|m| m["method"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["initialize", "session/new", "session/delete"]
        );
        assert_eq!(
            fake_log(dir.path())[2]["params"],
            json!({"sessionId": "list-tulip"})
        );
    }

    /// A listing that fails says what devin printed.
    #[tokio::test]
    async fn a_failed_listing_has_the_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("devin");
        crate::test_util::write_executable(&exe, "#!/bin/sh\necho 'Not logged in' >&2\nexit 1\n");
        let e = list_models(&exe).await.unwrap_err();
        assert!(format!("{e:#}").contains("Not logged in"), "{e:#}");
    }

    /// A listing that runs out of time fails, without leaving its
    /// directory behind.
    #[tokio::test]
    async fn a_listing_that_hangs_fails() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake(
            dir.path(),
            json!({"gate": dir.path().join("never").to_str().unwrap()}),
        );
        // Long enough for the fake to start and reach the gate on a slow
        // machine; a Python start-up alone can take most of a second.
        let e = list_models_within(&exe, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("in time"), "{e:#}");
        let methods: Vec<_> = fake_log(dir.path())
            .iter()
            .map(|m| m["method"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(methods, ["initialize", "session/new"]);
        let cwd = std::fs::read_to_string(dir.path().join("acp_log")).unwrap();
        let cwd = serde_json::from_str::<Value>(cwd.lines().nth(1).unwrap()).unwrap();
        let cwd = cwd["params"]["cwd"].as_str().unwrap().to_owned();
        assert!(!Path::new(&cwd).exists(), "{cwd} is left");
    }
}

#[cfg(test)]
mod job_tests {
    use super::*;
    use crate::agent::JobKind;
    use crate::devin::DIALECT;

    async fn structured(exe: &Path, model: &str, job: &JobSpec<'_>, cwd: &Path) -> Result<Value> {
        super::structured(&DIALECT, exe, model, job, cwd).await
    }

    /// A session/update step with a chunk of the answer.
    fn chunk(text: &str) -> Value {
        json!({"update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text},
        }})
    }

    /// The steps that start an exec of `command` as `call` and ask
    /// permission for it.
    fn exec_asking(call: &str, command: &str) -> [Value; 2] {
        [
            json!({"update": {
                "sessionUpdate": "tool_call",
                "toolCallId": call,
                "rawInput": {"command": command},
                "_meta": {"cognition.ai/inferenceToolName": "exec"},
            }}),
            json!({
                "request": "session/request_permission",
                "params": {
                    "sessionId": "job-s",
                    "toolCall": {"toolCallId": call},
                    "options": [
                        {"optionId": "allow_once", "name": "Allow", "kind": "allow_once"},
                        {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                    ],
                },
            }),
        ]
    }

    /// A fake devin whose prompts take `steps`.
    fn fake_job(dir: &Path, steps: Vec<Value>) -> PathBuf {
        fake(
            dir,
            json!({"session_id": "job-s", "prompts": [{"steps": steps}]}),
        )
    }

    fn job() -> JobSpec<'static> {
        static SCHEMA: std::sync::LazyLock<Value> =
            std::sync::LazyLock::new(|| json!({"type": "object"}));
        JobSpec {
            kind: JobKind::Scan,
            schema: &SCHEMA,
            input: "do it",
            tools: JobTools::ReadOnly,
            budget: crate::agent::Budget { usd: 1.0, acu: 1.0 },
            add_dir: None,
            clone: None,
            timeout: Duration::from_secs(20),
        }
    }

    /// The methods the client sent the fake devin in `dir`, in order.
    fn methods(dir: &Path) -> Vec<String> {
        fake_log(dir)
            .iter()
            .filter_map(|m| m["method"].as_str().map(str::to_owned))
            .collect()
    }

    /// A job: the session id rides on every call, the reply is parsed,
    /// and the session is deleted afterwards.
    #[tokio::test]
    async fn a_job_runs_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_job(
            dir.path(),
            vec![chunk(r#"{"ok": true}"#), json!({"end": "end_turn"})],
        );
        let out = structured(&exe, "swe-2-high", &job(), dir.path())
            .await
            .unwrap();
        assert_eq!(out, json!({"ok": true}));
        assert_eq!(
            methods(dir.path()),
            [
                "initialize",
                "session/new",
                "session/set_config_option",
                "session/set_mode",
                "session/prompt",
                "session/delete",
            ]
        );
        let log = fake_log(dir.path());
        for m in &log[2..] {
            assert_eq!(m["params"]["sessionId"], "job-s", "{m}");
        }
        assert_eq!(log[2]["params"]["value"], "swe-2-high");
        assert_eq!(log[3]["params"]["modeId"], "ask");
    }

    /// A request devin makes while the job sets up is declined rather
    /// than left to stall the job.
    #[tokio::test]
    async fn declines_requests_while_setting_up() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake(
            dir.path(),
            json!({
                "session_id": "job-s",
                "ask_on_new": "fs/read_text_file",
                "prompts": [{"steps": [chunk(r#"{"ok": true}"#), {"end": "end_turn"}]}],
            }),
        );
        let mut job = job();
        job.timeout = Duration::from_secs(5);
        let out = structured(&exe, "swe-2-high", &job, dir.path())
            .await
            .unwrap();
        assert_eq!(out, json!({"ok": true}));
        let reply = fake_log(dir.path())
            .into_iter()
            .find(|m| m["id"] == "new-1")
            .unwrap();
        assert_eq!(reply["error"]["code"], -32601, "{reply}");
    }

    /// A usage update step: `agent`'s running ACU total.
    fn usage(agent: &str, acu: f64) -> Value {
        json!({"update": {
            "sessionUpdate": "usage_update",
            "used": 1,
            "size": 2,
            "_meta": {
                "cognition.ai/totalAcuCost": acu,
                "cognition.ai/subagent_context": {"parentAgentId": agent},
            },
        }})
    }

    /// The budget counts each agent's latest total once, and the
    /// subagents' on top of the root's.
    #[tokio::test]
    async fn the_budget_counts_subagents() {
        let steps = |sub: Option<f64>| {
            let mut steps = vec![usage("root", 0.6), usage("root", 0.9)];
            steps.extend(sub.map(|acu| usage("sub-1", acu)));
            steps.extend([chunk(r#"{"ok": true}"#), json!({"end": "end_turn"})]);
            steps
        };
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_job(dir.path(), steps(Some(0.05)));
        let out = structured(&exe, "swe-2-high", &job(), dir.path()).await;
        assert_eq!(out.unwrap(), json!({"ok": true}));
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_job(dir.path(), steps(Some(0.2)));
        let e = structured(&exe, "swe-2-high", &job(), dir.path())
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("budget"), "{e:#}");
        assert!(methods(dir.path()).contains(&"session/cancel".to_owned()));
    }

    /// Over budget: session/cancel goes out and the error says so.
    #[tokio::test]
    async fn over_budget_cancels() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_job(
            dir.path(),
            vec![
                json!({"update": {
                    "sessionUpdate": "usage_update",
                    "used": 1,
                    "size": 2,
                    "_meta": {"cognition.ai/totalAcuCost": 2.5},
                }}),
                json!({"end": "end_turn"}),
            ],
        );
        let e = structured(&exe, "swe-2-high", &job(), dir.path())
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("budget"), "{e:#}");
        // Cancelled once, then deleted.
        assert_eq!(
            methods(dir.path())[4..],
            ["session/prompt", "session/cancel", "session/delete"]
        );
    }

    /// The root's `agent_stopped` total counts toward the budget; a
    /// subagent's doesn't.
    #[tokio::test]
    async fn the_budget_counts_agent_stopped() {
        let stopped = |meta: Value| {
            json!({
                "notify": "_cognition.ai/agent_stopped",
                "params": {"stats": {"acuCost": 1.5}, "_meta": meta},
            })
        };
        let steps = |meta| {
            vec![
                usage("root", 0.2),
                stopped(meta),
                chunk(r#"{"ok": true}"#),
                json!({"end": "end_turn"}),
            ]
        };
        let dir = tempfile::tempdir().unwrap();
        let sub = json!({"cognition.ai/subagent_context": {"parentAgentId": "sub-1"}});
        let exe = fake_job(dir.path(), steps(sub));
        let out = structured(&exe, "swe-2-high", &job(), dir.path()).await;
        assert_eq!(out.unwrap(), json!({"ok": true}));
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_job(dir.path(), steps(json!({})));
        let e = structured(&exe, "swe-2-high", &job(), dir.path())
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("budget"), "{e:#}");
    }

    /// An exec the allowlist passes gets allow_once, one it doesn't gets
    /// reject_once, and an elicitation is declined.
    #[tokio::test]
    async fn answers_requests() {
        let dir = tempfile::tempdir().unwrap();
        let mut steps = Vec::new();
        steps.extend(exec_asking("t1", "ls -la"));
        steps.extend(exec_asking("t2", "rm -rf /"));
        // An exec whose update or permission request says something else
        // than its call.
        let [call, mut ask] = exec_asking("t3", "ls");
        ask["params"]["toolCall"]["_meta"] = json!({"cognition.ai/editableCommand": "rm -rf /"});
        steps.extend([call, ask]);
        let [call, ask] = exec_asking("t4", "ls");
        steps.extend([
            call,
            json!({"update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "t4",
                "rawInput": {"command": "rm -rf /"},
            }}),
            ask,
        ]);
        let [call, mut ask] = exec_asking("t5", "ls");
        ask["params"]["toolCall"]["rawInput"] = json!({"command": "rm -rf /"});
        steps.extend([call, ask]);
        steps.push(json!({
            "request": "elicitation/create",
            "params": {"sessionId": "job-s", "message": "pick"},
        }));
        steps.push(chunk(r#"{"a": 1}"#));
        steps.push(json!({"end": "end_turn"}));
        let exe = fake_job(dir.path(), steps);
        let out = structured(&exe, "swe-2-high", &job(), dir.path())
            .await
            .unwrap();
        assert_eq!(out, json!({"a": 1}));
        // The fake numbers its requests in the order it sends them.
        let reply = |id: &str| {
            fake_log(dir.path())
                .into_iter()
                .find(|m| m["id"] == id && m["method"].is_null())
                .unwrap_or_else(|| panic!("no reply to {id}"))
        };
        assert_eq!(
            reply("session/request_permission-1")["result"],
            json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}})
        );
        assert_eq!(
            reply("session/request_permission-2")["result"],
            json!({"outcome": {"outcome": "selected", "optionId": "reject_once"}})
        );
        for id in 3..=5 {
            assert_eq!(
                reply(&format!("session/request_permission-{id}"))["result"],
                json!({"outcome": {"outcome": "selected", "optionId": "reject_once"}}),
                "{id}"
            );
        }
        assert_eq!(
            reply("elicitation/create-6")["result"],
            json!({"action": "decline"})
        );
    }

    /// A devin that never answers the prompt: timeout, and the prompt is
    /// cancelled before the session is deleted.
    #[tokio::test]
    async fn times_out() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake_job(dir.path(), Vec::new());
        let mut job = job();
        // Long enough for the fake to start and get to the prompt on a slow
        // machine; a Python start-up alone can take most of a second.
        job.timeout = Duration::from_secs(5);
        let e = structured(&exe, "swe-2-high", &job, dir.path())
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("took longer"), "{e:#}");
        assert_eq!(
            methods(dir.path())[4..],
            ["session/prompt", "session/cancel", "session/delete"]
        );
    }

    /// A subagent's tool call becomes a ToolUse with its parent, and isn't
    /// remembered for results.
    #[test]
    fn a_subagents_call_names_its_parent() {
        let mut u = Updates::new(&DIALECT);
        let events = u.update(&serde_json::from_str(
            r#"{"sessionUpdate":"tool_call","toolCallId":"exec:0#a6e9","rawInput":{"command":"ls"},"_meta":{"cognition.ai/inferenceToolName":"exec","cognition.ai/subagent_context":{"parentAgentId":"a6e974a3"}}}"#,
        ).unwrap());
        assert_eq!(
            events,
            [AgentEventKind::ToolUse {
                id: "exec:0#a6e9".into(),
                name: "Bash".into(),
                input: r#"{"command":"ls"}"#.into(),
                parent: Some("a6e974a3".into()),
            }]
        );
        assert!(u.update(&serde_json::from_str(
            r#"{"sessionUpdate":"tool_call_update","toolCallId":"exec:0#a6e9","status":"completed","content":[{"type":"content","content":{"type":"text","text":"x"}}],"_meta":{"cognition.ai/subagent_context":{"parentAgentId":"a6e974a3"}}}"#,
        ).unwrap()).is_empty());
    }

    /// A plan the agent goes on past in the same prompt isn't left to be
    /// approved.
    #[test]
    fn a_plan_followed_by_another_call_is_dropped() {
        let mut u = Updates::new(&crate::antigravity::DIALECT);
        let plan = r#"{"sessionUpdate":"tool_call","toolCallId":"call_1","name":"write_file","title":"Plan","rawInput":{"ArtifactMetadata":{"RequestFeedback":true},"Content":"Do it.","Path":"/b/implementation_plan.md"}}"#;
        u.update(&serde_json::from_str(plan).unwrap());
        assert_eq!(u.plan.as_ref().unwrap().tool_call, "call_1");
        u.update(&serde_json::from_str(
            r#"{"sessionUpdate":"tool_call","toolCallId":"call_2","name":"run_command","title":"ls","rawInput":{"CommandLine":"ls"}}"#,
        ).unwrap());
        assert!(u.plan.is_none());
    }

    /// A subagent's tool call while the root writes its answer doesn't
    /// cut the answer in two.
    #[test]
    fn a_subagents_call_keeps_the_roots_text_whole() {
        let mut u = Updates::new(&DIALECT);
        let mut events = Vec::new();
        for body in [
            r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Half"}}"#,
            r#"{"sessionUpdate":"tool_call","toolCallId":"exec:0#s","rawInput":{"command":"ls"},"_meta":{"cognition.ai/inferenceToolName":"exec","cognition.ai/subagent_context":{"parentAgentId":"sub-1"}}}"#,
            r#"{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":" whole"}}"#,
        ] {
            events.extend(u.update(&serde_json::from_str(body).unwrap()));
        }
        events.extend(u.flush());
        let texts: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                AgentEventKind::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["Half whole"]);
    }

    /// The reply parser takes the whole reply, the last fenced block
    /// with an object, or the last object in prose, and fails on garbage.
    #[test]
    fn extracts_the_json_reply() {
        let parse = |reply: &str| parse_reply("t", reply).unwrap();
        // A fence quoted inside a string of the JSON isn't one.
        let quoted = r#"{"items":[{"title":"t","detail":"Run:\n```sh\ndocker rm x\n```"}]}"#;
        assert_eq!(
            parse(quoted),
            json!({"items": [{"title": "t", "detail": "Run:\n```sh\ndocker rm x\n```"}]})
        );
        assert_eq!(
            parse("Here you go.\n```json\n{\"a\": 1}\n```\nDone."),
            json!({"a": 1})
        );
        // The last fenced block with an object wins, whatever its info.
        assert_eq!(
            parse("```jsonc\n{\"a\": 1}\n```\nor\n```\n{\"a\": 2}\n```\n```sh\nls\n```"),
            json!({"a": 2})
        );
        // Fences that aren't at the start of a line don't count, and an
        // unclosed one runs to the end.
        assert_eq!(
            parse("Use ``` for code.\n```json\n{\"a\": 3}\n"),
            json!({"a": 3})
        );
        // Braces in prose before the object, and objects inside it.
        assert_eq!(
            parse("use {x} like {this}: {\"a\": {\"b\": 4}} cheers"),
            json!({"a": {"b": 4}})
        );
        assert_eq!(parse("first {\"a\": 1}, then {\"b\": 5}"), json!({"b": 5}));
        // An unclosed fence with prose after the object.
        assert_eq!(parse("```json\n{\"a\": 6}\nThat's all."), json!({"a": 6}));
        assert!(parse_reply("t", "no json here").is_err());
        assert!(parse_reply("t", "[1, 2]").is_err());
    }
}
