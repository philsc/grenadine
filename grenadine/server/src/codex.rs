//! The Codex backend: `codex app-server`, which speaks JSON-RPC over
//! stdio. Every prompt runs one such process: the thread is started or
//! resumed, `turn/start` runs the prompt, and notifications stream what the
//! agent does until `turn/completed`. Commands, edits and MCP tools that
//! need the user arrive as requests, which the page answers through the
//! same approval flow as Claude's.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use futures::FutureExt as _;
use futures::future::BoxFuture;
use grenadine_core::api::{
    AgentBackend, AgentEventKind, AgentModelInfo, AgentSession, AgentStatus, PatchHunk,
    PermissionMode, SessionKind, leading_command,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::acp::plan_answer;
use crate::agent::{
    Backend, Decision, Hint, JobKind, JobSpec, JobTools, ModelList, Stopper, Turn, TurnSink,
    approval_id, await_approval, backend_command, close_hints, queue_next, requeue_hint,
    set_turn_mode, uuid,
};
use crate::mcp::ALLOWED_TOOLS;
use crate::rpc::{Incoming, Notification, Peer, Request, RequestId, Rpc};
use crate::sync::State;

/// How Codex runs: its executable and the models of its background jobs.
pub struct CodexConfig {
    /// The `codex` executable.
    pub exe: PathBuf,
    /// The model summaries and cleanup scans run on, as `MODEL/EFFORT`.
    pub job_model: String,
    /// The model checks for stale cleanup items run on, and handoffs
    /// written from a session's transcript, as `MODEL/EFFORT`.
    pub prune_model: String,
}

/// The Codex backend: how it runs and what it offers.
pub struct Codex {
    config: CodexConfig,
    /// The models Codex offers.
    models: ModelList,
}

impl Codex {
    pub fn new(config: CodexConfig) -> Codex {
        Codex {
            config,
            models: ModelList::default(),
        }
    }

    /// The model `kind` of job runs on.
    fn job_model(&self, kind: JobKind) -> &str {
        match kind {
            JobKind::Summary | JobKind::Scan | JobKind::NeedsInput => &self.config.job_model,
            JobKind::Prune | JobKind::Handoff => &self.config.prune_model,
        }
    }
}

impl Backend for Codex {
    fn models(&self) -> BoxFuture<'_, Result<Vec<AgentModelInfo>>> {
        self.models
            .get("Codex", || list_models(&self.config.exe))
            .boxed()
    }

    fn turn<'a>(
        &'a self,
        state: &'a Arc<State>,
        session: &'a AgentSession,
        t: Turn<'a>,
        sink: TurnSink<'a>,
    ) -> BoxFuture<'a, Result<AgentStatus>> {
        turn(&self.config.exe, state, session, t, sink).boxed()
    }

    fn structured<'a>(
        &'a self,
        job: &'a JobSpec<'a>,
        cwd: &'a Path,
    ) -> BoxFuture<'a, Result<Value>> {
        async move {
            let home = user_home();
            let model = self.job_model(job.kind);
            structured(&self.config.exe, home.as_deref(), model, job, cwd).await
        }
        .boxed()
    }
}

/// What errors and logs call the agent.
const NAME: &str = "codex";

/// The transcript's name for the tool that runs a command.
const EXEC: &str = "Bash";

/// The transcript's name for the tool that types into a running command.
const STDIN: &str = "Write to command";

/// The transcript's name for the tool that presents a plan.
const PLAN: &str = "ExitPlanMode";

/// The transcript's name for the tool that asks the user questions.
const QUESTIONS: &str = "AskUserQuestion";

/// How long listing the models may take.
const LIST_TIMEOUT: Duration = Duration::from_secs(30);

/// The seconds Codex gives a call of one of Grenadine's MCP tools: a day,
/// since some wait for the user's answer. Its default is a minute.
const TOOL_TIMEOUT: u64 = 24 * 60 * 60;

/// How long Codex gets to say whether it took the last messages sent into a
/// turn that's over.
const STEER_WAIT: Duration = Duration::from_secs(2);

/// The reasoning efforts the picker offers, of the ones a model supports.
const EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];

/// A model as the picker has it, `MODEL/EFFORT`, as its two parts; without
/// one of the `EFFORTS`, it's all the model's name.
fn split_model(value: &str) -> (&str, Option<&str>) {
    match value.rsplit_once('/') {
        Some((model, effort)) if EFFORTS.contains(&effort) => (model, Some(effort)),
        _ => (value, None),
    }
}

/// The picker's value for `model` at `effort`.
fn join_model(model: &str, effort: Option<&str>) -> String {
    match effort {
        Some(effort) if EFFORTS.contains(&effort) => format!("{model}/{effort}"),
        _ => model.to_owned(),
    }
}

/// Starts the conversation with a fresh app-server. The experimental API
/// has the collaboration modes, which plan mode is one of.
async fn initialize(
    rpc: &mut Rpc,
    other: impl FnMut(&Arc<Peer>, Incoming) -> Result<()>,
) -> Result<()> {
    let params = json!({
        "clientInfo": {
            "name": "grenadine",
            "title": "Grenadine",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "capabilities": {"experimentalApi": true},
    });
    rpc.call_with("initialize", params, other).await?;
    rpc.peer.notify("initialized", json!({}));
    Ok(())
}

/// Whether Codex has the sign-in it needs.
async fn signed_in(rpc: &mut Rpc) -> Result<bool> {
    let account = rpc.call("account/read", json!({})).await?;
    Ok(account["requiresOpenaiAuth"] != true || !account["account"].is_null())
}

/// The models Codex offers, each at every effort of `EFFORTS` it supports.
/// Fails when the user isn't signed in, since no turn would work.
async fn list_models(exe: &Path) -> Result<Vec<AgentModelInfo>> {
    // It runs where nothing of anyone else's is loaded from.
    let dir = crate::agent::private_dir()
        .context("can't create a directory for listing Codex's models")?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("app-server").current_dir(dir.path());
    let mut rpc = Rpc::spawn(cmd, NAME).with_context(|| format!("running {}", exe.display()))?;
    let listed = tokio::time::timeout(LIST_TIMEOUT, async {
        initialize(&mut rpc, |_, _| Ok(())).await?;
        if !signed_in(&mut rpc).await? {
            bail!("codex isn't signed in; run `codex login`");
        }
        let mut models = Vec::new();
        let mut cursor = Value::Null;
        loop {
            let page = rpc.call("model/list", json!({"cursor": cursor})).await?;
            models.extend(parse_models(&page));
            cursor = page["nextCursor"].clone();
            if cursor.is_null() {
                break;
            }
        }
        if models.is_empty() {
            bail!("codex listed no models");
        }
        Ok(models)
    })
    .await
    .map_err(|_| anyhow!("codex didn't list its models in time"))
    .and_then(|r| r);
    let stderr = rpc.kill().await;
    listed.map_err(|e| {
        if stderr.is_empty() {
            e
        } else {
            anyhow!("{e:#}:\n{stderr}")
        }
    })
}

/// The models on a page of `model/list`.
fn parse_models(page: &Value) -> Vec<AgentModelInfo> {
    let mut models = Vec::new();
    for m in page["data"].as_array().into_iter().flatten() {
        let Some(id) = m["model"].as_str().or(m["id"].as_str()) else {
            continue;
        };
        let name = m["displayName"].as_str().unwrap_or(id);
        let description = m["description"].as_str().unwrap_or_default();
        let supported: Vec<_> = m["supportedReasoningEfforts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e["reasoningEffort"].as_str())
            .collect();
        let efforts: Vec<_> = EFFORTS.iter().filter(|e| supported.contains(e)).collect();
        if efforts.is_empty() {
            models.push(AgentModelInfo {
                value: id.to_owned(),
                display_name: name.to_owned(),
                description: description.to_owned(),
            });
        }
        for effort in efforts {
            models.push(AgentModelInfo {
                value: join_model(id, Some(effort)),
                display_name: format!("{name} ({effort})"),
                description: description.to_owned(),
            });
        }
    }
    models
}

/// The `turn/start` params that make a turn run in `mode`: when Codex
/// asks, who answers, and what its sandbox allows. `git_dirs` are writable
/// where the worktree is.
///
/// The worktree's git directories are state that every worktree of the
/// clone shares: refs, hooks, the stash, the config, and the other
/// worktrees' `HEAD` and index. Codex keeps them read-only on its own, but
/// then every commit would have to leave the sandbox, which runs it with no
/// restrictions at all.
///
/// In every mode, a command that an `allow` rule of the user's own Codex
/// rules matches runs without asking and outside the sandbox. That's
/// intended: the user chose those commands, and `codex` itself does the
/// same.
fn mode_params(mode: &PermissionMode, git_dirs: &[PathBuf]) -> Value {
    let workspace = |network: bool| {
        json!({
            "type": "workspaceWrite",
            "writableRoots": git_dirs,
            "networkAccess": network,
            "excludeTmpdirEnvVar": false,
            "excludeSlashTmp": false,
        })
    };
    let (policy, reviewer, sandbox) = match mode.as_str() {
        "auto" => ("on-request", "auto_review", workspace(false)),
        "sandboxed" => ("on-request", "user", workspace(false)),
        "plan" => (
            "on-request",
            "user",
            json!({"type": "readOnly", "networkAccess": false}),
        ),
        // The user sees every command before it runs, except the ones
        // their Codex rules allow. Codex doesn't offer to leave the sandbox
        // for the network here, so a command that needs it, like `gh`,
        // would fail even though it was allowed. `session_config` keeps
        // the agent from typing more into a command that runs.
        _ => ("untrusted", "user", workspace(true)),
    };
    json!({
        "approvalPolicy": policy,
        "approvalsReviewer": reviewer,
        "sandboxPolicy": sandbox,
    })
}

/// What the agent is told about its sandbox in the modes whose sandbox has
/// no network. Without it, a model may take a command's network error for
/// an outage and give up, e.g. on posting a review with `gh`.
const NO_NETWORK_NOTE: &str = "Your commands run in a sandbox without network access. When a \
     command needs the network, such as `gh`, `git fetch` or a package download, request \
     escalated sandbox permissions for it right away, rather than trying it in the sandbox \
     first. A network error from a sandboxed command isn't an outage: run it again with \
     escalated permissions.";

/// The app-server config of a session in `worktree`, whose Grenadine MCP
/// server is at `url`. The tools Claude may use without asking don't ask
/// here either.
///
/// The worktree is marked as untrusted, which keeps Codex from loading the
/// config, hooks and rules in its `.codex`. Those can be a pull request
/// author's, and would run commands without asking and outside the sandbox.
/// Without the mark, Codex goes by whether the user trusts the clone, and
/// trusts it by itself if their config sets a writable sandbox. The entry
/// is for the worktree, not the clone, since the most specific one counts.
/// It has to be the path without symlinks, which Codex looks up first.
///
/// Where the user is to see every command, no command gets a terminal.
/// Codex doesn't ask before it types into one that runs in the sandbox, so
/// allowing a shell or a REPL would allow anything. Without a terminal, a
/// command's stdin is closed. That goes for plan mode too, since the thread
/// keeps this config when a plan's approval picks another mode.
fn session_config(url: &str, worktree: &Path, mode: &PermissionMode) -> Value {
    let worktree = worktree
        .canonicalize()
        .unwrap_or_else(|_| worktree.to_owned());
    let tools: serde_json::Map<String, Value> = ALLOWED_TOOLS
        .iter()
        .map(|t| {
            (
                t.trim_start_matches(GRENADINE_TOOLS).to_owned(),
                json!({"approval_mode": "approve"}),
            )
        })
        .collect();
    let mut config = json!({
        "mcp_servers": {"grenadine": {
            "url": url,
            "tool_timeout_sec": TOOL_TIMEOUT,
            "tools": tools,
        }},
        "projects": {worktree.to_string_lossy(): {"trust_level": "untrusted"}},
    });
    if !matches!(mode.as_str(), "auto" | "sandboxed") {
        config["features"] = json!({"unified_exec_tty": false});
    }
    config
}

/// The prefix of grenadine's MCP tools in the transcript.
const GRENADINE_TOOLS: &str = "mcp__grenadine__";

/// A tool use as the transcript has it.
#[derive(Clone, Debug, PartialEq)]
struct ToolUse {
    id: String,
    name: String,
    input: Value,
    /// The change a file tool makes.
    patch: Vec<PatchHunk>,
}

impl ToolUse {
    fn new(id: &str, name: impl Into<String>, input: Value) -> ToolUse {
        ToolUse {
            id: id.to_owned(),
            name: name.into(),
            input,
            patch: Vec::new(),
        }
    }
}

/// The command in a `commandExecution`, which Codex runs in a shell:
/// `/bin/bash -lc 'touch f'` is `touch f`.
fn shell_command(command: &str) -> String {
    match shlex::split(command).as_deref() {
        Some([shell, flag, script])
            if matches!(flag.as_str(), "-lc" | "-c")
                && matches!(
                    shell.rsplit('/').next(),
                    Some("bash" | "sh" | "zsh" | "dash")
                ) =>
        {
            script.clone()
        }
        _ => command.to_owned(),
    }
}

/// The hunks of a unified diff without file headers. What follows the last
/// hunk's lines, like the "Moved to:" of a renamed file, isn't part of it.
fn hunks(diff: &str) -> Vec<PatchHunk> {
    /// The start and length of a range like `-4,3`, or `-4`, whose length
    /// is 1.
    fn range(r: &str) -> Option<(usize, usize)> {
        let r = r.get(1..)?;
        match r.split_once(',') {
            Some((start, len)) => Some((start.parse().ok()?, len.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    }
    let mut hunks: Vec<PatchHunk> = Vec::new();
    // How many old and new lines the hunk still has.
    let (mut old, mut new) = (0, 0);
    for line in diff.lines() {
        if old == 0 && new == 0 {
            let mut words = line.strip_prefix("@@ ").unwrap_or_default().split(' ');
            if let (Some((old_start, o)), Some((new_start, n))) =
                (words.next().and_then(range), words.next().and_then(range))
            {
                (old, new) = (o, n);
                hunks.push(PatchHunk {
                    old_start,
                    new_start,
                    lines: Vec::new(),
                });
            }
            continue;
        }
        match line.as_bytes().first() {
            Some(b'-') => old = old.saturating_sub(1),
            Some(b'+') => new = new.saturating_sub(1),
            Some(b'\\') => continue,
            _ => (old, new) = (old.saturating_sub(1), new.saturating_sub(1)),
        }
        if let Some(h) = hunks.last_mut() {
            h.lines.push(line.to_owned());
        }
    }
    hunks
}

/// The text of a hunk before the change, for `-`, or after it, for `+`.
fn side(hunk: &PatchHunk, sign: char) -> String {
    hunk.lines
        .iter()
        .filter(|l| l.starts_with([' ', sign]))
        .map(|l| format!("{}\n", &l[1..]))
        .collect()
}

/// The transcript's tool use for one file of a `fileChange`.
fn file_tool(id: &str, change: &Value) -> ToolUse {
    let path = change["path"].as_str().unwrap_or_default();
    let diff = change["diff"].as_str().unwrap_or_default();
    match change["kind"]["type"].as_str() {
        // The diff of a new file, and of a deleted one, is its content.
        Some("add") => ToolUse::new(id, "Write", json!({"file_path": path, "content": diff})),
        Some("delete") => ToolUse::new(
            id,
            "Edit",
            json!({
                "file_path": path,
                "old_string": diff,
                "new_string": "",
                "description": "Delete the file",
            }),
        ),
        _ => {
            let patch = hunks(diff);
            let edits: Vec<_> = patch
                .iter()
                .map(|h| json!({"old_string": side(h, '-'), "new_string": side(h, '+')}))
                .collect();
            let (name, mut input) = match edits.as_slice() {
                [edit] => ("Edit", edit.clone()),
                _ => ("MultiEdit", json!({"edits": edits})),
            };
            input["file_path"] = path.into();
            if let Some(to) = change["kind"]["move_path"].as_str() {
                input["description"] = format!("Move the file to {to}").into();
            }
            ToolUse {
                patch,
                ..ToolUse::new(id, name, input)
            }
        }
    }
}

/// The transcript's tool uses for a thread item, none for one that isn't a
/// tool's. A `fileChange` is one for each of its files, the first under
/// the item's own id.
fn tool_uses(item: &Value) -> Vec<ToolUse> {
    let Some(id) = item["id"].as_str() else {
        return Vec::new();
    };
    let text = |field: &str| item[field].as_str().unwrap_or_default();
    match text("type") {
        "commandExecution" => vec![ToolUse::new(
            id,
            EXEC,
            json!({"command": shell_command(text("command"))}),
        )],
        "fileChange" => item["changes"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, change)| match i {
                0 => file_tool(id, change),
                _ => file_tool(&format!("{id}#{i}"), change),
            })
            .collect(),
        "mcpToolCall" => vec![ToolUse::new(
            id,
            format!("mcp__{}__{}", text("server"), text("tool")),
            item["arguments"].clone(),
        )],
        "webSearch" => vec![ToolUse::new(
            id,
            "WebSearch",
            json!({"query": text("query")}),
        )],
        "imageView" => vec![ToolUse::new(id, "Read", json!({"file_path": text("path")}))],
        "collabAgentToolCall" => vec![ToolUse::new(
            id,
            "Agent",
            json!({"description": text("tool"), "prompt": text("prompt")}),
        )],
        _ => Vec::new(),
    }
}

/// What a finished tool item says, and whether it failed.
fn tool_result(item: &Value) -> (String, bool) {
    let status = item["status"].as_str().unwrap_or_default();
    let failed = matches!(status, "failed" | "declined");
    let content = match item["type"].as_str() {
        Some("commandExecution") => item["aggregatedOutput"].as_str().unwrap_or_default().into(),
        Some("mcpToolCall") => match item["error"]["message"].as_str() {
            Some(e) => e.to_owned(),
            None => item["result"]["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| c["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        },
        _ => String::new(),
    };
    if content.is_empty() && status == "declined" {
        return ("It wasn't allowed.".into(), true);
    }
    // An MCP tool that reports an error of its own completes all the same.
    (content, failed || item["result"]["isError"] == true)
}

/// The turn's tool uses by their items' ids, shared with the tasks that
/// answer the requests about them.
type Tools = Arc<Mutex<HashMap<String, Item>>>;

/// What the turn remembers of a tool's item.
struct Item {
    uses: Vec<ToolUse>,
    /// Whether it still runs, or waits for its approval.
    running: bool,
    /// Whether the user has been asked about it.
    asked: bool,
    /// Whether Codex asks before it types into this command, as it does for
    /// one outside the sandbox. The cards show the text then.
    asks_stdin: bool,
}

/// How many tokens a thread has used.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Tokens {
    total_tokens: f64,
}

/// A plan Codex proposed: its item's id and its text.
struct Plan {
    id: String,
    text: String,
}

/// How a turn of the app-server ended.
#[derive(Debug, PartialEq)]
enum Ended {
    Completed,
    Interrupted,
    Failed(String),
}

/// The events that the app-server's notifications mean for the
/// transcript, tracked across a turn.
#[derive(Default)]
struct Updates {
    /// The session's thread. Others are its subagents'.
    thread: String,
    tools: Tools,
    /// The answer streamed so far that no finished message has replaced.
    text: String,
    /// What each thread had used before this process ran it, and its total
    /// since; subagents have threads of their own.
    tokens: HashMap<String, (f64, f64)>,
    /// The latest plan, until the user has been asked about it.
    plan: Option<Plan>,
    /// The app-server's turn, and how it ended once it has.
    turn: Option<String>,
    ended: Option<Ended>,
}

impl Updates {
    /// The tokens the turn has used so far; `None` before Codex said.
    fn cost(&self) -> Option<f64> {
        (!self.tokens.is_empty()).then(|| self.tokens.values().map(|(base, t)| t - base).sum())
    }

    /// The events `n` means.
    fn update(&mut self, n: &Notification) -> Vec<AgentEventKind> {
        let p = &n.params;
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        let thread = p["threadId"].as_str().unwrap_or_default();
        let own = thread == self.thread;
        match n.method.as_str() {
            "thread/tokenUsage/updated" => return self.usage(thread, own, p),
            "item/started" => return self.started(thread, own, &p["item"]),
            "item/completed" if own => return self.completed(&p["item"]),
            "item/commandExecution/terminalInteraction" => return self.typed(thread, own, p),
            "item/agentMessage/delta" if own => {
                let delta = text(&p["delta"]);
                self.text += &delta;
                return vec![AgentEventKind::TextDelta(delta)];
            }
            "item/reasoning/summaryTextDelta" if own => {
                return vec![AgentEventKind::ThinkingDelta(text(&p["delta"]))];
            }
            "item/reasoning/summaryPartAdded" if own && p["summaryIndex"] != 0 => {
                return vec![AgentEventKind::ThinkingDelta("\n\n".into())];
            }
            // Only the turn the client started ends its wait.
            "turn/completed" if own && p["turn"]["id"].as_str() == self.turn.as_deref() => {
                self.ended = Some(match p["turn"]["status"].as_str() {
                    Some("completed") => Ended::Completed,
                    Some("interrupted") => Ended::Interrupted,
                    _ => Ended::Failed(error_message(&p["turn"]["error"])),
                });
                return self.flush();
            }
            _ => {}
        }
        Vec::new()
    }

    /// The answer in progress, e.g. of a turn that was interrupted.
    fn flush(&mut self) -> Vec<AgentEventKind> {
        let text = std::mem::take(&mut self.text);
        (!text.is_empty())
            .then_some(AgentEventKind::Text(text))
            .into_iter()
            .collect()
    }

    fn usage(&mut self, thread: &str, own: bool, p: &Value) -> Vec<AgentEventKind> {
        let usage = &p["tokenUsage"];
        // A resumed thread first reports what its earlier turns used.
        if own && (self.turn.is_none() || p["turnId"].as_str() != self.turn.as_deref()) {
            return Vec::new();
        }
        let tokens = |v: &Value| Tokens::deserialize(v).unwrap_or_default().total_tokens;
        let (total, last) = (tokens(&usage["total"]), tokens(&usage["last"]));
        // The first report counts one request, so the rest of the total is
        // from before.
        let entry = self
            .tokens
            .entry(thread.to_owned())
            .or_insert((total - last, total));
        entry.1 = entry.1.max(total);
        if !own {
            return Vec::new();
        }
        vec![AgentEventKind::Usage {
            tokens: Some(last as u64),
            window: usage["modelContextWindow"].as_u64(),
        }]
    }

    fn started(&mut self, thread: &str, own: bool, item: &Value) -> Vec<AgentEventKind> {
        // What was searched for is only known at the end.
        if item["type"] == "webSearch" {
            return Vec::new();
        }
        self.remember(item);
        events_for(&tool_uses(item), (!own).then_some(thread))
    }

    /// What the agent typed into a running command, which no item has.
    fn typed(&self, thread: &str, own: bool, p: &Value) -> Vec<AgentEventKind> {
        let stdin = p["stdin"].as_str().unwrap_or_default();
        // Without a text, the agent only waits for more output.
        if stdin.is_empty() {
            return Vec::new();
        }
        let command = {
            let tools = self.tools.lock().unwrap();
            let item = p["itemId"].as_str().and_then(|id| tools.get(id));
            if item.is_some_and(|i| i.asks_stdin) {
                return Vec::new();
            }
            item.map(|i| i.uses[0].input["command"].clone())
        };
        let input = json!({"command": command, "stdin": stdin});
        let tool = ToolUse::new(&approval_id("stdin"), STDIN, input);
        let mut events = events_for(std::slice::from_ref(&tool), (!own).then_some(thread));
        if own {
            // What the command prints is in its own result.
            events.push(AgentEventKind::ToolResult {
                id: tool.id,
                content: String::new(),
                is_error: false,
                patch: Vec::new(),
                images: Vec::new(),
            });
        }
        events
    }

    /// Remembers a tool's item as running.
    fn remember(&mut self, item: &Value) {
        let uses = tool_uses(item);
        if let (Some(id), false) = (item["id"].as_str(), uses.is_empty()) {
            self.tools.lock().unwrap().insert(
                id.to_owned(),
                Item {
                    uses,
                    running: true,
                    asked: false,
                    asks_stdin: false,
                },
            );
        }
    }

    fn completed(&mut self, item: &Value) -> Vec<AgentEventKind> {
        let id = item["id"].as_str().unwrap_or_default();
        match item["type"].as_str().unwrap_or_default() {
            "agentMessage" => {
                self.text.clear();
                let text = item["text"].as_str().unwrap_or_default();
                return (!text.is_empty())
                    .then(|| AgentEventKind::Text(text.to_owned()))
                    .into_iter()
                    .collect();
            }
            "reasoning" => {
                let summary: Vec<_> = item["summary"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                return (!summary.is_empty())
                    .then(|| AgentEventKind::Thinking(summary.join("\n\n")))
                    .into_iter()
                    .collect();
            }
            "plan" => {
                let text = item["text"].as_str().unwrap_or_default().to_owned();
                let event = ToolUse::new(id, PLAN, json!({"plan": text}));
                self.plan = Some(Plan {
                    id: id.to_owned(),
                    text,
                });
                return events_for(&[event], None);
            }
            _ => {}
        }
        let uses = tool_uses(item);
        let mut events = Vec::new();
        if item["type"] == "webSearch" {
            events = events_for(&uses, None);
        }
        if let Some(tool) = self.tools.lock().unwrap().get_mut(id) {
            tool.running = false;
        }
        let (content, is_error) = tool_result(item);
        events.extend(uses.into_iter().map(|u| AgentEventKind::ToolResult {
            id: u.id,
            content: content.clone(),
            is_error,
            // A change that wasn't made has no place in the file.
            patch: if is_error { Vec::new() } else { u.patch },
            images: Vec::new(),
        }));
        events
    }
}

/// The events of tool uses that `parent`, a subagent, made, or the
/// session's own agent.
fn events_for(uses: &[ToolUse], parent: Option<&str>) -> Vec<AgentEventKind> {
    uses.iter()
        .map(|u| AgentEventKind::ToolUse {
            id: u.id.clone(),
            name: u.name.clone(),
            input: u.input.to_string(),
            parent: parent.map(str::to_owned),
        })
        .collect()
}

/// What a failed turn's `error` says.
fn error_message(error: &Value) -> String {
    let message = error["message"].as_str().unwrap_or("the turn failed");
    match error["additionalDetails"].as_str() {
        Some(details) if !details.is_empty() => format!("{message}\n{details}"),
        _ => message.to_owned(),
    }
}

/// The app-server's side of a turn that the tasks answering its requests,
/// and whatever stops the turn, share.
struct Link {
    peer: Arc<Peer>,
    thread: String,
    active: Mutex<Active>,
    /// Ends a wait for the user between two turns of the app-server.
    interrupt: tokio::sync::Notify,
}

#[derive(Default)]
struct Active {
    /// The app-server's running turn.
    turn: Option<String>,
    /// Whether the turn was stopped, maybe before the app-server ran it.
    stopped: bool,
    /// The messages sent into the running turn that Codex hasn't taken
    /// yet, by their requests' ids, which are in the order they were sent.
    steers: BTreeMap<u64, Steer>,
}

/// A message for the agent while its turn runs.
enum Steer {
    /// What the user wrote when they denied a request.
    Feedback(String),
    /// What they sent to steer the turn, under the id it's shown with.
    Hint(String, Hint),
}

impl Link {
    /// Stops the turn; harmless when nothing runs.
    fn stop(&self) {
        let mut active = self.active.lock().unwrap();
        active.stopped = true;
        self.interrupt_turn(&active);
        self.interrupt.notify_one();
    }

    fn interrupt_turn(&self, active: &Active) {
        if let Some(turn) = &active.turn {
            self.peer.request(
                "turn/interrupt",
                json!({"threadId": self.thread, "turnId": turn}),
            );
        }
    }

    /// The app-server runs `turn` now, or none. A stop that came before
    /// takes effect on it.
    fn running(&self, turn: Option<&str>) {
        let mut active = self.active.lock().unwrap();
        active.turn = turn.map(str::to_owned);
        if active.stopped {
            self.interrupt_turn(&active);
        }
    }

    /// Sends the agent `input`, which says what `steer` does, while its
    /// turn runs. Without a running turn, `steer` comes back.
    fn steer(&self, input: Vec<Value>, steer: Steer) -> Result<(), Box<Steer>> {
        let mut active = self.active.lock().unwrap();
        let Some(turn) = &active.turn else {
            return Err(Box::new(steer));
        };
        let mut params = json!({
            "threadId": self.thread,
            "expectedTurnId": turn,
            "input": input,
        });
        if let Steer::Hint(id, _) = &steer {
            // The message's item in the thread has it too.
            params["clientUserMessageId"] = id.as_str().into();
        }
        let id = self.peer.request("turn/steer", params);
        active.steers.insert(id, steer);
        Ok(())
    }

    /// The message that the answer to the request `id` is about, if it's
    /// about one.
    fn answered(&self, id: &RequestId) -> Option<Steer> {
        let RequestId::Number(id) = id else {
            return None;
        };
        self.active.lock().unwrap().steers.remove(id)
    }

    /// Whether Codex still has to say if it takes a message.
    fn steering(&self) -> bool {
        !self.active.lock().unwrap().steers.is_empty()
    }
}

/// A piece of text in a turn's input.
fn text_input(text: &str) -> Value {
    json!({"type": "text", "text": text, "text_elements": []})
}

/// What a turn tracks while it talks to the app-server.
struct TurnCtx<'a, 'b> {
    state: &'b Arc<State>,
    session: &'b AgentSession,
    sink: &'b mut TurnSink<'a>,
    updates: Updates,
    /// The mode the app-server's turn runs in.
    mode: PermissionMode,
    /// The tasks that answer the app-server's requests, and the one that
    /// stops the turn when the server shuts down; they end with the turn.
    tasks: JoinSet<()>,
    /// Set once the thread is known.
    link: Option<Arc<Link>>,
    /// The hints the transcript shows as on their way to the agent.
    shown: Vec<String>,
    /// The hints the agent got before Codex said it takes them.
    early: Vec<String>,
}

impl TurnCtx<'_, '_> {
    fn handle(&mut self, peer: &Arc<Peer>, m: Incoming) -> Result<()> {
        match m {
            Incoming::Notification(n) => {
                for e in self.updates.update(&n) {
                    self.sink.event(e)?;
                }
                let item = &n.params["item"];
                if n.method == "item/started"
                    && item["type"] == "userMessage"
                    && let Some(id) = item["clientId"].as_str()
                {
                    self.delivered(id)?;
                }
                // Costs are billed as they're reported, so a turn that
                // never ends pays for what it used too.
                if let Some(cost) = self.updates.cost() {
                    self.sink.bill(cost)?;
                }
            }
            Incoming::Request(r) => self.request(peer, r),
            Incoming::Response(r) => {
                let steer = self.link.as_ref().and_then(|l| l.answered(&r.id));
                match steer {
                    Some(steer) if r.error.is_some() => self.queue(steer),
                    Some(Steer::Hint(id, hint)) => self.show(id, hint)?,
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Sends what the running turn didn't take as the next prompt.
    fn queue(&self, steer: Steer) {
        let id = &self.session.id;
        match steer {
            Steer::Hint(_, hint) => requeue_hint(self.state, id, hint),
            // Nobody reads the turns it would start in an unattended
            // review.
            Steer::Feedback(_) if self.session.kind == SessionKind::AutoReview => {}
            Steer::Feedback(text) => queue_next(self.state, id, text, None),
        }
    }

    /// Sends the running turn a hint from the user.
    async fn hint(&mut self, hint: Hint) {
        let id = &self.session.id;
        let attachments = self.state.agents.attachments();
        let attached = crate::attachments::note(attachments, id, &hint.attachments);
        let input = user_input(
            self.state,
            id,
            &hint.prompt,
            &hint.images,
            attached.as_deref(),
            None,
        )
        .await;
        let steer = Steer::Hint(uuid(), hint);
        let left = match (&self.link, input) {
            (Some(link), Ok(input)) => link.steer(input, steer).err(),
            (_, input) => {
                if let Err(e) = input {
                    tracing::warn!("agent {id}: hint: {e:#}");
                }
                Some(Box::new(steer))
            }
        };
        if let Some(steer) = left {
            self.queue(*steer);
        }
    }

    /// Shows a hint that Codex takes.
    fn show(&mut self, id: String, hint: Hint) -> Result<()> {
        self.sink.event(AgentEventKind::Hint {
            id: id.clone(),
            prompt: hint.prompt,
            images: hint.images,
            attachments: hint.attachments,
        })?;
        self.shown.push(id.clone());
        if self.early.contains(&id) {
            self.delivered(&id)?;
        }
        Ok(())
    }

    /// The agent got the hint `id`.
    fn delivered(&mut self, id: &str) -> Result<()> {
        let Some(i) = self.shown.iter().position(|s| s == id) else {
            self.early.push(id.to_owned());
            return Ok(());
        };
        self.shown.remove(i);
        self.sink
            .event(AgentEventKind::HintDelivered { id: id.to_owned() })
    }

    /// Settles the messages sent into the app-server's turn, which is
    /// over: Codex still says of each whether it took it, and what it
    /// doesn't is the next prompt.
    async fn settle(&mut self, rpc: &mut Rpc, link: &Link) -> Result<()> {
        let peer = rpc.peer.clone();
        let answered = tokio::time::timeout(STEER_WAIT, async {
            while link.steering() {
                match rpc.next().await {
                    Some(m) => self.handle(&peer, m)?,
                    None => break,
                }
            }
            anyhow::Ok(())
        })
        .await;
        if let Ok(answered) = answered {
            answered?;
        }
        let left = std::mem::take(&mut link.active.lock().unwrap().steers);
        for steer in left.into_values() {
            self.queue(steer);
        }
        for id in std::mem::take(&mut self.shown) {
            self.sink.event(AgentEventKind::HintDropped { id })?;
        }
        Ok(())
    }

    /// Answers the request `r` the app-server made, on a task of its own.
    fn request(&mut self, peer: &Arc<Peer>, r: Request) {
        let Some(link) = self.link.clone() else {
            peer.respond_error(&r.id, -32601, "unknown method");
            return;
        };
        let asker = Asker {
            state: self.state.clone(),
            id: self.session.id.clone(),
            link,
            tools: self.updates.tools.clone(),
            worktree: PathBuf::from(&self.session.worktree),
            may_leave_sandbox: mode_params(&self.mode, &[])["approvalPolicy"] == "on-request",
        };
        match r.method.as_str() {
            "item/commandExecution/requestApproval" => {
                self.tasks.spawn(asker.command(r));
            }
            "item/fileChange/requestApproval" => {
                self.tasks.spawn(asker.file_change(r));
            }
            "mcpServer/elicitation/request" => {
                self.tasks.spawn(asker.elicitation(r));
            }
            "item/tool/requestUserInput" => {
                self.tasks.spawn(asker.questions(r));
            }
            // More access for the whole turn; Codex asks for each command
            // instead.
            "item/permissions/requestApproval" => {
                peer.respond(&r.id, json!({"permissions": {}, "scope": "turn"}));
            }
            _ => peer.respond_error(&r.id, -32601, "unknown method"),
        }
    }
}

/// Answers a request of the app-server's with the user's decision. Each
/// runs on a task the turn owns, so a request still waiting when the turn
/// ends is dropped, and with it the card's pending request.
struct Asker {
    state: Arc<State>,
    id: String,
    link: Arc<Link>,
    tools: Tools,
    worktree: PathBuf,
    /// Whether a command that asks may be asking to leave the sandbox. In
    /// the other modes every command asks, and Codex's reason says when
    /// it's about the sandbox.
    may_leave_sandbox: bool,
}

impl Asker {
    /// Asks the user about a tool use.
    async fn ask(&self, id: &str, name: &str, input: &Value) -> Option<Decision> {
        await_approval(&self.state, &self.id, id, name, input, Vec::new()).await
    }

    /// Tells the agent what the user wrote when they denied its request,
    /// which has no place for it. The interrupt's own denials aren't the
    /// user's words.
    fn feedback(&self, d: Option<Decision>) {
        let Some(message) = d
            .filter(|d| !d.allow)
            .and_then(|d| d.message)
            .filter(|m| !m.trim().is_empty())
        else {
            return;
        };
        if self.state.agents.interrupted(&self.id) {
            return;
        }
        let review = matches!(
            self.state.db.agent(&self.id),
            Ok(Some(s)) if s.kind == SessionKind::AutoReview
        );
        let input = vec![text_input(&message)];
        let sent = self.link.steer(input, Steer::Feedback(message.clone()));
        if sent.is_err() && !review {
            queue_next(&self.state, &self.id, message, None);
        }
    }

    /// Answers a request that takes a `decision` with the user's, then
    /// passes their feedback on.
    fn decide(&self, rpc_id: &RequestId, d: Option<Decision>) {
        let allow = d.as_ref().is_some_and(|d| d.allow);
        let decision = if allow { "accept" } else { "decline" };
        self.link
            .peer
            .respond(rpc_id, json!({"decision": decision}));
        self.feedback(d);
    }

    async fn command(self, r: Request) {
        let p = &r.params;
        let text = |field: &str| p[field].as_str().filter(|s| !s.is_empty());
        // A command that failed in the sandbox asks again to run outside
        // it, under an id of its own.
        let id = text("approvalId")
            .or(text("itemId"))
            .map_or_else(|| approval_id("request"), str::to_owned);
        let (name, mut input) = command_input(p, |item| {
            let tools = self.tools.lock().unwrap();
            Some(tools.get(item)?.uses.first()?.input.clone())
        });
        if name == STDIN
            && let Some(item) = text("itemId")
            && let Some(item) = self.tools.lock().unwrap().get_mut(item)
        {
            item.asks_stdin = true;
        }
        let leaves = self.may_leave_sandbox && name == EXEC;
        if let Some(d) = command_description(p, &self.worktree, leaves) {
            input["description"] = d.into();
        }
        let decision = self.ask(&id, name, &input).await;
        self.decide(&r.id, decision);
    }

    /// Asks about each file of the change in turn, since a card shows one;
    /// all of them have to be allowed.
    async fn file_change(self, r: Request) {
        let item = r.params["itemId"].as_str().unwrap_or_default();
        let uses = {
            let tools = self.tools.lock().unwrap();
            tools.get(item).map(|t| t.uses.clone()).unwrap_or_default()
        };
        // A change nobody can see isn't allowed.
        let mut decision = None;
        for mut u in uses {
            // After what else the change does, like moving the file, which
            // the user has to see too.
            if let Some(reason) = r.params["reason"].as_str().filter(|r| !r.is_empty()) {
                u.input["description"] = match u.input["description"].as_str() {
                    Some(note) => format!("{note}. {reason}"),
                    None => reason.to_owned(),
                }
                .into();
            }
            decision = self.ask(&u.id, &u.name, &u.input).await;
            if !decision.as_ref().is_some_and(|d| d.allow) {
                break;
            }
        }
        self.decide(&r.id, decision);
    }

    /// Asks about an MCP tool call, which comes as an empty form. Forms of
    /// the MCP servers' own are declined.
    async fn elicitation(self, r: Request) {
        let p = &r.params;
        let (server, tool) = (p["serverName"].as_str(), p["_meta"]["tool_name"].as_str());
        let (Some(server), Some(tool)) = (server, tool) else {
            self.link
                .peer
                .respond(&r.id, json!({"action": "decline", "content": null}));
            return;
        };
        let name = format!("mcp__{server}__{tool}");
        let input = &p["_meta"]["tool_params"];
        // The request doesn't say which call it's for.
        let call = {
            let mut tools = self.tools.lock().unwrap();
            let mut waiting: Vec<_> = tools
                .values_mut()
                .filter(|t| t.running && !t.asked && t.uses[0].name == name)
                .collect();
            let at = waiting
                .iter()
                .position(|t| t.uses[0].input == *input)
                .or((!waiting.is_empty()).then_some(0));
            at.map(|at| {
                waiting[at].asked = true;
                waiting[at].uses[0].id.clone()
            })
        };
        let id = call.unwrap_or_else(|| approval_id("request"));
        let decision = self.ask(&id, &name, input).await;
        let allow = decision.as_ref().is_some_and(|d| d.allow);
        let answer = if allow {
            json!({"action": "accept", "content": {}})
        } else {
            json!({"action": "decline", "content": null})
        };
        self.link.peer.respond(&r.id, answer);
        self.feedback(decision);
    }

    async fn questions(self, r: Request) {
        let id = r.params["itemId"]
            .as_str()
            .map_or_else(|| approval_id("request"), str::to_owned);
        let questions = &r.params["questions"];
        let input = question_input(questions);
        let decision = self.ask(&id, QUESTIONS, &input).await;
        let answers = decision
            .as_ref()
            .filter(|d| d.allow)
            .and_then(|d| d.answers.as_ref())
            .map_or_else(|| json!({}), |a| question_answers(questions, a));
        self.link.peer.respond(&r.id, json!({"answers": answers}));
        self.feedback(decision);
    }
}

/// The transcript's name and input for a command's approval request.
/// `known` has the input of the command's item, for a request that doesn't
/// repeat the command.
fn command_input(p: &Value, known: impl Fn(&str) -> Option<Value>) -> (&'static str, Value) {
    let command = p["command"].as_str().map(shell_command);
    let network = &p["networkApprovalContext"];
    if let Some(host) = network["host"].as_str() {
        return (
            "Network access",
            json!({"host": host, "protocol": network["protocol"], "command": command}),
        );
    }
    let input = match command {
        Some(c) => json!({"command": c}),
        None => p["itemId"]
            .as_str()
            .and_then(known)
            .unwrap_or_else(|| json!({"command": ""})),
    };
    match p["kind"].as_str() {
        // It types into a command that already runs.
        Some("writeStdin") => (STDIN, input),
        _ => (EXEC, input),
    }
}

/// What the card says about a command besides the command: where it runs,
/// unless that's the worktree, whether it may leave the sandbox, and
/// Codex's reason for asking. The reason is last, since the agent writes it
/// and could bury the rest.
fn command_description(p: &Value, worktree: &Path, may_leave_sandbox: bool) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(cwd) = p["cwd"].as_str()
        && Path::new(cwd) != worktree
    {
        parts.push(format!("Runs in {cwd}."));
    }
    // Codex also asks about dangerous commands like `rm -rf`, which stay in
    // the sandbox, and its request doesn't say which of the two it is.
    if may_leave_sandbox {
        parts.push("May run outside the sandbox.".to_owned());
    }
    if let Some(reason) = p["reason"].as_str().filter(|r| !r.is_empty()) {
        parts.push(reason.to_owned());
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// The input of the transcript's question card for Codex's `questions`.
fn question_input(questions: &Value) -> Value {
    let questions: Vec<_> = questions
        .as_array()
        .into_iter()
        .flatten()
        .map(|q| {
            json!({
                "question": q["question"],
                "header": q["header"],
                "multiSelect": false,
                "options": q["options"].as_array().cloned().unwrap_or_default(),
            })
        })
        .collect();
    json!({"questions": questions})
}

/// The user's `answers`, which are keyed by each question's text, keyed by
/// the ids of Codex's `questions`.
fn question_answers(questions: &Value, answers: &BTreeMap<String, Vec<String>>) -> Value {
    questions
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|q| {
            let given = answers.get(q["question"].as_str()?)?;
            Some((q["id"].as_str()?.to_owned(), json!({"answers": given})))
        })
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// Runs `t` as a turn of `session` and returns the status the session ends
/// up in; `sink` gets what the turn's output means for the transcript.
async fn turn(
    exe: &Path,
    state: &Arc<State>,
    session: &AgentSession,
    t: Turn<'_>,
    mut sink: TurnSink<'_>,
) -> Result<AgentStatus> {
    let mut cmd = backend_command(state, session, exe);
    cmd.arg("app-server");
    let mut rpc = Rpc::spawn(cmd, NAME).with_context(|| format!("can't run {}", exe.display()))?;
    let (result, cost) = {
        let mut ctx = TurnCtx {
            state,
            session,
            sink: &mut sink,
            updates: Updates::default(),
            mode: t.mode.clone(),
            tasks: JoinSet::new(),
            link: None,
            shown: Vec::new(),
            early: Vec::new(),
        };
        let result = run_turn(&mut rpc, &t, &mut ctx).await;
        (result, ctx.updates.cost())
    };
    // The turn is over; stdin closing lets the app-server go on its own.
    let (exit, stderr) = rpc.close().await?;
    let explain = |message: String| {
        if stderr.is_empty() {
            format!("{message} ({exit})")
        } else {
            format!("{message} ({exit}):\n{stderr}")
        }
    };
    let error = match result.map_err(|e| anyhow!(explain(format!("{e:#}"))))? {
        // The interrupt's TurnEnded comes from `finish`.
        Ended::Interrupted => None,
        Ended::Completed => Some(None),
        Ended::Failed(e) => Some(Some(e)),
    };
    if let Some(error) = error {
        sink.event(AgentEventKind::TurnEnded { error, cost })?;
    }
    sink.finish(|| explain("codex didn't finish the turn".into()))
}

/// The handshake and the prompt of one turn, which goes on as another turn
/// of the app-server's once the user has answered a plan.
async fn run_turn(rpc: &mut Rpc, t: &Turn<'_>, ctx: &mut TurnCtx<'_, '_>) -> Result<Ended> {
    let (state, session) = (ctx.state.clone(), ctx.session);
    let id = &session.id;
    let worktree = Path::new(&session.worktree);
    initialize(rpc, |peer, m| ctx.handle(peer, m)).await?;

    // The skills are the commands a prompt can start with. A turn runs
    // without them too.
    let skills = rpc
        .call_with(
            "skills/list",
            json!({"cwds": [&session.worktree]}),
            |peer, m| ctx.handle(peer, m),
        )
        .await
        .map(|r| parse_skills(&r));
    match &skills {
        Ok(skills) => {
            let names: Vec<_> = skills.keys().cloned().collect();
            ctx.sink.commands(AgentBackend::Codex, &names)?;
        }
        Err(e) => tracing::warn!("agent {id}: {e:#}"),
    }

    let (model, effort) = match t.model.as_deref() {
        None | Some("default") => (None, None),
        Some(m) => {
            let (model, effort) = split_model(m);
            (Some(model), effort)
        }
    };
    let resumed = state.db.backend_session(id)?;
    let mut params = json!({
        "cwd": session.worktree,
        "config": session_config(t.mcp_url, worktree, t.mode),
    });
    if let Some(model) = model {
        params["model"] = model.into();
    }
    let method = if let Some(thread) = &resumed {
        params["threadId"] = thread.as_str().into();
        params["excludeTurns"] = true.into();
        "thread/resume"
    } else {
        "thread/start"
    };
    let opened = rpc
        .call_with(method, params, |peer, m| ctx.handle(peer, m))
        .await?;
    let thread = opened["thread"]["id"]
        .as_str()
        .ok_or_else(|| anyhow!("{method} didn't name the thread"))?
        .to_owned();
    // Plan mode is a collaboration mode, which has to name the model.
    let model = model
        .or(opened["model"].as_str())
        .unwrap_or_default()
        .to_owned();
    let effort = effort
        .or(opened["reasoningEffort"].as_str())
        .map(str::to_owned);

    ctx.updates.thread = thread.clone();
    let link = Arc::new(Link {
        peer: rpc.peer.clone(),
        thread: thread.clone(),
        active: Mutex::default(),
        interrupt: tokio::sync::Notify::new(),
    });
    ctx.link = Some(link.clone());
    let stopper = Stopper::new({
        let link = link.clone();
        move || link.stop()
    });
    state.agents.set_stopper(id, stopper.clone());
    ctx.tasks.spawn({
        let state = state.clone();
        async move {
            state.shutdown.cancelled().await;
            stopper.stop();
        }
    });
    let stopped = || state.agents.interrupted(id) || state.shutdown.is_cancelled();

    let git_dirs = crate::antigravity::linked_git_dirs(worktree);
    let mut mode = t.mode.clone();
    let mut input = prompt_input(&state, id, t, skills.as_ref().ok()).await?;
    let mut started = false;
    loop {
        // A stop that came before had nothing to interrupt.
        if stopped() {
            return Ok(Ended::Interrupted);
        }
        ctx.mode = mode.clone();
        let mut params = mode_params(&mode, &git_dirs);
        params["threadId"] = thread.as_str().into();
        params["input"] = input.into();
        params["summary"] = "auto".into();
        // It sticks to the thread, so every turn sets it.
        params["collaborationMode"] = json!({
            "mode": if mode == PermissionMode::plan() { "plan" } else { "default" },
            "settings": {
                "model": model,
                "reasoning_effort": effort,
                "developer_instructions": null,
            },
        });
        ctx.updates.ended = None;
        ctx.updates.plan = None;
        let result = rpc
            .call_with("turn/start", params, |peer, m| ctx.handle(peer, m))
            .await?;
        let turn = result["turn"]["id"]
            .as_str()
            .ok_or_else(|| anyhow!("turn/start didn't name the turn"))?;
        ctx.updates.turn = Some(turn.to_owned());
        link.running(Some(turn));
        if !started {
            // A thread that never ran a turn can't be resumed, so it only
            // counts from here.
            let model = (!model.is_empty()).then(|| join_model(&model, effort.as_deref()));
            ctx.sink.started(&thread, model)?;
            started = true;
        }
        // The user's prompts steer the turn while the app-server runs it.
        // While a plan waits for them they're queued.
        let mut hints = state.agents.open_hints(id);
        let mut result = follow_turn(rpc, ctx, &mut hints).await;
        link.running(None);
        // Also after an error, or the page would show hints as on their
        // way.
        result = result.and(ctx.settle(rpc, &link).await);
        // Only now, since the hints that haven't been sent are newer than
        // the ones `settle` queues.
        close_hints(&state, id, &mut hints);
        result?;
        let ended = ctx.updates.ended.take().unwrap_or(Ended::Interrupted);
        // A plan ends the app-server's turn. It's the user's to answer, and
        // their answer is the next one's prompt.
        let plan = ctx.updates.plan.take();
        let (Ended::Completed, Some(plan)) = (&ended, plan) else {
            return Ok(ended);
        };
        let input_shown = json!({"plan": plan.text});
        let decision = tokio::select! {
            d = await_approval(&state, id, &plan.id, PLAN, &input_shown, Vec::new()) => d,
            _ = link.interrupt.notified() => None,
        };
        let Some(answer) = decision.and_then(|d| plan_answer(&state, id, d)) else {
            return Ok(ended);
        };
        if let Some(picked) = answer.mode {
            set_turn_mode(&state, id, &picked);
            mode = picked;
        }
        input = vec![text_input(&answer.prompt)];
    }
}

/// Takes what the app-server sends until its turn has ended, and passes
/// the user's `hints` on to it.
async fn follow_turn(
    rpc: &mut Rpc,
    ctx: &mut TurnCtx<'_, '_>,
    hints: &mut mpsc::UnboundedReceiver<Hint>,
) -> Result<()> {
    let peer = rpc.peer.clone();
    let mut taking = true;
    while ctx.updates.ended.is_none() {
        tokio::select! {
            m = rpc.next() => match m {
                Some(m) => ctx.handle(&peer, m)?,
                None => bail!("codex closed its stdout"),
            },
            hint = hints.recv(), if taking => match hint {
                Some(hint) => ctx.hint(hint).await,
                // The user stopped the turn.
                None => taking = false,
            },
        }
    }
    Ok(())
}

/// The enabled skills in the answer to `skills/list`, as each one's path
/// by its name.
fn parse_skills(result: &Value) -> BTreeMap<String, String> {
    let entries = result["data"].as_array().into_iter().flatten();
    entries
        .flat_map(|e| e["skills"].as_array().into_iter().flatten())
        .filter(|s| s["enabled"] != false)
        .filter_map(|s| {
            Some((
                s["name"].as_str()?.to_owned(),
                s["path"].as_str()?.to_owned(),
            ))
        })
        .collect()
}

/// The first input of a turn: the notes, then the prompt. The notes go
/// here since a resumed thread keeps the developer instructions it started
/// with.
async fn prompt_input(
    state: &State,
    id: &str,
    t: &Turn<'_>,
    skills: Option<&BTreeMap<String, String>>,
) -> Result<Vec<Value>> {
    let mut input = Vec::new();
    let mut notes: Vec<&str> = t.notes.iter().map(String::as_str).collect();
    if mode_params(t.mode, &[])["sandboxPolicy"]["networkAccess"] == false {
        notes.push(NO_NETWORK_NOTE);
    }
    if !notes.is_empty() {
        input.push(text_input(&notes.join("\n\n")));
    }
    input.extend(user_input(state, id, t.prompt, t.images, t.attached, skills).await?);
    Ok(input)
}

/// What the user sends as input: the images, what the agent is told about
/// the attached files, then the prompt. One that starts with a skill,
/// `/name`, runs it the way Codex has it, `$name`.
async fn user_input(
    state: &State,
    id: &str,
    prompt: &str,
    images: &[String],
    attached: Option<&str>,
    skills: Option<&BTreeMap<String, String>>,
) -> Result<Vec<Value>> {
    let mut input = Vec::new();
    for name in images {
        let path = std::path::absolute(state.agents.images().join(id).join(name))?;
        // Codex leaves an image it can't read out without a word.
        if !tokio::fs::try_exists(&path).await.unwrap_or(false) {
            bail!("can't read the image {name}");
        }
        input.push(json!({"type": "localImage", "path": path}));
    }
    if let Some(attached) = attached {
        input.push(text_input(attached));
    }
    if !prompt.trim().is_empty() {
        let skill = leading_command(prompt).and_then(|name| Some((name, skills?.get(name)?)));
        match skill {
            Some((name, path)) => {
                input.push(text_input(&format!("${}", &prompt[1..])));
                input.push(json!({"type": "skill", "name": name, "path": path}));
            }
            None => input.push(text_input(prompt)),
        }
    }
    Ok(input)
}

/// `schema` the way OpenAI's structured output takes it: every object
/// closed, with all its properties required. One that was optional may be
/// null instead.
fn strict(schema: &Value) -> Value {
    let mut schema = schema.clone();
    let required = schema["required"].as_array().cloned().unwrap_or_default();
    if let Some(properties) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        for (name, property) in properties.iter_mut() {
            *property = strict(property);
            if !required.iter().any(|r| r == name)
                && let Some(kind) = property.get("type").filter(|t| t.is_string()).cloned()
            {
                property["type"] = json!([kind, "null"]);
            }
        }
        let names: Vec<_> = properties.keys().cloned().collect();
        schema["required"] = names.into();
        schema["additionalProperties"] = false.into();
    }
    if let Some(items) = schema.get("items") {
        schema["items"] = strict(items);
    }
    schema
}

/// `value` without the null fields of its objects, which `strict` has in
/// place of missing ones.
fn without_nulls(value: Value) -> Value {
    match value {
        Value::Object(fields) => fields
            .into_iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| (k, without_nulls(v)))
            .collect::<serde_json::Map<_, _>>()
            .into(),
        Value::Array(items) => items.into_iter().map(without_nulls).collect(),
        v => v,
    }
}

/// Where Codex keeps the user's sign-in, settings and threads.
fn user_home() -> Option<PathBuf> {
    let set = |name| std::env::var_os(name).filter(|v| !v.is_empty());
    set("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(Path::new(&set("HOME")?).join(".codex")))
}

/// A `CODEX_HOME` for a background job, with nothing but the sign-in of the
/// `user`'s own. The rules there can allow commands without asking and
/// outside the sandbox, and the config's MCP servers have tools that run
/// without asking, so `JobRun::request` would never see either. The
/// app-server has no option to leave them out. A clone's own rules and
/// config don't load either, since no project is trusted here.
fn job_home(user: Option<&Path>) -> Result<tempfile::TempDir> {
    let home = crate::agent::private_dir()?;
    // Codex writes a refreshed sign-in through the link. A copy would keep
    // it from the user's, whose old one is no longer valid then.
    if let Some(auth) = user.map(|u| u.join("auth.json")).filter(|a| a.exists()) {
        std::os::unix::fs::symlink(std::path::absolute(auth)?, home.path().join("auth.json"))?;
    }
    Ok(home)
}

/// Runs `job` on `model` in `cwd`, as a thread that isn't kept, and returns
/// its answer. It uses the sign-in in `user_home`, but none of the settings
/// there. Codex doesn't say what a job costs, only its tokens, so just the
/// timeout bounds it.
async fn structured(
    exe: &Path,
    user_home: Option<&Path>,
    model: &str,
    job: &JobSpec<'_>,
    cwd: &Path,
) -> Result<Value> {
    let home = job_home(user_home).context("can't create a CODEX_HOME for the job")?;
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("app-server")
        .current_dir(cwd)
        .env("CODEX_HOME", home.path());
    let mut rpc = Rpc::spawn(cmd, NAME).with_context(|| format!("can't run {}", exe.display()))?;
    let result = tokio::time::timeout(job.timeout, run_job(&mut rpc, model, job, cwd))
        .await
        .unwrap_or_else(|_| {
            Err(anyhow!(
                "the {} took longer than {}s",
                job.kind.name(),
                job.timeout.as_secs()
            ))
        });
    let stderr = rpc.kill().await;
    result.map_err(|e| {
        if stderr.is_empty() {
            e
        } else {
            anyhow!("{e:#}:\n{stderr}")
        }
    })
}

async fn run_job(rpc: &mut Rpc, model: &str, job: &JobSpec<'_>, cwd: &Path) -> Result<Value> {
    let name = job.kind.name();
    initialize(rpc, |_, _| Ok(())).await?;
    if !signed_in(rpc).await? {
        bail!(
            "the {name} needs a sign-in in auth.json; codex isn't signed in or keeps it elsewhere"
        );
    }
    let (model, effort) = split_model(model);
    // Commands ask, unless Codex knows that they only read, and
    // `JobRun::request` only allows what the job may do.
    let mut params = json!({
        "model": model,
        "cwd": cwd,
        "ephemeral": true,
        "approvalPolicy": "untrusted",
        "approvalsReviewer": "user",
        "sandbox": "read-only",
        "config": {
            // A transcript could talk it into searching for what it says.
            "web_search": "disabled",
            // The sign-in alone brings the ChatGPT account's apps, whose
            // tools don't all ask.
            "features": {"apps": false, "plugins": false},
        },
    });
    if job.tools == JobTools::None {
        // Nowhere to run commands.
        params["environments"] = json!([]);
    }
    let opened = rpc.call("thread/start", params).await?;
    let thread = opened["thread"]["id"]
        .as_str()
        .ok_or_else(|| anyhow!("thread/start didn't name the thread"))?
        .to_owned();
    let mut run = JobRun {
        tools: job.tools,
        thread,
        commands: HashMap::new(),
        answer: None,
        ended: None,
    };
    let mut params = json!({
        "threadId": run.thread,
        "input": [text_input(job.input)],
        "effort": effort,
        "outputSchema": strict(job.schema),
    });
    if job.tools == JobTools::ReadOnly {
        // The commands it may run include `gh` ones that read.
        params["sandboxPolicy"] = json!({"type": "readOnly", "networkAccess": true});
    }
    rpc.call_with("turn/start", params, |peer, m| {
        run.handle(peer, m);
        Ok(())
    })
    .await?;
    let peer = rpc.peer.clone();
    while run.ended.is_none() {
        match rpc.next().await {
            Some(m) => run.handle(&peer, m),
            None => bail!("codex closed its stdout"),
        }
    }
    match run.ended {
        Some(Ended::Completed) => {
            let answer = run
                .answer
                .ok_or_else(|| anyhow!("the {name} didn't answer"))?;
            let value: Value = serde_json::from_str(&answer).with_context(|| {
                format!(
                    "the {name} didn't answer with JSON: {}",
                    crate::cleanup::cut(&answer, 300)
                )
            })?;
            Ok(without_nulls(value))
        }
        Some(Ended::Failed(e)) => bail!("the {name} failed: {e}"),
        _ => bail!("the {name} was interrupted"),
    }
}

/// What a job tracks while its turn runs.
struct JobRun {
    tools: JobTools,
    thread: String,
    /// The commands it runs, by their items' ids.
    commands: HashMap<String, String>,
    /// Its latest message.
    answer: Option<String>,
    ended: Option<Ended>,
}

impl JobRun {
    fn handle(&mut self, peer: &Arc<Peer>, m: Incoming) {
        match m {
            Incoming::Notification(n) if n.params["threadId"] == self.thread.as_str() => {
                let item = &n.params["item"];
                match (n.method.as_str(), item["type"].as_str()) {
                    ("item/started", Some("commandExecution")) => {
                        if let (Some(id), Some(c)) = (item["id"].as_str(), item["command"].as_str())
                        {
                            self.commands.insert(id.to_owned(), c.to_owned());
                        }
                    }
                    ("item/completed", Some("agentMessage")) => {
                        self.answer = item["text"].as_str().map(str::to_owned);
                    }
                    ("turn/completed", _) => {
                        let turn = &n.params["turn"];
                        self.ended = Some(match turn["status"].as_str() {
                            Some("completed") => Ended::Completed,
                            Some("interrupted") => Ended::Interrupted,
                            _ => Ended::Failed(error_message(&turn["error"])),
                        });
                    }
                    _ => {}
                }
            }
            Incoming::Request(r) => self.request(peer, &r),
            _ => {}
        }
    }

    /// Allows a read-only command if the job may run those, and nothing
    /// else.
    fn request(&self, peer: &Arc<Peer>, r: &Request) {
        match r.method.as_str() {
            "item/commandExecution/requestApproval" => {
                let decision = if self.allows(&r.params) {
                    "accept"
                } else {
                    "decline"
                };
                peer.respond(&r.id, json!({"decision": decision}));
            }
            "item/fileChange/requestApproval" => {
                peer.respond(&r.id, json!({"decision": "decline"}));
            }
            "mcpServer/elicitation/request" => {
                peer.respond(&r.id, json!({"action": "decline", "content": null}));
            }
            "item/tool/requestUserInput" => peer.respond(&r.id, json!({"answers": {}})),
            "item/permissions/requestApproval" => {
                peer.respond(&r.id, json!({"permissions": {}, "scope": "turn"}));
            }
            _ => peer.respond_error(&r.id, -32601, "unknown method"),
        }
    }

    /// Whether the job may run the command a request is about. Every
    /// account of it has to pass, since there's no telling which one runs.
    fn allows(&self, p: &Value) -> bool {
        let item = p["itemId"].as_str().and_then(|i| self.commands.get(i));
        let accounts: Vec<_> = item
            .map(String::as_str)
            .into_iter()
            .chain(p["command"].as_str())
            .collect();
        self.tools == JobTools::ReadOnly
            && matches!(p["kind"].as_str(), None | Some("command"))
            && p["networkApprovalContext"].is_null()
            && !accounts.is_empty()
            && accounts
                .iter()
                .all(|c| crate::cleanup::allowed_command(&shell_command(c)))
    }
}

/// The fake app-server in //grenadine/testing, set up in `dir` to play
/// `scenario` (see fake_codex.py); what the client sends goes to
/// `dir/codex_log`. Returns the executable to run as `codex`.
#[cfg(test)]
pub fn fake(dir: &Path, mut scenario: Value) -> PathBuf {
    let fake = std::path::absolute(std::env::var("FAKE_CODEX").unwrap()).unwrap();
    scenario["log"] = dir.join("codex_log").to_str().unwrap().into();
    let path = dir.join("codex_scenario.json");
    std::fs::write(&path, scenario.to_string()).unwrap();
    let exe = dir.join("codex");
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

/// The messages the client sent the fake app-server in `dir`, without a
/// last line it's still writing.
#[cfg(test)]
pub fn fake_log(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("codex_log"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use grenadine_core::api::{CostUnit, NewAgent};

    use super::*;
    use crate::agent::devin_tests::{wait_for_approval, wait_for_turns};
    use crate::agent::{Budget, approve, create, interrupt, send};

    /// A state whose agents run `exe` as Codex.
    fn state_with(fx: &crate::git::tests::Fixture, dir: &Path, exe: PathBuf) -> Arc<State> {
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        crate::sync::test_state_with_backends(
            [(fx.clone.slug.clone(), cloned)].into_iter().collect(),
            "claude".into(),
            "devin".into(),
            "agy".into(),
            exe,
            dir.join("worktrees"),
        )
    }

    /// A Codex session on a fake that plays a scenario.
    struct Fixture {
        _fx: crate::git::tests::Fixture,
        dir: tempfile::TempDir,
        state: Arc<State>,
        session: AgentSession,
    }

    impl Fixture {
        /// Starts a session with `prompt` in `mode`.
        async fn start(scenario: Value, mode: &str, prompt: &str) -> Fixture {
            Fixture::start_on(scenario, mode, prompt, None).await
        }

        async fn start_on(
            scenario: Value,
            mode: &str,
            prompt: &str,
            model: Option<&str>,
        ) -> Fixture {
            let fx = crate::git::tests::fixture();
            let dir = tempfile::tempdir().unwrap();
            let state = state_with(&fx, dir.path(), fake(dir.path(), scenario));
            let req = NewAgent {
                terminal_only: false,
                backend: AgentBackend::Codex,
                repo: fx.clone.slug.clone(),
                pr: None,
                prompt: prompt.into(),
                permission_mode: mode.into(),
                model: model.map(str::to_owned),
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            };
            let session = create(&state, req).await.unwrap();
            Fixture {
                _fx: fx,
                dir,
                state,
                session,
            }
        }

        /// The params of each `method` request the fake was sent.
        fn sent(&self, method: &str) -> Vec<Value> {
            fake_log(self.dir.path())
                .into_iter()
                .filter(|m| m["method"] == method)
                .map(|m| m["params"].clone())
                .collect()
        }

        /// The client's answers to the fake's requests, in order.
        fn replies(&self) -> Vec<Value> {
            fake_log(self.dir.path())
                .into_iter()
                .filter(|m| m["method"].is_null())
                .map(|m| m["result"].clone())
                .collect()
        }

        fn events(&self) -> Vec<AgentEventKind> {
            let events = self.state.db.agent_events(&self.session.id).unwrap();
            events.into_iter().map(|e| e.kind).collect()
        }

        /// The approvals the transcript asks for: each one's id, tool and
        /// input.
        fn asked(&self) -> Vec<(String, String, Value)> {
            self.events()
                .into_iter()
                .filter_map(|e| match e {
                    AgentEventKind::ApprovalRequested {
                        id,
                        tool_name,
                        input,
                        ..
                    } => Some((id, tool_name, serde_json::from_str(&input).unwrap())),
                    _ => None,
                })
                .collect()
        }

        /// Waits for the `n`th approval and answers it with `decision`;
        /// returns what it asked.
        async fn answer(&self, n: usize, decision: Decision) -> (String, String, Value) {
            for _ in 0..1500 {
                if self.asked().len() >= n {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            wait_for_approval(&self.state, &self.session.id).await;
            let asked = self.asked()[n - 1].clone();
            assert!(approve(&self.state, &self.session.id, &asked.0, decision).unwrap());
            asked
        }

        /// Sends `prompt` the way the page does.
        fn steer(&self, prompt: &str) {
            crate::agent::send_with_files(
                &self.state,
                &self.session.id,
                prompt.into(),
                Vec::new(),
                Vec::new(),
                "auto".into(),
                None,
                false,
            );
        }

        async fn turns(&self, n: usize) {
            wait_for_turns(&self.state, &self.session.id, n).await;
        }

        fn stored(&self) -> AgentSession {
            self.state.db.agent(&self.session.id).unwrap().unwrap()
        }
    }

    fn allow() -> Decision {
        Decision {
            allow: true,
            ..Decision::default()
        }
    }

    fn deny(message: &str) -> Decision {
        Decision {
            message: Some(message.into()),
            ..Decision::default()
        }
    }

    /// A `commandExecution` item as Codex 0.180 sends it.
    fn command(id: &str, command: &str, status: &str, output: Value) -> Value {
        json!({
            "type": "commandExecution",
            "id": id,
            "command": format!("/bin/bash -lc '{command}'"),
            "cwd": "/w",
            "status": status,
            "aggregatedOutput": output,
        })
    }

    fn ask_command(id: &str, command: &str) -> Value {
        json!({
            "request": "item/commandExecution/requestApproval",
            "params": {
                "kind": "command",
                "itemId": id,
                "command": format!("/bin/bash -lc '{command}'"),
                "cwd": null,
                "availableDecisions": ["accept", "cancel"],
            },
        })
    }

    fn message(text: &str) -> Value {
        json!({"item": {"type": "agentMessage", "id": "msg", "text": text}})
    }

    /// Codex's modes and cost unit.
    #[test]
    fn codex_modes() {
        let codex = AgentBackend::Codex;
        assert_eq!(
            codex.modes(),
            [
                ("ask", "Ask for everything"),
                ("sandboxed", "Sandboxed"),
                ("auto", "Auto"),
                ("plan", "Plan first"),
            ]
        );
        assert_eq!(codex.default_mode(), "auto");
        assert_eq!(codex.after_plan(), ["ask", "sandboxed", "auto"]);
        assert_eq!(codex.plan_default_mode(), "auto");
        assert_eq!(codex.cost_unit(), CostUnit::Tokens);
        assert_eq!(AgentBackend::parse("codex"), Some(codex));
    }

    /// Only "auto" leaves decisions to Codex's reviewer, only "plan" can't
    /// write, and an unknown mode asks for everything.
    #[test]
    fn modes_set_the_policy_and_the_sandbox() {
        let dirs = [PathBuf::from("/c/.git")];
        let params = |mode: &str| {
            let p = mode_params(&PermissionMode::new(mode), &dirs);
            (
                p["approvalPolicy"].as_str().unwrap().to_owned(),
                p["approvalsReviewer"].as_str().unwrap().to_owned(),
                p["sandboxPolicy"]["type"].as_str().unwrap().to_owned(),
                p["sandboxPolicy"]["networkAccess"].as_bool().unwrap(),
                p["sandboxPolicy"]["writableRoots"].clone(),
            )
        };
        let expected = |policy: &str, reviewer: &str, sandbox: &str, network, roots| {
            (
                policy.into(),
                reviewer.into(),
                sandbox.into(),
                network,
                roots,
            )
        };
        let roots = json!(["/c/.git"]);
        let ask = expected("untrusted", "user", "workspaceWrite", true, roots.clone());
        assert_eq!(params("ask"), ask);
        assert_eq!(params("bypass"), ask);
        assert_eq!(
            params("sandboxed"),
            expected("on-request", "user", "workspaceWrite", false, roots.clone())
        );
        assert_eq!(
            params("auto"),
            expected("on-request", "auto_review", "workspaceWrite", false, roots)
        );
        assert_eq!(
            params("plan"),
            expected("on-request", "user", "readOnly", false, Value::Null)
        );
    }

    #[test]
    fn models_come_with_their_efforts() {
        let page = json!({"data": [
            {
                "id": "sol",
                "model": "gpt-sol",
                "displayName": "GPT Sol",
                "description": "Fast",
                "supportedReasoningEfforts": [
                    {"reasoningEffort": "ultra"},
                    {"reasoningEffort": "high"},
                    {"reasoningEffort": "low"},
                ],
            },
            {"id": "plain", "displayName": "Plain", "supportedReasoningEfforts": []},
        ]});
        let models: Vec<_> = parse_models(&page)
            .into_iter()
            .map(|m| (m.value, m.display_name))
            .collect();
        let model = |v: &str, n: &str| (v.to_owned(), n.to_owned());
        assert_eq!(
            models,
            [
                model("gpt-sol/low", "GPT Sol (low)"),
                model("gpt-sol/high", "GPT Sol (high)"),
                model("plain", "Plain"),
            ]
        );
        assert_eq!(split_model("gpt-sol/high"), ("gpt-sol", Some("high")));
        assert_eq!(split_model("org/model"), ("org/model", None));
        assert_eq!(join_model("gpt-sol", Some("ultra")), "gpt-sol");
    }

    #[test]
    fn shell_commands_are_unwrapped() {
        assert_eq!(shell_command("/bin/bash -lc 'touch f'"), "touch f");
        assert_eq!(shell_command("/bin/bash -lc ls"), "ls");
        assert_eq!(
            shell_command(r#"/usr/bin/zsh -lc "test \"'! -e a'""#),
            r#"test "'! -e a'"#
        );
        // Anything else stays as it is.
        assert_eq!(shell_command("python3 -c 'x'"), "python3 -c 'x'");
        assert_eq!(shell_command("/bin/bash -lc ls x"), "/bin/bash -lc ls x");
        assert_eq!(shell_command("it's"), "it's");
    }

    /// Diffs as Codex 0.180 writes them.
    #[test]
    fn file_changes_become_edits() {
        let change = |kind: Value, diff: &str| json!({"path": "/w/n", "kind": kind, "diff": diff});
        let add = file_tool("i", &change(json!({"type": "add"}), "one\n"));
        assert_eq!(add.name, "Write");
        assert_eq!(add.input, json!({"file_path": "/w/n", "content": "one\n"}));

        let two = file_tool(
            "i",
            &change(
                json!({"type": "update", "move_path": null}),
                "@@ -4,3 +4,3 @@\n 4\n-5\n+FIVE\n 6\n@@ -24,3 +24,3 @@\n 24\n-25\n+X\n 26\n",
            ),
        );
        assert_eq!(two.name, "MultiEdit");
        assert_eq!(
            two.input["edits"][0],
            json!({"old_string": "4\n5\n6\n", "new_string": "4\nFIVE\n6\n"})
        );
        assert_eq!((two.patch[1].old_start, two.patch[1].new_start), (24, 24));
        assert_eq!(two.patch[1].lines, [" 24", "-25", "+X", " 26"]);

        // A removed line that starts with `--` isn't a header, and the
        // note after the hunk isn't part of it.
        let moved = file_tool(
            "i",
            &change(
                json!({"type": "update", "move_path": "/w/m"}),
                "@@ -1 +1 @@\n--- two\n+updated\n\n\nMoved to: /w/m",
            ),
        );
        assert_eq!(moved.name, "Edit");
        assert_eq!(moved.patch.len(), 1);
        assert_eq!(moved.patch[0].lines, ["--- two", "+updated"]);
        assert_eq!(moved.input["description"], "Move the file to /w/m");

        let item = json!({
            "type": "fileChange",
            "id": "i",
            "changes": [
                change(json!({"type": "add"}), "a\n"),
                change(json!({"type": "delete"}), "b\n"),
            ],
        });
        let ids: Vec<_> = tool_uses(&item).into_iter().map(|u| u.id).collect();
        assert_eq!(ids, ["i", "i#1"]);
    }

    #[test]
    fn schemas_become_strict() {
        let schema = json!({
            "type": "object",
            "properties": {
                "prompt": {"type": "string"},
                "pr": {"type": "integer"},
                "items": {"type": "array", "items": {
                    "type": "object",
                    "properties": {"id": {"type": "integer"}},
                    "required": ["id"],
                }},
            },
            "required": ["prompt", "items"],
        });
        let strict = strict(&schema);
        assert_eq!(strict["additionalProperties"], false);
        assert_eq!(strict["required"].as_array().unwrap().len(), 3);
        assert_eq!(
            strict["properties"]["pr"]["type"],
            json!(["integer", "null"])
        );
        assert_eq!(strict["properties"]["prompt"]["type"], "string");
        assert_eq!(
            strict["properties"]["items"]["items"]["additionalProperties"],
            false
        );
        assert_eq!(
            without_nulls(json!({"prompt": "p", "pr": null, "items": [{"id": 1, "x": null}]})),
            json!({"prompt": "p", "items": [{"id": 1}]})
        );
    }

    /// Items of a subagent's thread are its own: its calls are marked,
    /// and its messages and its turn's end aren't the session's.
    #[test]
    fn subagents_are_told_apart() {
        let mut u = Updates {
            thread: "main".into(),
            turn: Some("t1".into()),
            ..Updates::default()
        };
        let mut update = |method: &str, params: Value| {
            u.update(&Notification {
                method: method.into(),
                params,
            })
        };
        let item = command("c", "ls", "inProgress", Value::Null);
        let events = update("item/started", json!({"threadId": "sub", "item": item}));
        assert!(matches!(
            &events[..],
            [AgentEventKind::ToolUse { parent: Some(p), .. }] if p == "sub"
        ));
        let said = json!({"type": "agentMessage", "id": "m", "text": "sub says"});
        assert_eq!(
            update("item/completed", json!({"threadId": "sub", "item": said})),
            []
        );
        let usage = |total: u64, last: u64| json!({"total": {"totalTokens": total}, "last": {"totalTokens": last}});
        assert_eq!(
            update(
                "thread/tokenUsage/updated",
                json!({"threadId": "sub", "turnId": "s1", "tokenUsage": usage(50, 50)}),
            ),
            []
        );
        update(
            "turn/completed",
            json!({"threadId": "sub", "turn": {"id": "s1", "status": "completed"}}),
        );
        update(
            "thread/tokenUsage/updated",
            json!({"threadId": "main", "turnId": "t1", "tokenUsage": usage(1010, 10)}),
        );
        assert_eq!(u.ended, None);
        // The subagent's tokens count, and what the thread had before
        // doesn't.
        assert_eq!(u.cost(), Some(60.0));
    }

    /// A turn: the model runs at its effort, the notes come with the
    /// prompt, the command asks as the transcript shows it, and the next
    /// turn resumes the thread and only costs what it added.
    #[tokio::test]
    async fn a_turn_runs_and_the_next_one_resumes_it() {
        let scenario = json!({
            "thread": "thr-1",
            "model": "sol",
            "models": [{"model": "sol", "displayName": "Sol", "efforts": ["low", "high"]}],
            "resumed_tokens": 5000,
            "turns": [
                {"match": "again", "steps": [
                    {"tokens": 7}, message("again done"), {"end": "completed"},
                ]},
                {"steps": [
                    {"notify": "item/reasoning/summaryTextDelta", "params": {"delta": "Hm"}},
                    {"item": {"type": "reasoning", "id": "r", "summary": ["Hm"], "content": []}},
                    {"started": command("c1", "touch f", "inProgress", Value::Null)},
                    ask_command("c1", "touch f"),
                    {"completed": command("c1", "touch f", "completed", json!("made"))},
                    {"tokens": 30},
                    {"notify": "item/agentMessage/delta", "params": {"delta": "do"}},
                    message("done"),
                    {"tokens": 12},
                    {"end": "completed"},
                ]},
            ],
        });
        let f = Fixture::start_on(scenario, "ask", "hi", Some("sol/high")).await;
        let backends = f.state.agents.backends().await;
        let listed: Vec<_> = backends
            .iter()
            .filter(|b| b.backend == AgentBackend::Codex)
            .flat_map(|b| b.models.iter().map(|m| m.value.as_str()))
            .collect();
        assert_eq!(listed, ["sol/low", "sol/high"]);

        let asked = f.answer(1, allow()).await;
        assert_eq!(asked.0, "c1");
        assert_eq!(asked.1, "Bash");
        assert_eq!(asked.2, json!({"command": "touch f"}));
        f.turns(1).await;
        assert_eq!(f.replies(), [json!({"decision": "accept"})]);

        let started = &f.sent("thread/start")[0];
        assert_eq!(started["model"], "sol");
        let server = &started["config"]["mcp_servers"]["grenadine"];
        assert_eq!(server["tools"]["show_image"]["approval_mode"], "approve");
        assert!(server["tools"]["approve"].is_null());
        // Nothing in the worktree's `.codex` is loaded.
        let worktree = Path::new(&f.session.worktree).canonicalize().unwrap();
        let untrusted = json!({worktree.to_str().unwrap(): {"trust_level": "untrusted"}});
        assert_eq!(started["config"]["projects"], untrusted);
        let turn = &f.sent("turn/start")[0];
        assert_eq!(turn["threadId"], "thr-1");
        assert_eq!(turn["collaborationMode"]["mode"], "default");
        assert_eq!(turn["collaborationMode"]["settings"]["model"], "sol");
        assert_eq!(
            turn["collaborationMode"]["settings"]["reasoning_effort"],
            "high"
        );
        // The shared `.git`, and the worktree's own directory in it.
        let roots = turn["sandboxPolicy"]["writableRoots"].as_array().unwrap();
        assert_eq!(roots.len(), 2, "{roots:?}");
        assert!(roots[1].as_str().unwrap().contains("/worktrees/"));
        let input = turn["input"].as_array().unwrap();
        assert!(input[0]["text"].as_str().unwrap().contains("show_image"));
        assert_eq!(input[1]["text"], "hi");

        let events = f.events();
        assert!(events.contains(&AgentEventKind::Thinking("Hm".into())));
        assert!(events.contains(&AgentEventKind::Text("done".into())));
        assert!(events.contains(&AgentEventKind::ToolResult {
            id: "c1".into(),
            content: "made".into(),
            is_error: false,
            patch: Vec::new(),
            images: Vec::new(),
        }));
        assert_eq!(
            events.last(),
            Some(&AgentEventKind::TurnEnded {
                error: None,
                cost: Some(42.0),
            })
        );
        let stored = f.stored();
        assert_eq!(stored.model.as_deref(), Some("sol/high"));
        assert_eq!(stored.cost, 42.0);
        assert_eq!(stored.status, AgentStatus::Idle);

        send(&f.state, &f.session.id, "again".into(), "ask".into(), None);
        f.turns(2).await;
        let resumed = &f.sent("thread/resume")[0];
        assert_eq!(resumed["threadId"], "thr-1");
        assert_eq!(resumed["excludeTurns"], true);
        assert_eq!(resumed["config"]["projects"], untrusted);
        assert_eq!(f.stored().cost, 49.0);
    }

    /// A denial's reason goes into the running turn, since the answer to
    /// the request has no place for it; one the turn doesn't take is the
    /// next prompt.
    #[tokio::test]
    async fn a_denials_reason_reaches_the_agent() {
        for refuse in [false, true] {
            let mut first = vec![
                json!({"started": command("c1", "touch t", "inProgress", Value::Null)}),
                ask_command("c1", "touch t"),
                json!({"completed": command("c1", "touch t", "declined", Value::Null)}),
            ];
            first.push(if refuse {
                json!({"sleep": 0.2})
            } else {
                json!({"wait_steer": true})
            });
            first.push(json!({"end": "completed"}));
            let scenario = json!({
                "refuse_steer": refuse,
                "turns": [{"match": "touch it", "steps": first}],
            });
            let f = Fixture::start(scenario, "ask", "touch it").await;
            f.answer(1, deny("call it u")).await;
            f.turns(if refuse { 2 } else { 1 }).await;
            assert_eq!(f.replies(), [json!({"decision": "decline"})]);
            assert_eq!(f.sent("turn/steer")[0]["input"][0]["text"], "call it u");
            let prompts: Vec<_> = f
                .events()
                .into_iter()
                .filter(|e| matches!(e, AgentEventKind::Prompt(p) if p == "call it u"))
                .collect();
            assert_eq!(prompts.len(), usize::from(refuse));
        }
    }

    /// Each file of a change asks on a card of its own, and all have to be
    /// allowed; a command that wants out of the sandbox asks again with
    /// the reason, on a card of its own too.
    #[tokio::test]
    async fn changes_and_retries_ask_on_their_own_cards() {
        let change = |status: &str| {
            json!({
                "type": "fileChange",
                "id": "e1",
                "status": status,
                "changes": [
                    {"path": "/w/a", "kind": {"type": "add"}, "diff": "a\n"},
                    {"path": "/w/b", "kind": {"type": "add"}, "diff": "b\n"},
                ],
            })
        };
        let mut retry = ask_command("c1", "make");
        retry["params"]["approvalId"] = "sandbox-retry:1".into();
        retry["params"]["reason"] = "command failed; retry without sandbox?".into();
        let scenario = json!({"turns": [{"steps": [
            {"started": change("inProgress")},
            {"request": "item/fileChange/requestApproval", "params": {"itemId": "e1", "reason": null}},
            {"completed": change("declined")},
            {"started": command("c1", "make", "inProgress", Value::Null)},
            ask_command("c1", "make"),
            retry,
            {"completed": command("c1", "make", "completed", Value::Null)},
            {"end": "completed"},
        ]}]});
        let f = Fixture::start(scenario, "ask", "hi").await;
        assert_eq!(f.answer(1, allow()).await.0, "e1");
        let second = f.answer(2, Decision::default()).await;
        assert_eq!((second.0.as_str(), second.1.as_str()), ("e1#1", "Write"));
        assert_eq!(second.2["file_path"], "/w/b");
        assert_eq!(f.answer(3, allow()).await.0, "c1");
        let retry = f.answer(4, allow()).await;
        assert_eq!(retry.0, "sandbox-retry:1");
        assert_eq!(
            retry.2["description"],
            "command failed; retry without sandbox?"
        );
        f.turns(1).await;
        assert_eq!(
            f.replies(),
            [
                json!({"decision": "decline"}),
                json!({"decision": "accept"}),
                json!({"decision": "accept"}),
            ]
        );
    }

    /// A file change's card keeps saying that the file moves or goes when
    /// Codex gives a reason.
    #[tokio::test]
    async fn file_cards_keep_their_notes() {
        let change = json!({
            "type": "fileChange",
            "id": "e1",
            "status": "inProgress",
            "changes": [
                {"path": "/w/a", "kind": {"type": "update", "move_path": "/m"}, "diff": ""},
                {"path": "/w/b", "kind": {"type": "delete"}, "diff": "b\n"},
                {"path": "/w/c", "kind": {"type": "add"}, "diff": "c\n"},
            ],
        });
        let params = json!({"itemId": "e1", "reason": "Tidying up"});
        let scenario = json!({"turns": [{"steps": [
            {"started": change},
            {"request": "item/fileChange/requestApproval", "params": params},
            {"end": "completed"},
        ]}]});
        let f = Fixture::start(scenario, "sandboxed", "hi").await;
        for (n, expected) in [
            (1, "Move the file to /m. Tidying up"),
            (2, "Delete the file. Tidying up"),
            (3, "Tidying up"),
        ] {
            assert_eq!(f.answer(n, allow()).await.2["description"], expected);
        }
        f.turns(1).await;
    }

    /// A command's card says where it runs, unless that's the worktree, and
    /// that it may leave the sandbox, before the agent's reason.
    #[tokio::test]
    async fn command_cards_say_where_they_run() {
        for (mode, expected) in [
            ("ask", "Runs in /etc. Cleaning up"),
            (
                "sandboxed",
                "Runs in /etc. May run outside the sandbox. Cleaning up",
            ),
        ] {
            let mut ask = ask_command("c1", "rm -rf build");
            ask["params"]["cwd"] = "/etc".into();
            ask["params"]["reason"] = "Cleaning up".into();
            let scenario = json!({"turns": [{"steps": [ask, {"end": "completed"}]}]});
            let f = Fixture::start(scenario, mode, "hi").await;
            let asked = f.answer(1, allow()).await;
            assert_eq!(asked.2["command"], "rm -rf build");
            assert_eq!(asked.2["description"], expected);
            f.turns(1).await;
        }
        let worktree = Path::new("/w");
        let p = json!({"cwd": "/w", "reason": null});
        assert_eq!(command_description(&p, worktree, false), None);
        assert_eq!(
            command_description(&p, worktree, true).as_deref(),
            Some("May run outside the sandbox.")
        );
    }

    /// What the agent types into a running command is in the transcript,
    /// once: on the card if Codex asks, or else as a tool use of its own.
    #[tokio::test]
    async fn typed_input_is_shown() {
        let typed = |item: &str, stdin: &str| {
            json!({
                "notify": "item/commandExecution/terminalInteraction",
                "params": {"itemId": item, "processId": "1", "stdin": stdin},
            })
        };
        let scenario = json!({"turns": [{"steps": [
            {"started": command("in", "python3 -i", "inProgress", Value::Null)},
            typed("in", "print(1)\n"),
            typed("in", ""),
            {"started": command("out", "bash", "inProgress", Value::Null)},
            {"request": "item/commandExecution/requestApproval", "params": {
                "kind": "writeStdin",
                "itemId": "out",
                "approvalId": "call",
                "command": "write_stdin --session-id 1 \"ls\n\"",
            }},
            typed("out", "ls\n"),
            {"end": "completed"},
        ]}]});
        let f = Fixture::start(scenario, "sandboxed", "hi").await;
        let asked = f.answer(1, allow()).await;
        assert_eq!((asked.0.as_str(), asked.1.as_str()), ("call", STDIN));
        f.turns(1).await;
        let events = f.events();
        let shown: Vec<(&String, Value)> = events
            .iter()
            .filter_map(|e| match e {
                AgentEventKind::ToolUse {
                    id, name, input, ..
                } if name == STDIN => Some((id, serde_json::from_str(input).unwrap())),
                _ => None,
            })
            .collect();
        let [(id, input)] = &shown[..] else {
            panic!("{shown:?}");
        };
        assert_eq!(
            *input,
            json!({"command": "python3 -i", "stdin": "print(1)\n"})
        );
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEventKind::ToolResult { id: result, .. } if result == *id
        )));
    }

    /// Where the user is to see every command, no command gets a terminal
    /// that the agent could type more into. A plan can go on in that mode.
    #[test]
    fn terminals_need_a_sandboxed_mode() {
        for (mode, tty) in [
            ("ask", Value::Bool(false)),
            ("plan", Value::Bool(false)),
            ("sandboxed", Value::Null),
            ("auto", Value::Null),
        ] {
            let mode = PermissionMode::new(mode);
            let config = session_config("http://mcp", Path::new("/w"), &mode);
            assert_eq!(config["features"]["unified_exec_tty"], tty, "{mode:?}");
        }
    }

    /// An MCP tool's approval comes as a form that doesn't name the call;
    /// the card is the call's. A form without a tool is declined.
    #[tokio::test]
    async fn mcp_tools_and_questions_ask() {
        let call = |status: &str| {
            json!({
                "type": "mcpToolCall",
                "id": "m1",
                "server": "db",
                "tool": "query",
                "arguments": {"q": "x"},
                "status": status,
                "result": {"content": [{"type": "text", "text": "rows"}]},
            })
        };
        let scenario = json!({"turns": [{"steps": [
            {"started": call("inProgress")},
            {"request": "mcpServer/elicitation/request", "params": {
                "serverName": "db",
                "mode": "form",
                "_meta": {"tool_name": "query", "tool_params": {"q": "x"}},
                "message": "Allow it?",
                "requestedSchema": {"type": "object", "properties": {}},
            }},
            {"completed": call("completed")},
            {"request": "mcpServer/elicitation/request", "params": {
                "serverName": "db", "mode": "form", "_meta": null, "message": "Password?",
            }},
            {"request": "item/tool/requestUserInput", "params": {
                "itemId": "q1",
                "questions": [{
                    "id": "drink",
                    "header": "Drink",
                    "question": "Tea?",
                    "isOther": true,
                    "options": [{"label": "Yes", "description": "Tea"}],
                }],
            }},
            {"end": "completed"},
        ]}]});
        let f = Fixture::start(scenario, "sandboxed", "hi").await;
        let asked = f.answer(1, allow()).await;
        assert_eq!(asked.0, "m1");
        assert_eq!(asked.1, "mcp__db__query");
        assert_eq!(asked.2, json!({"q": "x"}));
        let answers = BTreeMap::from([("Tea?".to_owned(), vec!["Yes".to_owned()])]);
        let decision = Decision {
            answers: Some(answers),
            ..allow()
        };
        let asked = f.answer(2, decision).await;
        assert_eq!(asked.1, "AskUserQuestion");
        assert_eq!(asked.2["questions"][0]["options"][0]["label"], "Yes");
        f.turns(1).await;
        assert_eq!(
            f.replies(),
            [
                json!({"action": "accept", "content": {}}),
                json!({"action": "decline", "content": null}),
                json!({"answers": {"drink": {"answers": ["Yes"]}}}),
            ]
        );
    }

    /// Codex ends its turn with a plan. The user's answer is the next one's
    /// prompt: feedback keeps it planning, an approval goes on in the mode
    /// picked with it, and it all counts as one turn.
    #[tokio::test]
    async fn a_plan_is_answered_within_the_turn() {
        let plan = |id: &str, text: &str| json!({"item": {"type": "plan", "id": id, "text": text}});
        let scenario = json!({"turns": [
            {"match": "Use tabs", "mode": "plan", "steps": [
                plan("p2", "Tabs."), {"tokens": 5}, {"end": "completed"},
            ]},
            {"match": "I approve the plan", "mode": "default", "steps": [
                {"tokens": 3}, message("did it"), {"end": "completed"},
            ]},
            {"mode": "plan", "steps": [
                plan("p1", "Spaces."), {"tokens": 10}, {"end": "completed"},
            ]},
        ]});
        let f = Fixture::start(scenario, "plan", "hi").await;
        let asked = f.answer(1, deny("Use tabs")).await;
        assert_eq!(asked.1, "ExitPlanMode");
        assert_eq!(asked.2, json!({"plan": "Spaces."}));
        let approval = Decision {
            mode: Some("sandboxed".into()),
            ..allow()
        };
        assert_eq!(f.answer(2, approval).await.2, json!({"plan": "Tabs."}));
        f.turns(1).await;
        let turns = f.sent("turn/start");
        let policies: Vec<_> = turns
            .iter()
            .map(|t| {
                (
                    t["collaborationMode"]["mode"].as_str().unwrap(),
                    t["sandboxPolicy"]["type"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            policies,
            [
                ("plan", "readOnly"),
                ("plan", "readOnly"),
                ("default", "workspaceWrite"),
            ]
        );
        assert_eq!(f.stored().cost, 18.0);
        let ends = f.events();
        let ends = ends
            .iter()
            .filter(|e| matches!(e, AgentEventKind::TurnEnded { .. }));
        assert_eq!(ends.count(), 1);
    }

    /// An interrupt ends the app-server's turn, also while a command or a
    /// plan waits for the user, and its own denial isn't sent as feedback.
    #[tokio::test]
    async fn an_interrupt_ends_the_turn() {
        let plan = json!({"item": {"type": "plan", "id": "p", "text": "P"}});
        for (mode, steps) in [
            (
                "ask",
                json!([
                    {"started": command("c1", "sleep", "inProgress", Value::Null)},
                    ask_command("c1", "sleep"),
                ]),
            ),
            ("plan", json!([plan, {"end": "completed"}])),
        ] {
            let f = Fixture::start(json!({"turns": [{"steps": steps}]}), mode, "hi").await;
            wait_for_approval(&f.state, &f.session.id).await;
            interrupt(&f.state, &f.session.id);
            f.turns(1).await;
            assert_eq!(f.sent("turn/start").len(), 1);
            assert!(f.sent("turn/steer").is_empty());
            assert_eq!(f.sent("turn/interrupt").len(), usize::from(mode == "ask"));
        }
    }

    /// Whether the session's running turn takes hints now.
    async fn wait_for_hints(f: &Fixture) {
        for _ in 0..1500 {
            let (_, follow_ups) = f.state.agents.subscribe(&f.session.id);
            if follow_ups.takes_hints {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the turn never took hints");
    }

    /// A prompt sent while the turn runs steers it, and one that Codex
    /// doesn't take runs as the next turn.
    #[tokio::test]
    async fn hints_steer_the_running_turn() {
        for refuse in [false, true] {
            let wait = if refuse {
                json!({"request": "item/tool/requestUserInput", "params": {
                    "itemId": "q", "questions": [],
                }})
            } else {
                json!({"wait_steer": true})
            };
            let scenario = json!({
                "refuse_steer": refuse,
                "turns": [{"match": "start it", "steps": [
                    wait, message("done"), {"end": "completed"},
                ]}],
            });
            let f = Fixture::start(scenario, "auto", "start it").await;
            wait_for_hints(&f).await;
            f.steer("also bananas");
            if refuse {
                for _ in 0..1500 {
                    if !f.sent("turn/steer").is_empty() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                f.answer(1, allow()).await;
            }
            f.turns(if refuse { 2 } else { 1 }).await;
            let steer = &f.sent("turn/steer")[0];
            assert_eq!(steer["input"], json!([text_input("also bananas")]));
            let hint = steer["clientUserMessageId"].as_str().unwrap().to_owned();
            let shown: Vec<_> = f
                .events()
                .into_iter()
                .filter(|e| {
                    matches!(
                        e,
                        AgentEventKind::Hint { .. }
                            | AgentEventKind::HintDelivered { .. }
                            | AgentEventKind::HintDropped { .. }
                    ) || matches!(e, AgentEventKind::Prompt(p) if p == "also bananas")
                })
                .collect();
            if refuse {
                assert_eq!(shown, [AgentEventKind::Prompt("also bananas".into())]);
            } else {
                assert_eq!(
                    shown,
                    [
                        AgentEventKind::Hint {
                            id: hint.clone(),
                            prompt: "also bananas".into(),
                            images: Vec::new(),
                            attachments: Vec::new(),
                        },
                        AgentEventKind::HintDelivered { id: hint },
                    ]
                );
            }
        }
    }

    /// Hints that miss the end of the turn run in the order the user sent
    /// them, whether Codex got them or not.
    #[tokio::test]
    async fn late_hints_keep_their_order() {
        let scenario = json!({
            "ignore_steer": true,
            "turns": [{"match": "start it", "steps": [
                {"request": "item/tool/requestUserInput", "params": {
                    "itemId": "q", "questions": [],
                }},
                {"end": "completed"},
            ]}],
        });
        let f = Fixture::start(scenario, "auto", "start it").await;
        wait_for_hints(&f).await;
        let mut hints: Vec<_> = (1..=5).map(|i| format!("hint {i}")).collect();
        for hint in &hints {
            f.steer(hint);
        }
        for _ in 0..1500 {
            if f.sent("turn/steer").len() == hints.len() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(f.sent("turn/steer").len(), hints.len());
        f.answer(1, allow()).await;
        // Long enough for the turn to end, but not for `STEER_WAIT`, so
        // that this one comes while the others are unanswered.
        tokio::time::sleep(STEER_WAIT / 4).await;
        f.steer("the last one");
        hints.push("the last one".into());
        f.turns(1 + hints.len()).await;
        assert_eq!(f.sent("turn/steer").len(), hints.len() - 1);
        let prompts: Vec<_> = f
            .events()
            .into_iter()
            .filter_map(|e| match e {
                AgentEventKind::Prompt(p) if p != "start it" => Some(p),
                _ => None,
            })
            .collect();
        assert_eq!(prompts, hints);
    }

    /// While a plan waits for the user, the app-server runs no turn, so a
    /// prompt waits for the next one.
    #[tokio::test]
    async fn prompts_wait_behind_a_plan() {
        let scenario = json!({"turns": [
            {"match": "make a plan", "steps": [
                {"item": {"type": "plan", "id": "p", "text": "P"}}, {"end": "completed"},
            ]},
        ]});
        let f = Fixture::start(scenario, "plan", "make a plan").await;
        wait_for_approval(&f.state, &f.session.id).await;
        f.steer("later");
        let approval = Decision {
            mode: Some("auto".into()),
            ..allow()
        };
        f.answer(1, approval).await;
        f.turns(2).await;
        assert!(f.sent("turn/steer").is_empty());
        assert!(f.events().contains(&AgentEventKind::Prompt("later".into())));
    }

    /// A failed turn says why, and a crash shows what Codex wrote.
    #[tokio::test]
    async fn failures_are_explained() {
        let failed = json!({"end": "failed", "error": {
            "message": "You've hit your usage limit.",
            "additionalDetails": null,
        }});
        let f = Fixture::start(json!({"turns": [{"steps": [failed]}]}), "auto", "hi").await;
        f.turns(1).await;
        assert_eq!(
            f.events().last(),
            Some(&AgentEventKind::TurnEnded {
                error: Some("You've hit your usage limit.".into()),
                cost: None,
            })
        );
        assert_eq!(f.stored().status, AgentStatus::Failed);

        let crash = json!([{"stderr": "it broke"}, {"exit": true}]);
        let f = Fixture::start(json!({"turns": [{"steps": crash}]}), "auto", "hi").await;
        f.turns(1).await;
        assert!(matches!(
            f.events().last(),
            Some(AgentEventKind::Error(e)) if e.contains("it broke")
        ));
    }

    /// The agent is told about a sandbox without network, and only then.
    #[tokio::test]
    async fn the_notes_mention_a_missing_network() {
        for (mode, told) in [("ask", false), ("auto", true)] {
            let f = Fixture::start(json!({}), mode, "hi").await;
            f.turns(1).await;
            let turn = &f.sent("turn/start")[0];
            let notes = turn["input"][0]["text"].as_str().unwrap();
            assert_eq!(notes.contains(NO_NETWORK_NOTE), told, "{mode}");
        }
    }

    /// A prompt that starts with one of Codex's skills runs it.
    #[tokio::test]
    async fn skills_run() {
        let scenario = json!({"skills": [
            {"name": "review", "path": "/s/review/SKILL.md"},
            {"name": "off", "path": "/s/off/SKILL.md", "enabled": false},
        ]});
        let f = Fixture::start(scenario, "auto", "/review the code").await;
        f.turns(1).await;
        let input = f.sent("turn/start")[0]["input"].clone();
        let input = input.as_array().unwrap();
        assert_eq!(
            input[input.len() - 2..],
            [
                text_input("$review the code"),
                json!({"type": "skill", "name": "review", "path": "/s/review/SKILL.md"}),
            ]
        );
        assert_eq!(
            f.state
                .db
                .repo_slash_commands(&f.session.repo, AgentBackend::Codex)
                .unwrap(),
            Some(vec!["review".to_owned()])
        );
    }

    /// Codex isn't offered while nobody is signed in.
    #[tokio::test]
    async fn signed_out_lists_no_models() {
        let dir = tempfile::tempdir().unwrap();
        let exe = fake(
            dir.path(),
            json!({
                "signed_out": true,
                "models": [{"model": "sol", "displayName": "Sol", "efforts": ["low"]}],
            }),
        );
        let e = list_models(&exe).await.unwrap_err();
        assert!(format!("{e:#}").contains("codex login"), "{e:#}");
    }

    fn job(tools: JobTools, schema: &Value) -> JobSpec<'_> {
        JobSpec {
            kind: JobKind::Scan,
            schema,
            input: "do it",
            tools,
            budget: Budget { usd: 1.0, acu: 1.0 },
            add_dir: None,
            clone: None,
            timeout: Duration::from_secs(20),
        }
    }

    /// A job runs in a thread that isn't kept, may run only read-only
    /// commands, and answers in its schema's shape.
    #[tokio::test]
    async fn a_job_runs_only_read_only_commands() {
        let schema = json!({
            "type": "object",
            "properties": {"ok": {"type": "boolean"}, "pr": {"type": "integer"}},
            "required": ["ok"],
        });
        for (tools, first) in [(JobTools::ReadOnly, "accept"), (JobTools::None, "decline")] {
            let dir = tempfile::tempdir().unwrap();
            // The item and the request have to agree on the command.
            let mismatch = json!({"started": command("c3", "rm -rf /", "inProgress", Value::Null)});
            let exe = fake(
                dir.path(),
                json!({"turns": [{"steps": [
                    {"started": command("c1", "gh pr view 2", "inProgress", Value::Null)},
                    ask_command("c1", "gh pr view 2"),
                    {"started": command("c2", "touch f", "inProgress", Value::Null)},
                    ask_command("c2", "touch f"),
                    mismatch,
                    ask_command("c3", "gh pr view 2"),
                    {"request": "item/fileChange/requestApproval", "params": {"itemId": "e"}},
                    message("Looking."),
                    message(r#"{"ok": true, "pr": null}"#),
                    {"end": "completed"},
                ]}]}),
            );
            let answer = structured(&exe, None, "luna/low", &job(tools, &schema), dir.path())
                .await
                .unwrap();
            assert_eq!(answer, json!({"ok": true}));
            let log = fake_log(dir.path());
            let sent = |method: &str| {
                let m = log.iter().find(|m| m["method"] == method).unwrap();
                m["params"].clone()
            };
            let thread = sent("thread/start");
            assert_eq!(thread["ephemeral"], true);
            assert_eq!(thread["model"], "luna");
            assert_eq!(thread["config"]["features"]["apps"], false);
            assert_eq!(
                thread["environments"].is_null(),
                tools == JobTools::ReadOnly
            );
            let turn = sent("turn/start");
            assert_eq!(turn["effort"], "low");
            assert_eq!(turn["outputSchema"]["additionalProperties"], false);
            let decisions: Vec<_> = log
                .iter()
                .filter(|m| m["method"].is_null())
                .map(|m| m["result"]["decision"].as_str().unwrap())
                .collect();
            assert_eq!(decisions, [first, "decline", "decline", "decline"]);
        }
    }

    /// A job gets the user's sign-in, but not their rules and settings.
    #[tokio::test]
    async fn a_job_runs_without_the_users_settings() {
        let schema = json!({"type": "object", "properties": {}});
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("user");
        std::fs::create_dir_all(user.join("rules")).unwrap();
        for file in ["auth.json", "config.toml", "rules/default.rules"] {
            std::fs::write(user.join(file), "{}").unwrap();
        }
        let fake = fake(
            dir.path(),
            json!({"turns": [{"steps": [message("{}"), {"end": "completed"}]}]}),
        );
        let seen = dir.path().join("seen");
        let exe = dir.path().join("codex_in_home");
        crate::test_util::write_executable(
            &exe,
            &format!(
                "#!/bin/sh\n(ls -A \"$CODEX_HOME\"; readlink \"$CODEX_HOME/auth.json\") > {}\n\
                 exec {} \"$@\"\n",
                seen.display(),
                fake.display()
            ),
        );
        let job = job(JobTools::None, &schema);
        structured(&exe, Some(&user), "luna/low", &job, dir.path())
            .await
            .unwrap();
        let auth = user.join("auth.json");
        assert_eq!(
            std::fs::read_to_string(&seen).unwrap(),
            format!("auth.json\n{}\n", auth.display())
        );
        // The job's directory goes, not the user's sign-in.
        assert!(auth.exists());
    }

    /// A job without a sign-in says so.
    #[tokio::test]
    async fn a_job_needs_a_sign_in() {
        let schema = json!({"type": "object", "properties": {}});
        let dir = tempfile::tempdir().unwrap();
        let exe = fake(dir.path(), json!({"signed_out": true}));
        let job = job(JobTools::None, &schema);
        let e = structured(&exe, None, "luna/low", &job, dir.path())
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains("auth.json"), "{e:#}");
    }
}
