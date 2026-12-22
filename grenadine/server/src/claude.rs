//! The Claude Code backend. Every prompt runs one `claude -p` process
//! that resumes the session and reads the prompt as a stream-json
//! message, and its stream-json output becomes the session's transcript.
//! Background jobs like summaries and cleanup scans run `claude -p` with
//! `--output-format json --json-schema` instead.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, anyhow, bail};
use futures::FutureExt as _;
use futures::future::BoxFuture;
use grenadine_core::api::{
    AgentBackend, AgentEventKind, AgentModelInfo, AgentSession, AgentStatus, PatchHunk, TaskStatus,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use crate::agent::{
    Backend, Hint, JobKind, JobSpec, JobTools, ModelList, OutputLines, Stopper, Turn, TurnSink,
};
use crate::sync::State;

/// How long Claude Code waits for an MCP tool call, in milliseconds. The
/// permission tool waits for a person, so make it the most Claude Code
/// allows (about 24 days). 0 doesn't mean "never" here; it becomes 1s.
const MCP_TOOL_TIMEOUT_MS: &str = "2147483647";

/// How long Claude Code lets an MCP tool call go without a response or
/// progress before it gives up, in milliseconds. It's 5 minutes for HTTP
/// servers by default, which would cut off a person who's away from the
/// page. 0 turns the check off.
const MCP_TOOL_IDLE_TIMEOUT_MS: &str = "0";

/// How long `claude -p` waits for its background tasks after the last
/// answer, in milliseconds, before it stops them and exits. It's 10
/// minutes by default, which cuts off a subagent that implements
/// something. 0 means as long as they run.
const PRINT_BG_WAIT_CEILING_MS: &str = "0";

/// How long Claude Code may go on after an answer before the session
/// shows as waiting on a background task. Without a background task, it
/// exits right after the answer.
const BACKGROUND_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// How long a turn that ran background tasks still takes hints once it
/// looks over. The end of a task wakes Claude up for a turn of its own,
/// which starts within milliseconds.
const WAKE_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// What every turn is told beyond the session's own notes. The Bash tool's
/// `description` is optional, and Claude tends to leave it out of a whole
/// session once it left it out of the first call.
pub(crate) const DESCRIPTION_NOTE: &str = "Give every Bash call a `description`, even a simple \
    one. The user may see it in the transcript in place of the command.";

/// The `initialize` control request the Agent SDK starts with. Claude Code
/// answers it without calling a model.
const INITIALIZE: &str =
    r#"{"type":"control_request","request_id":"models","request":{"subtype":"initialize"}}"#;

/// The Claude Code backend: the `claude` executable and what it offers.
pub struct Claude {
    /// The `claude` executable.
    exe: PathBuf,
    /// The models Claude Code offers.
    models: ModelList,
}

impl Claude {
    pub fn new(exe: PathBuf) -> Claude {
        Claude {
            exe,
            models: ModelList::default(),
        }
    }
}

impl Backend for Claude {
    fn models(&self) -> BoxFuture<'_, Result<Vec<AgentModelInfo>>> {
        self.models
            .get("Claude Code", || list_models(&self.exe))
            .boxed()
    }

    fn turn<'a>(
        &'a self,
        state: &'a std::sync::Arc<State>,
        session: &'a AgentSession,
        t: Turn<'a>,
        sink: TurnSink<'a>,
    ) -> BoxFuture<'a, Result<AgentStatus>> {
        turn(&self.exe, state, session, t, sink).boxed()
    }

    fn structured<'a>(
        &'a self,
        job: &'a JobSpec<'a>,
        cwd: &'a Path,
    ) -> BoxFuture<'a, Result<Value>> {
        structured(&self.exe, job, cwd).boxed()
    }
}

/// Asks Claude Code for its models the way the Agent SDK does.
async fn list_models(claude: &Path) -> Result<Vec<AgentModelInfo>> {
    let mut child = tokio::process::Command::new(claude)
        .args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--no-session-persistence",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("running {}", claude.display()))?;
    // Stdin stays open until the answer is in, so claude waits for more.
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(format!("{INITIALIZE}\n").as_bytes())
        .await?;
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let read = async {
        while let Some(line) = lines.next_line().await? {
            if let Some(models) = parse_models(&line) {
                return Ok(models);
            }
        }
        bail!("claude exited without listing its models")
    };
    let models = tokio::time::timeout(std::time::Duration::from_secs(30), read)
        .await
        .context("claude didn't list its models in time")?;
    drop(stdin);
    let _ = child.kill().await;
    models
}

/// The models in the answer to `INITIALIZE`, if `line` is that answer.
/// Entries that don't parse are skipped.
fn parse_models(line: &str) -> Option<Vec<AgentModelInfo>> {
    let v = serde_json::from_str::<Value>(line).ok()?;
    let response = &v["response"];
    if v["type"] != "control_response" || response["request_id"] != "models" {
        return None;
    }
    Some(
        response["response"]["models"]
            .as_array()?
            .iter()
            .filter_map(|m| serde_json::from_value(m.clone()).ok())
            .collect(),
    )
}

/// The stream-json user message that gives Claude `prompt` with the images
/// in `dir` named `images`, and `attached`, what it's told about the
/// files attached to the prompt. The text goes last: Claude Code only
/// takes a prompt for a slash command when its last block is the command.
/// `uuid` is the message's id, which `--replay-user-messages` echoes
/// once Claude gets the message.
async fn user_message(
    prompt: &str,
    dir: &Path,
    images: &[String],
    attached: Option<&str>,
    uuid: Option<&str>,
) -> Result<String> {
    let mut content = Vec::new();
    for name in images {
        let bytes = tokio::fs::read(dir.join(name))
            .await
            .with_context(|| format!("can't read the image {name}"))?;
        content.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": crate::agent::media_type(name).unwrap_or("image/png"),
                "data": base64::engine::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    bytes,
                ),
            },
        }));
    }
    if let Some(attached) = attached {
        content.push(json!({"type": "text", "text": attached}));
    }
    if !prompt.trim().is_empty() {
        content.push(json!({"type": "text", "text": prompt}));
    }
    let mut message = json!({
        "type": "user",
        "message": {"role": "user", "content": content},
        "parent_tool_use_id": null,
    });
    if let Some(uuid) = uuid {
        message["uuid"] = uuid.into();
    }
    Ok(format!("{message}\n"))
}

/// What a turn with `notes` appends to Claude Code's system prompt.
fn system_prompt(notes: &[String]) -> String {
    let mut parts: Vec<&str> = notes.iter().map(String::as_str).collect();
    parts.push(DESCRIPTION_NOTE);
    parts.join("\n\n")
}

/// Runs `t` as a `claude -p` turn of `session` and returns the status the
/// session ends up in; `sink` gets what the turn's output means for the
/// transcript.
async fn turn(
    claude: &Path,
    state: &State,
    session: &AgentSession,
    t: Turn<'_>,
    mut sink: TurnSink<'_>,
) -> Result<AgentStatus> {
    let Turn {
        prompt,
        images,
        attached,
        mode,
        model,
        mcp_url,
        notes,
    } = t;
    let id = &session.id;
    let mcp = json!({
        "mcpServers": {
            "grenadine": {
                "type": "http",
                "url": mcp_url,
            }
        }
    });
    let mut cmd = crate::agent::backend_command(state, session, claude);
    cmd.arg("-p");
    // Claude's session ID is grenadine's.
    if let Some(backend_session) = state.db.backend_session(id)? {
        cmd.args(["--resume", &backend_session]);
    } else {
        cmd.args(["--session-id", id]);
    }
    cmd.args([
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
        // Says when Claude gets each hint.
        "--replay-user-messages",
        "--permission-mode",
        mode.as_str(),
        "--permission-prompt-tool",
        "mcp__grenadine__approve",
    ])
    .arg("--allowedTools")
    .args(crate::mcp::ALLOWED_TOOLS)
    .arg("--mcp-config")
    .arg(mcp.to_string())
    .arg("--append-system-prompt")
    .arg(system_prompt(notes))
    .env("MCP_TOOL_TIMEOUT", MCP_TOOL_TIMEOUT_MS)
    .env(
        "CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT",
        MCP_TOOL_IDLE_TIMEOUT_MS,
    )
    .env(
        "CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS",
        PRINT_BG_WAIT_CEILING_MS,
    );
    if let Some(model) = model.filter(|m| m != "default") {
        cmd.arg("--model").arg(model);
    }
    // The files attached to this prompt or earlier ones are read without
    // asking for permission. Only read: they're what the transcript
    // serves as the files sent, so changing them still asks. The rule goes
    // in even before the session has files: a hint can bring its first.
    let attachments = state.agents.attachments().join(id);
    cmd.arg("--allowedTools").arg(read_rule(&attachments));
    let images_dir = state.agents.images().join(id);
    let input = user_message(prompt, &images_dir, images, attached, None).await?;
    let mut child = cmd
        .spawn()
        .with_context(|| format!("can't run {}", claude.display()))?;
    let stopper = Stopper::sigint(&child);
    state.agents.set_stopper(id, stopper.clone());
    // The prompt goes through stdin so that one starting with `-` isn't
    // taken for a flag. If claude exits without reading it, its exit status
    // and stderr below say why. Stdin stays open for the user's hints
    // until the turn's answer, and while a background task of the turn
    // runs: Claude Code exits once it's closed and its tasks are over.
    let mut stdin = child.stdin.take();
    if let Some(pipe) = &mut stdin
        && let Err(e) = pipe.write_all(input.as_bytes()).await
    {
        if e.kind() != std::io::ErrorKind::BrokenPipe {
            return Err(e.into());
        }
        stdin = None;
    }
    let mut hints = state.agents.open_hints(id);
    let mut taking_hints = stdin.is_some();
    if !taking_hints {
        crate::agent::close_hints(state, id, &mut hints);
    }
    // Hints are written by a task of their own, so that the loop below
    // keeps reading Claude's output meanwhile: a hint with images can be
    // more than a pipe holds, and Claude writing to a full stdout would
    // stop reading its stdin. Dropping `writer` closes stdin once the
    // writes before it are done.
    let (mut writer, mut written) = match stdin {
        Some(pipe) => {
            let (writer, written) = hint_writer(pipe);
            (Some(writer), written)
        }
        None => (None, mpsc::unbounded_channel().1),
    };
    // The hints written to Claude, or being written, that it hasn't got
    // yet, by uuid.
    let mut sent: Vec<String> = Vec::new();
    // Hints of `sent` not in the transcript yet: a hint shows once it's
    // written, so one that can't be is queued without ever showing.
    let mut unshown: HashMap<String, Hint> = HashMap::new();
    // Whether the agent's last answer came, and was without an error,
    // since it last got a hint.
    let mut answered: Option<bool> = None;
    // The tasks that started with a tool call and haven't ended, by
    // their task id, which their end carries even without the tool call.
    // Hints go in while one runs: Claude takes one as a turn of its own.
    let mut tasks: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Whether any task started, whose end may wake Claude up again.
    let mut ran_tasks = false;
    // When the turn takes no more hints, unless Claude goes on until then.
    let mut closing: Option<tokio::time::Instant> = None;

    let stderr = crate::agent::stderr_tail(child.stderr.take().unwrap());
    let mut lines = OutputLines::new(child.stdout.take().unwrap(), stopper);
    // When a process still running after its answer shows as waiting on
    // a background task. The short grace keeps a process that's just
    // exiting from showing as one. Lines the transcript skips, like a
    // background subagent's, don't put the deadline off.
    let mut deadline = None;
    // The loop runs in a block of its own so that whichever way it ends,
    // e.g. on an error reading Claude's output, the hints are settled
    // below: the page shows a hint as on its way until they are.
    let looped = async {
        loop {
            // Once the agent has answered, has every hint and has no
            // background task left, the turn takes no more: closing stdin
            // lets Claude Code exit, or go on with only the tasks it didn't
            // say it started. Hints sent meanwhile wait for the next turn.
            // A task's end can wake Claude up after that, and stdin can't
            // be opened again, so a turn that ran tasks waits for it first.
            // After a failed answer Claude may not go on to the hints it
            // hasn't got, so stdin closes then at once: Claude Code takes
            // them or exits, and those it doesn't take are dropped.
            let grace = match answered {
                Some(true) if sent.is_empty() && tasks.is_empty() => Some(if ran_tasks {
                    WAKE_GRACE
                } else {
                    std::time::Duration::ZERO
                }),
                Some(false) => Some(std::time::Duration::ZERO),
                _ => None,
            };
            let now = tokio::time::Instant::now();
            closing = grace
                .filter(|_| taking_hints)
                .map(|grace| closing.unwrap_or(now + grace));
            if closing.is_some_and(|at| at <= now) {
                closing = None;
                taking_hints = false;
                crate::agent::close_hints(state, id, &mut hints);
                writer = None;
            }
            let next = async {
                match deadline {
                    Some(at) => tokio::time::timeout_at(at, lines.next(state)).await.ok(),
                    None => Some(lines.next(state).await),
                }
            };
            let line = tokio::select! {
                line = next => line,
                // The top of the loop closes stdin.
                () = tokio::time::sleep_until(closing.unwrap_or(now)), if closing.is_some() => {
                    continue;
                }
                hint = hints.recv(), if taking_hints => {
                    let Some(hint) = hint else {
                        // The user stopped the turn.
                        taking_hints = false;
                        writer = None;
                        continue;
                    };
                    let uuid = crate::agent::uuid();
                    let attached = crate::attachments::note(
                        state.agents.attachments(),
                        id,
                        &hint.attachments,
                    );
                    let message = user_message(
                        &hint.prompt,
                        &images_dir,
                        &hint.images,
                        attached.as_deref(),
                        Some(&uuid),
                    )
                    .await;
                    let message = message.inspect_err(|e| {
                        tracing::warn!("agent {id}: hint: {e:#}");
                    });
                    let queued = match (message, &writer) {
                        (Ok(message), Some(writer)) => {
                            writer.send((uuid.clone(), message)).is_ok()
                        }
                        _ => false,
                    };
                    if queued {
                        sent.push(uuid.clone());
                        unshown.insert(uuid, hint);
                    } else {
                        // Claude can't take it: it runs as the next turn
                        // instead, so the user's text isn't lost.
                        crate::agent::requeue_hint(state, id, hint);
                    }
                    continue;
                }
                Some((uuid, ok)) = written.recv(), if !unshown.is_empty() => {
                    if ok {
                        show(&mut sink, &mut unshown, &uuid)?;
                    } else if let Some(hint) = unshown.remove(&uuid) {
                        sent.retain(|u| *u != uuid);
                        crate::agent::requeue_hint(state, id, hint);
                    }
                    continue;
                }
            };
            let line = match line {
                Some(line) => line?,
                None => {
                    sink.background();
                    deadline = None;
                    continue;
                }
            };
            let Some(line) = line else {
                break;
            };
            match parse_line(&line) {
                Parsed::Replayed { uuid } => {
                    if let Some(i) = sent.iter().position(|u| *u == uuid) {
                        sent.remove(i);
                        // Claude can echo it before the writer says it
                        // wrote it.
                        show(&mut sink, &mut unshown, &uuid)?;
                        // A hint Claude gets after its answer starts a
                        // turn of its own, which has to end in turn.
                        sink.resumed();
                        answered = None;
                        sink.event(AgentEventKind::HintDelivered { id: uuid })?;
                    }
                }
                Parsed::Started { model, commands } => {
                    // Claude Code says this at the start of every turn: one
                    // after the answer is Claude woken up by a task's end,
                    // and has to end in turn.
                    if answered == Some(true) {
                        sink.resumed();
                        answered = None;
                        deadline = None;
                    }
                    sink.started(id, model)?;
                    if let Some(commands) = commands {
                        sink.commands(AgentBackend::Claude, &commands)?;
                    }
                }
                Parsed::TaskOver { task } => {
                    tasks.remove(&task);
                }
                Parsed::Events(events) => {
                    // A task starting or ending isn't the agent working, so
                    // it leaves the deadline alone.
                    // A hint Claude hasn't got yet makes a turn of its own
                    // after the answer, in the same process.
                    if let Some(last) = events.last().filter(|e| !e.is_task()) {
                        deadline = matches!(last, AgentEventKind::TurnEnded { error: None, .. })
                            .then(|| tokio::time::Instant::now() + BACKGROUND_GRACE)
                            .filter(|_| sent.is_empty());
                    }
                    for kind in &events {
                        match kind {
                            AgentEventKind::TurnEnded { error, .. } => {
                                answered = Some(error.is_none());
                            }
                            AgentEventKind::TaskStarted { task, .. } => {
                                tasks.insert(task.clone());
                                ran_tasks = true;
                            }
                            AgentEventKind::TaskEnded { task, .. } => {
                                tasks.remove(task);
                            }
                            _ => {}
                        }
                    }
                    for kind in events {
                        sink.event(kind)?;
                    }
                }
            }
        }
        anyhow::Ok(())
    }
    .await;
    if taking_hints {
        crate::agent::close_hints(state, id, &mut hints);
    }
    drop(writer);
    for uuid in sent {
        // One that never showed may not even have been written: it runs
        // as the next turn.
        if let Some(hint) = unshown.remove(&uuid) {
            crate::agent::requeue_hint(state, id, hint);
        } else if let Err(e) = sink.event(AgentEventKind::HintDropped { id: uuid }) {
            tracing::warn!("agent {id}: {e:#}");
        }
    }
    looped?;
    let exit = child.wait().await?;
    if !tasks.is_empty() {
        // Claude Code waits for its tasks before it exits, so their ends
        // went unnoticed: while one is open, stdin stays open too.
        tracing::debug!("agent {id}: claude exited with tasks not ended: {tasks:?}");
    }
    let stderr = stderr.await.unwrap_or_default();
    sink.finish(|| {
        let mut message = format!("claude exited without finishing the turn ({exit})");
        if !stderr.is_empty() {
            message += &format!(":\n{stderr}");
        }
        message
    })
}

/// A hint's uuid and the stream-json message that carries it.
type HintWrite = (String, String);

/// A hint's uuid and whether it was written.
type HintWritten = (String, bool);

/// Starts the task that writes hints to Claude's stdin, in the order
/// they're sent. It answers each with its uuid and whether it was
/// written, and closes stdin once the sender is dropped.
fn hint_writer(
    mut pipe: tokio::process::ChildStdin,
) -> (
    mpsc::UnboundedSender<HintWrite>,
    mpsc::UnboundedReceiver<HintWritten>,
) {
    let (writer, mut messages) = mpsc::unbounded_channel::<HintWrite>();
    let (results, written) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some((uuid, message)) = messages.recv().await {
            let ok = pipe.write_all(message.as_bytes()).await.is_ok();
            let _ = results.send((uuid, ok));
        }
    });
    (writer, written)
}

/// Puts a hint that has been written into the transcript, once.
fn show(sink: &mut TurnSink<'_>, unshown: &mut HashMap<String, Hint>, uuid: &str) -> Result<()> {
    if let Some(hint) = unshown.remove(uuid) {
        sink.event(AgentEventKind::Hint {
            id: uuid.to_owned(),
            prompt: hint.prompt,
            images: hint.images,
            attachments: hint.attachments,
        })?;
    }
    Ok(())
}

/// Claude Code's config directory: `$CLAUDE_CONFIG_DIR`, or `~/.claude`.
pub(crate) fn config_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|d| !d.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".claude")
        })
}

/// The commands that an init line says a prompt can start with: its
/// skills and slash commands, sorted, without the ones bound to the
/// terminal, which don't work under `-p`.
fn init_commands(init: &Value) -> Option<Vec<String>> {
    let names = |key: &str| {
        init[key]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>())
    };
    let (skills, commands) = (names("skills"), names("slash_commands"));
    if skills.is_none() && commands.is_none() {
        return None;
    }
    let terminal = names("terminal_slash_commands").unwrap_or_default();
    let all: std::collections::BTreeSet<&str> = skills
        .into_iter()
        .chain(commands)
        .flatten()
        .filter(|n| !terminal.contains(n))
        .collect();
    Some(all.into_iter().map(str::to_owned).collect())
}

/// What one line of `--output-format stream-json` means for the transcript.
#[derive(Debug, PartialEq)]
enum Parsed {
    /// Claude Code created (or resumed) its session with `model`.
    Started {
        model: Option<String>,
        /// The commands a prompt can start with; `None` when the line
        /// doesn't list them.
        commands: Option<Vec<String>>,
    },
    /// Claude got the user message with `uuid`, e.g. a hint.
    Replayed {
        uuid: String,
    },
    Events(Vec<AgentEventKind>),
    /// The task `task`, which has no tool call, ended. It has no row to
    /// change, but may be one the turn waits on.
    TaskOver {
        task: String,
    },
}

/// What a `task_started` or `task_notification` line says about the tool
/// call that started the task. `None` for a task without a tool call.
fn task_event(v: &Value) -> Option<AgentEventKind> {
    let id = v["tool_use_id"].as_str()?.to_owned();
    let task = v["task_id"].as_str()?.to_owned();
    if v["subtype"] == "task_started" {
        return Some(AgentEventKind::TaskStarted { id, task });
    }
    let status = match v["status"].as_str().unwrap_or_default() {
        "completed" => TaskStatus::Completed,
        "failed" => TaskStatus::Failed,
        // Claude Code reports a task once, at its end, so a status this
        // doesn't know, or none, is an end too.
        _ => TaskStatus::Stopped,
    };
    Some(AgentEventKind::TaskEnded { id, task, status })
}

/// The text of a tool result, whose content is a string or a list of blocks.
fn result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| match b["type"].as_str() {
                Some("text") => b["text"].as_str().unwrap_or_default().to_owned(),
                Some(other) => format!("[{other}]"),
                None => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// The images in a tool result as `data:` URLs, which `store_images`
/// replaces with ids before the result is stored.
fn result_images(content: &Value) -> Vec<String> {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "image" && b["source"]["type"] == "base64")
        .filter_map(|b| {
            let source = &b["source"];
            Some(format!(
                "data:{};base64,{}",
                source["media_type"].as_str()?,
                source["data"].as_str()?
            ))
        })
        .collect()
}

/// The hunks of a file tool's `structuredPatch`, or none when the result
/// has no patch.
fn patch(result: &Value) -> Vec<PatchHunk> {
    result["structuredPatch"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|h| {
            Some(PatchHunk {
                old_start: h["oldStart"].as_u64()? as usize,
                new_start: h["newStart"].as_u64()? as usize,
                lines: h["lines"]
                    .as_array()?
                    .iter()
                    .filter_map(|l| Some(l.as_str()?.to_owned()))
                    .collect(),
            })
        })
        .collect()
}

/// How many tokens the context holds after an assistant message.
fn context_tokens(usage: &Value) -> Option<u64> {
    if !usage.is_object() {
        return None;
    }
    let fields = [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
        "output_tokens",
    ];
    Some(fields.iter().filter_map(|f| usage[f].as_u64()).sum())
}

/// Picks the parts of a stream-json line that the transcript shows. Lines
/// of subagents (with a `parent_tool_use_id`) and unknown lines are
/// skipped, so a newer Claude Code degrades to showing less.
fn parse_line(line: &str) -> Parsed {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return Parsed::Events(Vec::new());
    };
    if !v["parent_tool_use_id"].is_null() {
        return Parsed::Events(Vec::new());
    }
    let blocks = || v["message"]["content"].as_array().into_iter().flatten();
    let events = match v["type"].as_str() {
        Some("system") if v["subtype"] == "init" => {
            let model = v["model"].as_str().unwrap_or_default();
            return Parsed::Started {
                model: (!model.is_empty()).then(|| model.to_owned()),
                commands: init_commands(&v),
            };
        }
        // A task of the session's own agent, by the tool call that
        // started it. Tasks of subagents have no row to show on.
        Some("system")
            if matches!(
                v["subtype"].as_str(),
                Some("task_started" | "task_notification")
            ) && v["owned_by_subagent"].as_bool() != Some(true) =>
        {
            match (task_event(&v), v["task_id"].as_str()) {
                (Some(event), _) => vec![event],
                // An end without a tool call may still be that of a task
                // that started with one.
                (None, Some(task)) if v["subtype"] == "task_notification" => {
                    return Parsed::TaskOver {
                        task: task.to_owned(),
                    };
                }
                (None, _) => Vec::new(),
            }
        }
        Some("stream_event") => {
            let delta = &v["event"]["delta"];
            match (v["event"]["type"].as_str(), delta["type"].as_str()) {
                (Some("content_block_delta"), Some("text_delta")) => delta["text"]
                    .as_str()
                    .map(|t| AgentEventKind::TextDelta(t.to_owned()))
                    .into_iter()
                    .collect(),
                (Some("content_block_delta"), Some("thinking_delta")) => delta["thinking"]
                    .as_str()
                    .map(|t| AgentEventKind::ThinkingDelta(t.to_owned()))
                    .into_iter()
                    .collect(),
                _ => Vec::new(),
            }
        }
        Some("assistant") => blocks()
            .filter_map(|b| match b["type"].as_str()? {
                "text" => Some(AgentEventKind::Text(b["text"].as_str()?.to_owned())),
                "thinking" => b["thinking"]
                    .as_str()
                    .filter(|t| !t.is_empty())
                    .map(|t| AgentEventKind::Thinking(t.to_owned())),
                "tool_use" => Some(AgentEventKind::ToolUse {
                    id: b["id"].as_str()?.to_owned(),
                    name: b["name"].as_str()?.to_owned(),
                    input: b["input"].to_string(),
                    parent: None,
                }),
                _ => None,
            })
            .chain(
                context_tokens(&v["message"]["usage"]).map(|tokens| AgentEventKind::Usage {
                    tokens: Some(tokens),
                    window: None,
                }),
            )
            .collect(),
        Some("user") if v["isReplay"].as_bool() == Some(true) => {
            return Parsed::Replayed {
                uuid: v["uuid"].as_str().unwrap_or_default().to_owned(),
            };
        }
        Some("user") => blocks()
            .filter(|b| b["type"] == "tool_result")
            .map(|b| AgentEventKind::ToolResult {
                id: b["tool_use_id"].as_str().unwrap_or_default().to_owned(),
                content: result_text(&b["content"]),
                is_error: b["is_error"].as_bool().unwrap_or(false),
                // A message carries one tool result, and its patch is
                // beside it.
                patch: patch(&v["tool_use_result"]),
                images: result_images(&b["content"]),
            })
            .collect(),
        Some("result") => {
            let error = v["is_error"].as_bool().unwrap_or(false).then(|| {
                v["result"]
                    .as_str()
                    .filter(|r| !r.is_empty())
                    .or(v["subtype"].as_str())
                    .unwrap_or("error")
                    .to_owned()
            });
            // The main model has the largest window; subagents' may be
            // smaller.
            let window = v["modelUsage"]
                .as_object()
                .into_iter()
                .flat_map(|m| m.values())
                .filter_map(|m| m["contextWindow"].as_u64())
                .max();
            let usage = window.map(|w| AgentEventKind::Usage {
                tokens: None,
                window: Some(w),
            });
            usage
                .into_iter()
                .chain([AgentEventKind::TurnEnded {
                    error,
                    cost: v["total_cost_usd"].as_f64(),
                }])
                .collect()
        }
        _ => Vec::new(),
    };
    Parsed::Events(events)
}

/// The settings that have this binary check each of a job's Bash commands
/// as its PreToolUse hook, `cleanup::bash_hook`.
fn bash_hook_settings() -> Result<Value> {
    // Not the executable's path: once a build has replaced the file, the
    // path has another version's binary, or none, at it.
    let exe = format!("/proc/{}/exe", std::process::id());
    // Claude Code only blocks the command on 2. A job can outlive the
    // server, and then the PID, and with it the executable, can be another
    // process's: only the server's hook prints the allow marker.
    let hook = format!(
        "[ \"$({exe} {})\" = {} ] || exit 2",
        crate::cleanup::BASH_HOOK_ARG,
        crate::cleanup::BASH_HOOK_ALLOW,
    );
    Ok(json!({"hooks": {"PreToolUse": [{
        "matcher": "Bash",
        "hooks": [{"type": "command", "command": hook}],
    }]}}))
}

/// The model `kind` of job runs on.
fn job_model(kind: JobKind) -> &'static str {
    match kind {
        JobKind::Summary | JobKind::Scan | JobKind::NeedsInput => "haiku",
        JobKind::Prune | JobKind::Handoff => "sonnet",
    }
}

/// Runs `claude -p --output-format json --json-schema` for `job` on its
/// input in `cwd` and returns its `structured_output`.
async fn structured(claude: &Path, job: &JobSpec<'_>, cwd: &Path) -> Result<Value> {
    let name = job.kind.name();
    let mut cmd = tokio::process::Command::new(claude);
    cmd.args([
        "-p",
        "--model",
        job_model(job.kind),
        "--output-format",
        "json",
    ])
    .arg("--json-schema")
    .arg(job.schema.to_string())
    .args(["--no-session-persistence", "--strict-mcp-config"])
    // Not the project settings of a clone it runs in, which could
    // allow more tools or add hooks.
    .args(["--setting-sources", "user"]);
    let (tools, allowed): (_, &[&str]) = match job.tools {
        JobTools::None => ("", &[]),
        JobTools::ReadOnly => {
            cmd.arg("--settings").arg(bash_hook_settings()?.to_string());
            ("Read,Glob,Grep,Bash", crate::cleanup::READ_ONLY_TOOLS)
        }
    };
    cmd.arg("--tools").arg(tools);
    cmd.args(["--permission-mode", "dontAsk", "--max-budget-usd"])
        .arg(job.budget.usd.to_string());
    if let Some(add_dir) = job.add_dir {
        cmd.arg("--add-dir").arg(add_dir);
    }
    // Last, since it takes every value up to the next flag.
    if !allowed.is_empty() {
        cmd.arg("--allowedTools").args(allowed);
    }
    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("can't run {}", claude.display()))?;
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(job.input.as_bytes()).await?;
    drop(stdin);
    let out = tokio::time::timeout(job.timeout, child.wait_with_output())
        .await
        .map_err(|_| anyhow!("the {name} took longer than {}s", job.timeout.as_secs()))??;
    structured_output(name, &out.stdout).with_context(|| {
        let stderr = String::from_utf8_lossy(&out.stderr);
        format!("claude exited with {}: {}", out.status, stderr.trim())
    })
}

/// The structured output in `claude -p --output-format json --json-schema`
/// output.
pub fn structured_output(name: &str, stdout: &[u8]) -> Result<Value> {
    let mut result: Value = serde_json::from_slice(stdout).context("no result")?;
    if result["is_error"].as_bool() != Some(false) {
        let why = result["result"]
            .as_str()
            .or(result["subtype"].as_str())
            .unwrap_or("unknown error");
        bail!("the {name} failed: {why}");
    }
    Ok(result["structured_output"].take())
}

/// The permission rule that lets Claude Code read the files under `dir`,
/// an absolute path, which rules write with a leading `//`.
fn read_rule(dir: &Path) -> String {
    format!("Read(/{}/**)", dir.display())
}

#[cfg(test)]
pub(crate) mod tests {
    use grenadine_core::api::AgentBackend;

    use super::*;
    use crate::agent::tests::state_with_claude;

    /// A claude that lists "sonnet" and nothing else. It reads the request
    /// first: exiting before then would fail the listing with a broken pipe,
    /// and a backend that can't list its models accepts any model.
    pub(crate) const LISTS_SONNET: &str = "#!/bin/sh\nread -r request\necho '{\"type\":\"control_response\",\"response\":{\"request_id\":\"models\",\"response\":{\"models\":[{\"value\":\"sonnet\",\"displayName\":\"Sonnet\",\"description\":\"d\"}]}}}'\n";

    fn events(line: &str) -> Vec<AgentEventKind> {
        match parse_line(line) {
            Parsed::Events(e) => e,
            Parsed::Started { .. } => panic!("{line} started a session"),
            Parsed::Replayed { .. } => panic!("{line} is a replay"),
            Parsed::TaskOver { .. } => panic!("{line} is a task's end"),
        }
    }

    /// With `--replay-user-messages`, Claude Code echoes each user
    /// message once it gets it, a hint with the uuid it was sent with.
    /// Tool results aren't replays.
    #[test]
    fn parses_replayed_user_messages() {
        assert_eq!(
            parse_line(
                r#"{"type":"user","message":{"role":"user","content":"steer"},"uuid":"11111111-2222-4333-8444-555555555555","isReplay":true,"parent_tool_use_id":null}"#
            ),
            Parsed::Replayed {
                uuid: "11111111-2222-4333-8444-555555555555".into()
            }
        );
        assert_eq!(
            events(
                r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"t","type":"tool_result","content":"done","is_error":false}]},"uuid":"u","parent_tool_use_id":null}"#
            ),
            [AgentEventKind::ToolResult {
                id: "t".into(),
                content: "done".into(),
                is_error: false,
                patch: Vec::new(),
                images: Vec::new(),
            }]
        );
    }

    /// Lines as Claude Code 2.1 writes them, shortened.
    #[test]
    fn parses_stream_json() {
        assert_eq!(
            parse_line(
                r#"{"type":"system","subtype":"init","cwd":"/w","session_id":"s","tools":[],"model":"claude-opus-4-6"}"#
            ),
            Parsed::Started {
                model: Some("claude-opus-4-6".into()),
                commands: None,
            }
        );
        assert_eq!(
            parse_line(
                r#"{"type":"system","subtype":"init","session_id":"s","model":"m","slash_commands":["foo","doctor","compact","baz"],"terminal_slash_commands":["doctor"],"skills":["foo","bar"]}"#
            ),
            Parsed::Started {
                model: Some("m".into()),
                commands: Some(vec![
                    "bar".into(),
                    "baz".into(),
                    "compact".into(),
                    "foo".into()
                ]),
            }
        );
        assert_eq!(
            parse_line(
                r#"{"type":"system","subtype":"init","session_id":"s","model":"claude-opus-4-6[1m]"}"#
            ),
            Parsed::Started {
                model: Some("claude-opus-4-6[1m]".into()),
                commands: None,
            }
        );
        assert_eq!(
            events(r#"{"type":"system","subtype":"hook_started","session_id":"s"}"#),
            []
        );
        assert_eq!(
            events(
                r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}},"parent_tool_use_id":null}"#
            ),
            [AgentEventKind::TextDelta("Hel".into())]
        );
        assert_eq!(
            events(
                r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Pon"}},"parent_tool_use_id":null}"#
            ),
            [AgentEventKind::ThinkingDelta("Pon".into())]
        );
        assert_eq!(
            events(
                r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{"}},"parent_tool_use_id":null}"#
            ),
            []
        );
        assert_eq!(
            events(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":""},{"type":"text","text":"Hello"},{"type":"tool_use","id":"toolu_1","name":"Write","input":{"file_path":"/w/b.txt","content":"hello\n"},"caller":{"type":"direct"}}],"usage":{"input_tokens":3,"cache_creation_input_tokens":1000,"cache_read_input_tokens":40000,"output_tokens":500,"service_tier":"standard"}},"parent_tool_use_id":null,"session_id":"s"}"#
            ),
            [
                AgentEventKind::Text("Hello".into()),
                AgentEventKind::ToolUse {
                    id: "toolu_1".into(),
                    name: "Write".into(),
                    input: r#"{"content":"hello\n","file_path":"/w/b.txt"}"#.into(),
                    parent: None,
                },
                AgentEventKind::Usage {
                    tokens: Some(41_503),
                    window: None,
                },
            ]
        );
        // A non-empty thinking block is kept; an empty one is dropped.
        assert_eq!(
            events(
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Pondering"},{"type":"thinking","thinking":""}]},"parent_tool_use_id":null,"session_id":"s"}"#
            ),
            [AgentEventKind::Thinking("Pondering".into())]
        );
        assert_eq!(
            events(
                r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_1","type":"tool_result","content":"No shell for you","is_error":true}]},"parent_tool_use_id":null}"#
            ),
            [AgentEventKind::ToolResult {
                id: "toolu_1".into(),
                content: "No shell for you".into(),
                is_error: true,
                patch: vec![],
                images: vec![],
            }]
        );
        assert_eq!(
            events(
                r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_2","type":"tool_result","content":[{"type":"text","text":"a"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBO"}}]}]},"parent_tool_use_id":null}"#
            ),
            [AgentEventKind::ToolResult {
                id: "toolu_2".into(),
                content: "a\n[image]".into(),
                is_error: false,
                patch: vec![],
                images: vec!["data:image/png;base64,iVBO".into()],
            }]
        );
        assert_eq!(
            events(
                r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_3","type":"tool_result","content":"Updated"}]},"parent_tool_use_id":null,"tool_use_result":{"filePath":"/w/a.rs","structuredPatch":[{"oldStart":4,"oldLines":2,"newStart":4,"newLines":2,"lines":[" a","-b","+c"]}]}}"#
            ),
            [AgentEventKind::ToolResult {
                id: "toolu_3".into(),
                content: "Updated".into(),
                is_error: false,
                patch: vec![PatchHunk {
                    old_start: 4,
                    new_start: 4,
                    lines: vec![" a".into(), "-b".into(), "+c".into()],
                }],
                images: vec![],
            }]
        );
        assert_eq!(
            events(
                r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]},"parent_tool_use_id":null}"#
            ),
            []
        );
        assert_eq!(
            events(
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"sub"}]},"parent_tool_use_id":"toolu_9"}"#
            ),
            []
        );
        assert_eq!(
            events(
                r#"{"type":"system","subtype":"task_started","task_id":"b1","tool_use_id":"toolu_4","description":"Sleep","is_backgrounded":true,"task_type":"local_bash"}"#
            ),
            [AgentEventKind::TaskStarted {
                id: "toolu_4".into(),
                task: "b1".into(),
            }]
        );
        assert_eq!(
            events(
                r#"{"type":"system","subtype":"task_notification","task_id":"b1","tool_use_id":"toolu_4","status":"failed","output_file":"/tmp/o","summary":"exit code 1"}"#
            ),
            [AgentEventKind::TaskEnded {
                id: "toolu_4".into(),
                task: "b1".into(),
                status: TaskStatus::Failed,
            }]
        );
        // A subagent's task, one without a tool call, and the patch that
        // comes before a notification have no row to change.
        assert_eq!(
            events(
                r#"{"type":"system","subtype":"task_started","task_id":"b2","tool_use_id":"toolu_5","owned_by_subagent":true}"#
            ),
            []
        );
        // An end without a tool call still names its task, which may be
        // one the turn waits on, and an end without a status is an end.
        assert_eq!(
            parse_line(
                r#"{"type":"system","subtype":"task_notification","task_id":"b3","status":"completed"}"#
            ),
            Parsed::TaskOver { task: "b3".into() }
        );
        assert_eq!(
            events(
                r#"{"type":"system","subtype":"task_notification","task_id":"b1","tool_use_id":"toolu_4"}"#
            ),
            [AgentEventKind::TaskEnded {
                id: "toolu_4".into(),
                task: "b1".into(),
                status: TaskStatus::Stopped,
            }]
        );
        assert_eq!(
            events(
                r#"{"type":"system","subtype":"task_updated","task_id":"b1","patch":{"status":"completed"}}"#
            ),
            []
        );
        assert_eq!(
            events(
                r#"{"type":"result","subtype":"success","is_error":false,"result":"done","total_cost_usd":0.5,"modelUsage":{"claude-haiku-4-5":{"contextWindow":200000},"claude-opus-4-6":{"inputTokens":3,"contextWindow":1000000}}}"#
            ),
            [
                AgentEventKind::Usage {
                    tokens: None,
                    window: Some(1_000_000),
                },
                AgentEventKind::TurnEnded {
                    error: None,
                    cost: Some(0.5)
                },
            ]
        );
        assert_eq!(
            events(r#"{"type":"result","subtype":"error_during_execution","is_error":true}"#),
            [AgentEventKind::TurnEnded {
                error: Some("error_during_execution".into()),
                cost: None
            }]
        );
        assert_eq!(events("not json"), []);
    }

    /// A turn's end written before its cost was called `cost` still loads.
    #[test]
    fn reads_old_turn_ended_costs() {
        let event: AgentEventKind =
            serde_json::from_str(r#"{"turn_ended":{"error":null,"cost_usd":0.5}}"#).unwrap();
        assert_eq!(
            event,
            AgentEventKind::TurnEnded {
                error: None,
                cost: Some(0.5),
            }
        );
    }

    /// Claude Code lists its models in its answer to `initialize`, as
    /// 2.1 writes it, shortened. The backend it shows offers them.
    #[tokio::test]
    async fn lists_models() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let script = format!(
            r#"#!/bin/sh
read -r request
echo "$* | $request" >> {log}
echo '{{"type":"system","subtype":"hook_started"}}'
echo '{{"type":"control_response","response":{{"subtype":"success","request_id":"models","response":{{"commands":[],"models":[{{"value":"default","resolvedModel":"claude-opus-5-5","displayName":"Default (recommended)","description":"Opus 5.5"}},{{"value":"sonnet","displayName":"Sonnet 5.5","description":"Efficient","supportsEffort":true}},{{"displayName":"no value"}}]}}}}}}'
"#,
            log = log.display()
        );
        let state = state_with_claude(&fx, dir.path(), &script);
        let models = [
            AgentModelInfo {
                value: "default".into(),
                display_name: "Default (recommended)".into(),
                description: "Opus 5.5".into(),
            },
            AgentModelInfo {
                value: "sonnet".into(),
                display_name: "Sonnet 5.5".into(),
                description: "Efficient".into(),
            },
        ];
        let backends = state.agents.backends().await;
        assert_eq!(backends.len(), 1);
        let info = &backends[0];
        assert_eq!(info.backend, AgentBackend::Claude);
        assert_eq!(info.models, models);
        assert!(state.agents.offers(AgentBackend::Claude, None).await);
        assert!(
            state
                .agents
                .offers(AgentBackend::Claude, Some("sonnet"))
                .await
        );
        assert!(
            !state
                .agents
                .offers(AgentBackend::Claude, Some("--help"))
                .await
        );

        // Claude Code is asked once, without a prompt or a session to keep.
        let log = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            log,
            format!(
                "-p --input-format stream-json --output-format stream-json --verbose \
                 --no-session-persistence | {INITIALIZE}\n"
            )
        );
    }

    /// Without a list, the models are empty and prompts can ask for any
    /// model that can't pass for a flag; Claude Code rejects one it
    /// doesn't have.
    #[tokio::test]
    async fn offers_any_model_without_a_list() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_claude(&fx, dir.path(), "#!/bin/sh\nexit 1\n");
        let backends = state.agents.backends().await;
        assert_eq!(backends.len(), 1);
        assert_eq!(backends[0].models, []);
        let offers = async |model| state.agents.offers(AgentBackend::Claude, model).await;
        assert!(offers(None).await);
        assert!(offers(Some("opus")).await);
        assert!(!offers(Some("--help")).await);
        assert!(!offers(Some("")).await);
    }

    #[test]
    fn parses_structured_output() {
        let ok = json!({
            "is_error": false,
            "structured_output": {"items": []},
        });
        assert_eq!(
            structured_output("scan", ok.to_string().as_bytes()).unwrap(),
            json!({"items": []})
        );
        let failed = json!({"is_error": true, "subtype": "error_max_budget_usd"});
        let e = structured_output("scan", failed.to_string().as_bytes()).unwrap_err();
        assert!(format!("{e:#}").contains("error_max_budget_usd"), "{e:#}");
        assert!(structured_output("scan", b"").is_err());
    }
}
