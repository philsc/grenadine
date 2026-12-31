//! The Antigravity backend: `agy acp`, run through the ACP client in
//! `acp`. This is what Antigravity does in its own way: its tools' names
//! and inputs, its plans, which it writes as artifacts and then ends the
//! prompt for, its models, and the token counts it reports in place of a
//! cost. `agy` has spoken ACP since its 1.5 releases.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, anyhow, bail};
use futures::FutureExt as _;
use futures::future::BoxFuture;
use grenadine_core::api::{
    AgentBackend, AgentModelInfo, AgentSession, AgentStatus, ApprovalOption, PermissionMode,
};
use serde_json::{Map, Value, json};

use crate::acp::{self, Dialect, ToolCall};
use crate::agent::{Backend, Budget, JobKind, JobSpec, ModelList, Turn, TurnSink};
use crate::rpc::{Notification, Rpc};
use crate::sync::State;

/// How Antigravity runs: its executable and the models of its background
/// jobs.
pub struct AntigravityConfig {
    /// The `agy` executable.
    pub exe: PathBuf,
    /// The model summaries and cleanup scans run on.
    pub job_model: String,
    /// The model checks for stale cleanup items run on, and handoffs
    /// written from a session's transcript.
    pub prune_model: String,
}

/// The Antigravity backend: how it runs and what it offers.
pub struct Antigravity {
    config: AntigravityConfig,
    /// The models Antigravity offers.
    models: ModelList,
}

impl Antigravity {
    pub fn new(config: AntigravityConfig) -> Antigravity {
        Antigravity {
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

impl Backend for Antigravity {
    fn models(&self) -> BoxFuture<'_, Result<Vec<AgentModelInfo>>> {
        self.models
            .get("Antigravity", || list_models(&self.config.exe))
            .boxed()
    }

    fn turn<'a>(
        &'a self,
        state: &'a std::sync::Arc<State>,
        session: &'a AgentSession,
        t: Turn<'a>,
        sink: TurnSink<'a>,
    ) -> BoxFuture<'a, Result<AgentStatus>> {
        acp::turn(&DIALECT, &self.config.exe, state, session, t, sink).boxed()
    }

    fn structured<'a>(
        &'a self,
        job: &'a JobSpec<'a>,
        cwd: &'a Path,
    ) -> BoxFuture<'a, Result<Value>> {
        acp::structured(
            &DIALECT,
            &self.config.exe,
            self.job_model(job.kind),
            job,
            cwd,
        )
        .boxed()
    }
}

/// How long listing the models may take.
const LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The first agy release with `acp`.
const FIRST_ACP: (u64, u64) = (1, 5);

/// The models Antigravity offers, from `agy models`, which prints each as
/// its id, a tab and its name. They come with their thinking level, e.g.
/// `gemini-4-neon-high`. An agy from before `acp` offers none, though its
/// `models` works all the same.
async fn list_models(exe: &Path) -> Result<Vec<AgentModelInfo>> {
    // It runs where nothing of anyone else's is loaded from.
    let dir = crate::agent::private_dir()
        .context("can't create a directory for listing Antigravity's models")?;
    check_version(exe, dir.path()).await?;
    let output = tokio::process::Command::new(exe)
        .arg("models")
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(LIST_TIMEOUT, output)
        .await
        .map_err(|_| anyhow!("agy didn't list its models in time"))?
        .with_context(|| format!("running {}", exe.display()))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let models = parse_models(&stdout);
    if !output.status.success() || models.is_empty() {
        // What agy said explains it, e.g. that the user isn't signed in.
        let stderr = String::from_utf8_lossy(&output.stderr);
        let said = [stdout.trim(), stderr.trim()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        bail!("agy models listed no models ({}):\n{said}", output.status);
    }
    Ok(models)
}

/// Fails for an agy from before `acp`, as `agy --version` says, e.g.
/// `1.2.15`. A version it doesn't say, or that can't be read, is let
/// through, and `models` or `acp` says what's wrong instead.
async fn check_version(exe: &Path, dir: &Path) -> Result<()> {
    let output = tokio::process::Command::new(exe)
        .arg("--version")
        .current_dir(dir)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let Ok(Ok(output)) = tokio::time::timeout(LIST_TIMEOUT, output).await else {
        return Ok(());
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let version = stdout.trim();
    if output.status.success()
        && let Some(v) = parse_version(version)
        && v < FIRST_ACP
    {
        bail!(
            "agy {version} has no `acp`; Antigravity needs agy {}.{} or newer",
            FIRST_ACP.0,
            FIRST_ACP.1
        );
    }
    Ok(())
}

/// The major and minor version in `agy --version`'s output, its last word.
fn parse_version(output: &str) -> Option<(u64, u64)> {
    let mut parts = output.split_whitespace().last()?.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// The models in what `agy models` printed; lines that aren't an id, a
/// tab and a name, like its "Fetching available models...", are skipped.
fn parse_models(stdout: &str) -> Vec<AgentModelInfo> {
    stdout
        .lines()
        .filter_map(|line| {
            let (id, name) = line.split_once('\t')?;
            let (id, name) = (id.trim(), name.trim());
            (!id.is_empty() && !id.contains(' ') && !name.is_empty()).then(|| AgentModelInfo {
                value: id.to_owned(),
                display_name: name.to_owned(),
                description: String::new(),
            })
        })
        .collect()
}

/// How Antigravity speaks ACP.
pub struct AntigravityDialect;

/// Antigravity's dialect.
pub static DIALECT: AntigravityDialect = AntigravityDialect;

/// The prefix Antigravity gives the tools of the MCP server named
/// grenadine. The transcript has them under Claude's
/// `mcp__grenadine__`, which is how the turn knows them as grenadine's.
/// A user's own server named e.g. `grenadine_x` would come under the same
/// prefix; its tools still ask unless they're named like grenadine's.
const GRENADINE_TOOLS: &str = "mcp_grenadine_";

impl Dialect for AntigravityDialect {
    fn backend(&self) -> AgentBackend {
        AgentBackend::Antigravity
    }

    fn name(&self) -> &'static str {
        "agy"
    }

    /// Antigravity's updates don't say which subagent they're about.
    fn subagent<'a>(&self, _meta: &'a Value) -> Option<&'a str> {
        None
    }

    fn tool_name(&self, call: &ToolCall) -> String {
        // A call without a name is shown by its title.
        let name = call
            .name
            .as_deref()
            .or(call.title.as_deref())
            .unwrap_or_default();
        match name {
            "run_command" => "Bash".to_owned(),
            "read_file" => "Read".to_owned(),
            "edit_file" => "Edit".to_owned(),
            "write_file" if presents_plan(&call.raw_input) => "ExitPlanMode".to_owned(),
            "write_file" => "Write".to_owned(),
            "search_web" => "WebSearch".to_owned(),
            "ask_question" => "AskUserQuestion".to_owned(),
            other => match other.strip_prefix(GRENADINE_TOOLS) {
                Some(tool) => format!("mcp__grenadine__{tool}"),
                None => other.to_owned(),
            },
        }
    }

    /// Antigravity's inputs have capitalized keys of their own, which
    /// become the ones the transcript knows each tool's input by.
    fn tool_input(&self, name: &str, raw_input: &Value, _meta: &Value) -> Value {
        let Some(raw) = raw_input.as_object() else {
            return raw_input.clone();
        };
        match name {
            "ExitPlanMode" => json!({"plan": raw.get("Content")}),
            "AskUserQuestion" => questions(raw),
            _ => {
                let renamed = raw.iter().map(|(key, value)| {
                    let key = match (name, key.as_str()) {
                        ("Bash", "CommandLine") => "command",
                        ("Read" | "Edit" | "Write", "Path") => "file_path",
                        ("Edit", "Target") => "old_string",
                        ("Edit", "Replacement") => "new_string",
                        ("Write", "Content") => "content",
                        // What the call is for, in the agent's words,
                        // unless the input has a description of its own.
                        (_, "toolSummary") if !raw.contains_key("description") => "description",
                        (_, key) => key,
                    };
                    (key.to_owned(), value.clone())
                });
                Value::Object(renamed.collect())
            }
        }
    }

    /// Antigravity reports no running cost.
    fn spent(&self, _usage_meta: &Value) -> Option<f64> {
        None
    }

    fn turn_cost(&self, _n: &Notification) -> Option<f64> {
        None
    }

    fn permission_rule<'a>(&self, _meta: &'a Value) -> Option<&'a str> {
        None
    }

    fn editable_command(&self, _meta: &Value) -> Option<String> {
        None
    }

    /// Antigravity never asks about a plan in a permission request.
    fn plan_option(
        &self,
        _mode: &PermissionMode,
        _options: &[ApprovalOption],
    ) -> Option<(String, Option<PermissionMode>)> {
        None
    }

    /// Antigravity writes its plan as an artifact, says "reply to approve"
    /// and ends the prompt.
    fn plans_end_prompts(&self) -> bool {
        true
    }

    /// The request names its tool call itself.
    fn elicitation_tool_call<'a>(&self, _meta: &'a Value) -> Option<&'a str> {
        None
    }

    /// The schema's questions are keyed q1, q2, ...; each one's text is
    /// its title, which the answers are keyed by, and its options are
    /// numbered constants titled with their text. An answer that is none
    /// of the options goes in the question's `_other` property; a question
    /// without one has no place for it.
    fn elicitation_content(
        &self,
        schema: &Value,
        answers: &BTreeMap<String, Vec<String>>,
    ) -> Option<Map<String, Value>> {
        let mut content = Map::new();
        let properties = schema["properties"].as_object();
        for (key, property) in properties.into_iter().flatten() {
            let multi = property["type"] == "array";
            let options = if multi {
                &property["items"]["anyOf"]
            } else {
                &property["oneOf"]
            };
            let (Some(options), Some(given)) = (
                options.as_array(),
                property["title"].as_str().and_then(|t| answers.get(t)),
            ) else {
                continue;
            };
            let constant = |answer: &String| {
                options
                    .iter()
                    .find(|o| o["title"].as_str() == Some(answer))
                    .map(|o| o["const"].clone())
            };
            let picked: Vec<Value> = given.iter().filter_map(constant).collect();
            let other: Vec<&str> = given
                .iter()
                .filter(|a| constant(a).is_none())
                .map(String::as_str)
                .collect();
            if multi {
                // Too few picks, e.g. none besides an answer of the user's
                // own, would fail the form's `minItems`.
                let min_items = property["minItems"].as_u64().unwrap_or_default();
                if picked.len() as u64 >= min_items {
                    content.insert(key.clone(), json!(picked));
                }
            } else if let Some(first) = picked.into_iter().next() {
                content.insert(key.clone(), first);
            }
            if !other.is_empty() {
                let other_key = format!("{key}_other");
                schema["properties"].get(&other_key)?;
                content.insert(other_key, json!(other.join(", ")));
            }
        }
        Some(content)
    }

    /// The notes go on the system prompt. Each turn's replace the last
    /// one's, so they're sent even when there are none.
    fn session_meta(&self, notes: &[String]) -> Option<Value> {
        Some(json!({"antigravity": {"systemPrompt": {"append": notes.join("\n\n")}}}))
    }

    fn current_model(&self, result: &Value) -> Option<String> {
        result["models"]["currentModelId"]
            .as_str()
            .map(str::to_owned)
    }

    /// `session/set_model` takes a model with its thinking level, as
    /// `agy models` lists them; the `model` config option has them apart.
    fn set_model(&self, session: &str, model: &str) -> (&'static str, Value) {
        (
            "session/set_model",
            json!({"sessionId": session, "modelId": model}),
        )
    }

    /// The answer is empty; an unknown model is an error instead.
    fn model_set(&self, _result: &Value, requested: &str) -> Option<String> {
        Some(requested.to_owned())
    }

    /// Antigravity counts tokens: what a prompt took, cached ones too.
    fn prompt_cost(&self, result: &Value) -> Option<f64> {
        result["usage"]["totalTokens"].as_f64()
    }

    /// Runs `agy acp` inside its terminal sandbox. When `worktree` is a git
    /// worktree whose shared `.git` directory sits outside it, `--add-dir`
    /// grants sandbox access to that `.git` directory so `git` commands
    /// don't fail and fall back to bypassing the sandbox.
    ///
    /// The trade-off: `--add-dir` adds the directory to the workspace, and
    /// agy has no read-only form of it, so sandboxed commands may write the
    /// whole shared `.git` like the worktree itself. That's state every
    /// worktree of the clone shares: refs, the stash, the config and the
    /// other worktrees' `HEAD` and index. Without it, every `git` command
    /// would have to leave the sandbox, which asks each time and then runs
    /// with no restrictions at all.
    fn turn_args(&self, worktree: &Path) -> Vec<OsString> {
        let mut args = vec![OsString::from("--sandbox")];
        if let Some(common) = git_common_dir(worktree) {
            args.push(OsString::from("--add-dir"));
            args.push(common.into_os_string());
        }
        args
    }

    /// In `plan` mode, `agy acp --sandbox` still asks for permission on
    /// every `run_command`. Allow sandboxed ones (`BypassSandbox` absent or
    /// `false`) automatically so exploration doesn't prompt on every step,
    /// while still asking when `BypassSandbox` is `true` or for other tools.
    ///
    /// Sandboxed isn't read-only: agy's sandbox blocks the network and
    /// writes outside the workspace, but not writes inside it, which
    /// includes the shared `.git` that `turn_args` adds. So in plan mode on
    /// Antigravity, commands like `git reset --hard`, `git commit`,
    /// `git stash drop`, `git branch -D` or `rm -rf` run without asking,
    /// unlike plan mode on the other backends. That's the price of not
    /// prompting on every command while agy explores, which it does only
    /// through `run_command`. File edits through agy's own tools still ask.
    fn auto_allow_in_mode(
        &self,
        mode: &PermissionMode,
        tool_name: &str,
        raw_inputs: &[&Value],
    ) -> bool {
        if *mode != PermissionMode::plan() || tool_name != "Bash" {
            return false;
        }
        let mut saw_object = false;
        for input in raw_inputs {
            let Some(obj) = input.as_object() else {
                continue;
            };
            saw_object = true;
            if let Some(bypass) = obj.get("BypassSandbox")
                && !bypass.is_null()
                && bypass != &Value::Bool(false)
            {
                return false;
            }
        }
        saw_object
    }

    /// Asking before edits and commands, which is "default".
    fn job_mode(&self) -> &'static str {
        "default"
    }

    /// Antigravity says what a prompt took only once it's answered, so
    /// there's nothing to stop a job by but its timeout.
    fn job_budget(&self, _budget: &Budget) -> (f64, &'static str) {
        (f64::INFINITY, "tokens")
    }

    /// `agy acp` has no request for deleting a session, so `agy
    /// conversations clean` does it, which it also does while the process
    /// that ran the session is alive.
    fn forget<'a>(
        &'a self,
        _rpc: &'a mut Rpc,
        exe: &'a Path,
        session: &'a str,
    ) -> BoxFuture<'a, ()> {
        async move {
            let clean = tokio::process::Command::new(exe)
                .args(["conversations", "clean", "--yes", session])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .status();
            let _ = tokio::time::timeout(acp::FORGET_TIMEOUT, clean).await;
        }
        .boxed()
    }
}

/// The shared `.git` directory of a git worktree when it sits outside
/// `worktree`. Returns `None` for normal clones (where `.git` is a
/// directory), non-git directories, or unreadable gitdir links.
fn git_common_dir(worktree: &Path) -> Option<PathBuf> {
    let gitdir = linked_git_dir(worktree)?;
    let common = match std::fs::read_to_string(gitdir.join("commondir")) {
        Ok(rel) if !rel.trim().is_empty() => gitdir.join(rel.trim()),
        _ => gitdir,
    };
    let common = common.canonicalize().ok()?;
    let root = worktree
        .canonicalize()
        .unwrap_or_else(|_| worktree.to_path_buf());
    (!common.starts_with(&root)).then_some(common)
}

/// The git directory that `worktree`'s `.git` file links to. `None` for
/// normal clones (where `.git` is a directory), non-git directories, or
/// unreadable gitdir links.
fn linked_git_dir(worktree: &Path) -> Option<PathBuf> {
    let dot_git = worktree.join(".git");
    if !std::fs::metadata(&dot_git).ok()?.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let line = text.lines().next()?.trim();
    let gitdir = line.strip_prefix("gitdir:")?.trim();
    if gitdir.is_empty() {
        return None;
    }
    Some(worktree.join(gitdir))
}

/// The git directories of a git worktree that sit outside `worktree`: its
/// shared `.git` and its own one in there. Empty for anything else.
pub fn linked_git_dirs(worktree: &Path) -> Vec<PathBuf> {
    let own = linked_git_dir(worktree).and_then(|d| d.canonicalize().ok());
    match (git_common_dir(worktree), own) {
        (Some(common), Some(own)) if own != common => vec![common, own],
        (common, _) => common.into_iter().collect(),
    }
}

/// Whether a `write_file` call presents a plan: an artifact that asks
/// for the user's feedback, like `implementation_plan.md`. Antigravity
/// then ends the prompt and waits for the next one to approve it. The
/// `walkthrough.md` it writes after its work asks for none.
fn presents_plan(raw_input: &Value) -> bool {
    raw_input["ArtifactMetadata"]["RequestFeedback"] == true
}

/// An `ask_question` call's input as the transcript's `AskUserQuestion`
/// has it: Antigravity's options are plain strings.
fn questions(raw: &Map<String, Value>) -> Value {
    let questions = raw.get("questions").and_then(Value::as_array);
    let questions: Vec<Value> = questions
        .into_iter()
        .flatten()
        .map(|q| {
            let options: Vec<Value> = q["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|label| json!({"label": label, "description": ""}))
                .collect();
            json!({
                "question": q["question"],
                "header": "",
                "options": options,
                "multiSelect": q["is_multi_select"] == true,
            })
        })
        .collect();
    json!({"questions": questions})
}

#[cfg(test)]
mod tests {
    use grenadine_core::api::CostUnit;

    use super::*;

    /// A tool call as `agy acp` 1.5.23 writes it inside a session/update.
    fn call(name: &str, raw_input: Value) -> ToolCall {
        serde_json::from_value(json!({
            "toolCallId": "call_1",
            "name": name,
            "status": "in_progress",
            "title": "a title",
            "rawInput": raw_input,
        }))
        .unwrap()
    }

    /// The transcript's name and input for a call.
    fn tool(name: &str, raw_input: Value) -> (String, Value) {
        let call = call(name, raw_input);
        let name = DIALECT.tool_name(&call);
        let input = DIALECT.tool_input(&name, &call.raw_input, &call.meta);
        (name, input)
    }

    #[test]
    fn tools_come_under_the_transcripts_names() {
        assert_eq!(
            tool(
                "run_command",
                json!({"CommandLine": "ls", "WaitMsBeforeAsync": 5000, "toolSummary": "List files"}),
            ),
            (
                "Bash".to_owned(),
                json!({"command": "ls", "WaitMsBeforeAsync": 5000, "description": "List files"}),
            )
        );
        assert_eq!(
            tool("read_file", json!({"Path": "/w/a.txt"})),
            ("Read".to_owned(), json!({"file_path": "/w/a.txt"}))
        );
        assert_eq!(
            tool(
                "edit_file",
                json!({"Path": "/w/a.txt", "Target": "a", "Replacement": "b"}),
            ),
            (
                "Edit".to_owned(),
                json!({"file_path": "/w/a.txt", "old_string": "a", "new_string": "b"}),
            )
        );
        assert_eq!(
            tool(
                "write_file",
                json!({"Path": "/w/b.txt", "Content": "b", "Overwrite": true}),
            ),
            (
                "Write".to_owned(),
                json!({"file_path": "/w/b.txt", "content": "b", "Overwrite": true}),
            )
        );
        // Grenadine's own tools get the names Claude has them under. The
        // summary Antigravity adds to every call's input isn't sent to the
        // tool.
        assert_eq!(
            tool(
                "mcp_grenadine_show_image",
                json!({"path": "a.png", "toolSummary": "Show it"}),
            ),
            (
                "mcp__grenadine__show_image".to_owned(),
                json!({"path": "a.png", "description": "Show it"}),
            )
        );
        // An input's own description is kept over the summary.
        assert_eq!(
            tool(
                "mcp_other_tool",
                json!({"description": "real", "toolSummary": "Do it"}),
            ),
            (
                "mcp_other_tool".to_owned(),
                json!({"description": "real", "toolSummary": "Do it"}),
            )
        );
        // The web search's input is the transcript's as it comes.
        assert_eq!(
            tool("search_web", json!({"query": "rust"})),
            ("WebSearch".to_owned(), json!({"query": "rust"}))
        );
        // Anything else keeps its name.
        assert_eq!(
            tool("invoke_subagent", json!({"Name": "x"})),
            ("invoke_subagent".to_owned(), json!({"Name": "x"}))
        );
        assert_eq!(tool("manage_task", Value::Null).1, Value::Null);
        // A call without a name goes by its title.
        let mut nameless = call("x", Value::Null);
        nameless.name = None;
        assert_eq!(DIALECT.tool_name(&nameless), "a title");
    }

    /// An artifact that asks for feedback is a plan; the walkthrough
    /// written after the work isn't.
    #[test]
    fn an_artifact_that_asks_for_feedback_is_a_plan() {
        let artifact = |feedback: bool| {
            json!({
                "ArtifactMetadata": {"RequestFeedback": feedback, "UserFacing": true},
                "Content": "## Goal\nDo the thing.\n",
                "Overwrite": true,
                "Path": "/home/u/.gemini/antigravity-cli/brain/s/implementation_plan.md",
            })
        };
        assert_eq!(
            tool("write_file", artifact(true)),
            (
                "ExitPlanMode".to_owned(),
                json!({"plan": "## Goal\nDo the thing.\n"}),
            )
        );
        assert_eq!(tool("write_file", artifact(false)).0, "Write");
        assert!(DIALECT.plans_end_prompts());
    }

    #[test]
    fn questions_get_the_transcripts_shape() {
        let (name, input) = tool(
            "ask_question",
            json!({"questions": [
                {"question": "Tea or coffee?", "options": ["Tea", "Coffee"], "is_multi_select": false},
                {"question": "Which cakes?", "options": ["Lemon"], "is_multi_select": true},
            ]}),
        );
        assert_eq!(name, "AskUserQuestion");
        assert_eq!(
            input,
            json!({"questions": [
                {
                    "question": "Tea or coffee?",
                    "header": "",
                    "options": [
                        {"label": "Tea", "description": ""},
                        {"label": "Coffee", "description": ""},
                    ],
                    "multiSelect": false,
                },
                {
                    "question": "Which cakes?",
                    "header": "",
                    "options": [{"label": "Lemon", "description": ""}],
                    "multiSelect": true,
                },
            ]})
        );
    }

    /// The forms are as `agy acp` 1.5.23 sends them.
    #[test]
    fn answers_pick_the_options_constants() {
        let schema = json!({
            "type": "object",
            "properties": {
                "q1": {
                    "type": "string",
                    "title": "Tea or coffee?",
                    "oneOf": [{"const": "1", "title": "Tea"}, {"const": "2", "title": "Coffee"}],
                },
                "q1_other": {"type": "string", "title": "Other"},
                "q2": {
                    "type": "array",
                    "title": "Which cakes?",
                    "items": {"anyOf": [
                        {"const": "1", "title": "Lemon"},
                        {"const": "2", "title": "Carrot"},
                    ]},
                },
                "q2_other": {"type": "string", "title": "Other"},
                "q3": {
                    "type": "string",
                    "title": "Milk?",
                    "oneOf": [{"const": "1", "title": "Yes"}, {"const": "2", "title": "No"}],
                },
                "q3_other": {"type": "string", "title": "Other"},
                "q4": {
                    "type": "string",
                    "title": "Sugar?",
                    "oneOf": [{"const": "1", "title": "Yes"}],
                },
                "q5": {
                    "type": "array",
                    "title": "Which jams?",
                    "minItems": 1,
                    "items": {"anyOf": [{"const": "1", "title": "Plum"}]},
                },
                "q5_other": {"type": "string", "title": "Other"},
            },
        });
        let answers = |pairs: &[(&str, &[&str])]| {
            pairs
                .iter()
                .map(|(q, a)| ((*q).to_owned(), a.iter().map(|a| (*a).to_owned()).collect()))
                .collect::<BTreeMap<String, Vec<String>>>()
        };
        assert_eq!(
            DIALECT
                .elicitation_content(
                    &schema,
                    &answers(&[
                        ("Tea or coffee?", &["Coffee"]),
                        ("Which cakes?", &["Carrot", "Lemon", "Plum"]),
                        // An answer of the user's own.
                        ("Milk?", &["Oat"]),
                        ("Sugar?", &["Yes"]),
                        // Only one of the user's own, where one pick is due.
                        ("Which jams?", &["Fig"]),
                    ]),
                )
                .map(Value::Object),
            Some(json!({
                "q1": "2",
                "q2": ["2", "1"],
                "q2_other": "Plum",
                "q3_other": "Oat",
                "q4": "1",
                "q5_other": "Fig",
            }))
        );
        // An answer of the user's own where the form has no place for it.
        assert_eq!(
            DIALECT.elicitation_content(&schema, &answers(&[("Sugar?", &["Honey"])])),
            None
        );
    }

    #[test]
    fn parses_the_model_list() {
        let models = parse_models(
            "Fetching available models...\n\
             gemini-4-neon-high\tGemini 4 Neon (High)\n\
             claude-sonnet-5-5-low\tClaude Sonnet 5.5 (Low)\n\
             \n\
             Error: something else\twith a tab\n",
        );
        let listed: Vec<_> = models
            .iter()
            .map(|m| (m.value.as_str(), m.display_name.as_str()))
            .collect();
        assert_eq!(
            listed,
            [
                ("gemini-4-neon-high", "Gemini 4 Neon (High)"),
                ("claude-sonnet-5-5-low", "Claude Sonnet 5.5 (Low)"),
            ]
        );
    }

    /// The session's model, the notes and a prompt's tokens, as `agy acp`
    /// 1.5.23 has them.
    #[test]
    fn reads_and_writes_the_sessions_own_fields() {
        let created = json!({
            "sessionId": "s",
            "models": {"availableModels": [], "currentModelId": "gemini-4-neon-high"},
            "configOptions": [{"id": "model", "currentValue": "gemini-4-neon"}],
        });
        assert_eq!(
            DIALECT.current_model(&created).as_deref(),
            Some("gemini-4-neon-high")
        );
        assert_eq!(
            DIALECT.set_model("s", "gemini-4-carbon-low"),
            (
                "session/set_model",
                json!({"sessionId": "s", "modelId": "gemini-4-carbon-low"}),
            )
        );
        assert_eq!(
            DIALECT
                .model_set(&json!({}), "gemini-4-carbon-low")
                .as_deref(),
            Some("gemini-4-carbon-low")
        );
        assert_eq!(
            DIALECT.session_meta(&["One.".to_owned(), "Two.".to_owned()]),
            Some(json!({"antigravity": {"systemPrompt": {"append": "One.\n\nTwo."}}}))
        );
        let answered = json!({
            "stopReason": "end_turn",
            "usage": {"inputTokens": 17031, "outputTokens": 781, "totalTokens": 42283},
        });
        assert_eq!(DIALECT.prompt_cost(&answered), Some(42283.0));
        assert_eq!(
            DIALECT.prompt_cost(&json!({"stopReason": "end_turn"})),
            None
        );
    }

    /// Antigravity's modes and cost unit.
    #[test]
    fn antigravity_modes() {
        let agy = AgentBackend::Antigravity;
        assert_eq!(
            agy.modes(),
            [
                ("default", "Ask for everything"),
                ("accept-edits", "Accept edits"),
                ("auto", "Auto"),
                ("plan", "Plan first"),
            ]
        );
        assert_eq!(agy.default_mode(), "auto");
        assert_eq!(agy.after_plan(), ["default", "accept-edits", "auto"]);
        assert_eq!(agy.plan_default_mode(), "auto");
        assert_eq!(agy.cost_unit(), CostUnit::Tokens);
        assert_eq!(AgentBackend::parse("antigravity"), Some(agy));
    }

    /// A background job runs in the mode that asks, on its model with the
    /// thinking level, and its conversation is cleaned out of the history
    /// with `agy conversations clean`.
    #[tokio::test]
    async fn a_job_runs_and_cleans_its_conversation() {
        static SCHEMA: std::sync::LazyLock<Value> =
            std::sync::LazyLock::new(|| json!({"type": "object"}));
        let dir = tempfile::tempdir().unwrap();
        let chunk = json!({"update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": r#"{"ok": true}"#},
        }});
        let exe = acp::fake(
            dir.path(),
            json!({
                "log_acp_args": true,
                "session_id": "agy-job",
                "prompts": [{"steps": [chunk, {"end": "end_turn", "usage": {"totalTokens": 9e9}}]}],
            }),
        );
        let job = JobSpec {
            kind: JobKind::Scan,
            schema: &SCHEMA,
            input: "do it",
            tools: crate::agent::JobTools::ReadOnly,
            budget: Budget { usd: 1.0, acu: 1.0 },
            add_dir: None,
            clone: None,
            timeout: std::time::Duration::from_secs(20),
        };
        let out = acp::structured(&DIALECT, &exe, "gemini-4-hydrogen-low", &job, dir.path())
            .await
            .unwrap();
        assert_eq!(out, json!({"ok": true}));
        let log = acp::fake_log(dir.path());
        let sent = |method: &str| {
            log.iter()
                .find(|m| m["method"] == method)
                .map(|m| m["params"].clone())
                .unwrap_or_else(|| panic!("no {method} in {log:?}"))
        };
        assert_eq!(
            sent("session/set_model"),
            json!({"sessionId": "agy-job", "modelId": "gemini-4-hydrogen-low"})
        );
        assert_eq!(sent("session/set_mode")["modeId"], "default");
        // Background jobs don't pass --sandbox, so JobRun gates every command.
        let acp_args: Vec<_> = log
            .iter()
            .filter_map(|m| m.get("acp_args"))
            .cloned()
            .collect();
        assert_eq!(acp_args, [json!(["acp"])]);
        let commands: Vec<_> = log.iter().filter(|m| m["command"].is_array()).collect();
        assert_eq!(
            commands,
            [&json!({"command": ["conversations", "clean", "--yes", "agy-job"]})]
        );
    }

    /// An agy from before `acp` isn't offered, though its `models` works.
    #[tokio::test]
    async fn an_agy_without_acp_offers_no_models() {
        let dir = tempfile::tempdir().unwrap();
        let exe = acp::fake(
            dir.path(),
            json!({"version": "1.2.15", "models": [{"value": "m", "name": "M"}]}),
        );
        let error = list_models(&exe).await.unwrap_err().to_string();
        assert!(error.contains("agy 1.2.15 has no `acp`"), "{error}");
    }

    #[test]
    fn reads_the_version() {
        assert_eq!(parse_version("1.2.15\n"), Some((1, 2)));
        assert_eq!(parse_version("agy 1.5.23"), Some((1, 5)));
        assert_eq!(parse_version("dev"), None);
    }

    /// A listing that fails says what agy printed, e.g. that nobody is
    /// signed in.
    #[tokio::test]
    async fn a_failed_listing_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let exe = acp::fake(
            dir.path(),
            json!({"models_error": "Please sign in to view available models."}),
        );
        let error = list_models(&exe).await.unwrap_err().to_string();
        assert!(error.contains("Please sign in"), "{error}");
    }

    #[test]
    fn turn_args_enables_sandbox_and_adds_worktree_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        // A non-git directory gets only --sandbox.
        assert_eq!(DIALECT.turn_args(dir.path()), [OsString::from("--sandbox")]);

        // A normal git clone (`.git` is a directory) gets only --sandbox.
        let repo = dir.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "Test"]);
        std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "init"]);
        assert_eq!(DIALECT.turn_args(&repo), [OsString::from("--sandbox")]);

        // A linked worktree gets --sandbox plus --add-dir <repo>/.git.
        let wt = dir.path().join("wt");
        git(&["worktree", "add", "-b", "wt-branch", wt.to_str().unwrap()]);
        let common = repo.join(".git").canonicalize().unwrap();
        assert_eq!(
            DIALECT.turn_args(&wt),
            [
                OsString::from("--sandbox"),
                OsString::from("--add-dir"),
                common.into_os_string(),
            ]
        );
    }

    #[test]
    fn plan_mode_auto_allows_only_sandboxed_commands() {
        let plan = PermissionMode::plan();
        let omitted = json!({"CommandLine": "git status"});
        let sandboxed = json!({"CommandLine": "git status", "BypassSandbox": false});
        let unsandboxed = json!({"CommandLine": "curl https://example.com", "BypassSandbox": true});
        let bad_type = json!({"CommandLine": "ls", "BypassSandbox": "yes"});

        assert!(DIALECT.auto_allow_in_mode(&plan, "Bash", &[&omitted]));
        assert!(DIALECT.auto_allow_in_mode(&plan, "Bash", &[&sandboxed]));
        assert!(DIALECT.auto_allow_in_mode(&plan, "Bash", &[&omitted, &sandboxed]));

        // Unsandboxed, unexpected type, or missing input object all ask.
        assert!(!DIALECT.auto_allow_in_mode(&plan, "Bash", &[&unsandboxed]));
        assert!(!DIALECT.auto_allow_in_mode(&plan, "Bash", &[&sandboxed, &unsandboxed]));
        assert!(!DIALECT.auto_allow_in_mode(&plan, "Bash", &[&bad_type]));
        assert!(!DIALECT.auto_allow_in_mode(&plan, "Bash", &[]));
        assert!(!DIALECT.auto_allow_in_mode(&plan, "Bash", &[&Value::Null]));

        // Other tools and other modes always ask.
        assert!(!DIALECT.auto_allow_in_mode(&plan, "Edit", &[&omitted]));
        assert!(!DIALECT.auto_allow_in_mode(&plan, "Write", &[&omitted]));
        for mode in ["default", "accept-edits", "auto"] {
            assert!(!DIALECT.auto_allow_in_mode(
                &PermissionMode::from(mode),
                "Bash",
                &[&sandboxed],
            ));
        }

        // Devin never auto-allows via this hook.
        assert!(!crate::devin::DIALECT.auto_allow_in_mode(&plan, "Bash", &[&sandboxed]));
        assert!(crate::devin::DIALECT.turn_args(Path::new(".")).is_empty());
    }
}
