//! The Devin backend: `devin acp`, run through the ACP client in `acp`.
//! This is what Devin does in its own way: its tools' names, its plans,
//! its ACU costs and the `cognition.ai/*` extensions it reports them in.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use grenadine_core::api::{
    AgentBackend, AgentModelInfo, AgentSession, AgentStatus, ApprovalOption, PermissionMode,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::acp::{self, Dialect, ToolCall};
use crate::agent::{Backend, Budget, JobKind, JobSpec, ModelList, Turn, TurnSink};
use crate::rpc::{Notification, Rpc};
use crate::sync::State;

/// How Devin runs: its executable and the models of its background jobs.
pub struct DevinConfig {
    /// The `devin` executable.
    pub exe: PathBuf,
    /// The model summaries and cleanup scans run on.
    pub job_model: String,
    /// The model checks for stale cleanup items run on, and handoffs
    /// written from a session's transcript.
    pub prune_model: String,
}

/// The Devin backend: how it runs and what it offers.
pub struct Devin {
    config: DevinConfig,
    /// The models Devin offers.
    models: ModelList,
}

impl Devin {
    pub fn new(config: DevinConfig) -> Devin {
        Devin {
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

impl Backend for Devin {
    fn models(&self) -> BoxFuture<'_, Result<Vec<AgentModelInfo>>> {
        self.models
            .get("Devin", || acp::list_models(&DIALECT, &self.config.exe))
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

/// How Devin speaks ACP.
pub struct DevinDialect;

/// Devin's dialect.
pub static DIALECT: DevinDialect = DevinDialect;

impl Dialect for DevinDialect {
    fn backend(&self) -> AgentBackend {
        AgentBackend::Devin
    }

    fn name(&self) -> &'static str {
        "devin"
    }

    /// The session's own agent has the id "root".
    fn subagent<'a>(&self, meta: &'a Value) -> Option<&'a str> {
        extension(meta, "subagent_context")
            .and_then(|c| c.get("parentAgentId"))
            .and_then(Value::as_str)
            .filter(|p| *p != "root")
    }

    fn tool_name(&self, call: &ToolCall) -> String {
        let inference = extension(&call.meta, "inferenceToolName")
            .and_then(Value::as_str)
            .unwrap_or_default();
        tool_name(inference).to_owned()
    }

    fn tool_input(&self, name: &str, raw_input: &Value, meta: &Value) -> Value {
        if name == "ExitPlanMode" {
            plan_input(raw_input, meta)
        } else {
            raw_input.clone()
        }
    }

    fn spent(&self, usage_meta: &Value) -> Option<f64> {
        extension(usage_meta, "totalAcuCost").and_then(Value::as_f64)
    }

    /// Devin sends `_cognition.ai/agent_stopped` when a turn's agent
    /// stops; only the root's counts the whole turn.
    fn turn_cost(&self, n: &Notification) -> Option<f64> {
        if n.method != "_cognition.ai/agent_stopped" {
            return None;
        }
        let stopped = AgentStopped::deserialize(&n.params).unwrap_or_default();
        if self.subagent(&stopped.meta).is_some() {
            return None;
        }
        stopped.stats.acu_cost
    }

    fn permission_rule<'a>(&self, meta: &'a Value) -> Option<&'a str> {
        extension(meta, "permissionRule").and_then(Value::as_str)
    }

    fn editable_command(&self, meta: &Value) -> Option<String> {
        extension(meta, "editableCommand").map(|c| c.as_str().unwrap_or_default().to_owned())
    }

    /// Devin's exit_plan_mode options are plan_accept_edits, plan_bypass
    /// and the rejects — there is no plan_smart — so smart answers
    /// plan_accept_edits, which is never more permissive than smart, and a
    /// session/set_mode to smart follows.
    fn plan_option(
        &self,
        mode: &PermissionMode,
        options: &[ApprovalOption],
    ) -> Option<(String, Option<PermissionMode>)> {
        let want = format!("plan_{}", mode.as_str().replace('-', "_"));
        if options.iter().any(|o| o.id == want) {
            return Some((want, None));
        }
        if mode.as_str() == "smart" && options.iter().any(|o| o.id == "plan_accept_edits") {
            return Some((
                "plan_accept_edits".into(),
                Some(PermissionMode::from("smart")),
            ));
        }
        None
    }

    fn elicitation_tool_call<'a>(&self, meta: &'a Value) -> Option<&'a str> {
        extension(meta, "toolCallId").and_then(Value::as_str)
    }

    /// The schema's questions are keyed q0, q1, ...; their text is each
    /// property's description, which the answers are keyed by. An array
    /// property — a multi-select question — gets the answers as a JSON
    /// array, the rest as a joined string.
    fn elicitation_content(
        &self,
        schema: &Value,
        answers: &BTreeMap<String, Vec<String>>,
    ) -> Option<serde_json::Map<String, Value>> {
        let schema = ElicitationSchema::deserialize(schema).unwrap_or_default();
        let content = schema
            .properties
            .iter()
            .filter_map(|(qid, prop)| {
                let a = answers.get(prop.description.as_deref()?)?;
                let value = match prop.kind.as_deref() {
                    Some("array") => json!(a),
                    _ => json!(a.join(", ")),
                };
                Some((qid.clone(), value))
            })
            .collect();
        Some(content)
    }

    /// The model is the session's `model` config option.
    fn current_model(&self, result: &Value) -> Option<String> {
        acp::config_model(result)
    }

    fn set_model(&self, session: &str, model: &str) -> (&'static str, Value) {
        (
            "session/set_config_option",
            json!({"sessionId": session, "configId": "model", "value": model}),
        )
    }

    fn model_set(&self, result: &Value, _requested: &str) -> Option<String> {
        acp::config_model(result)
    }

    /// Devin deletes a session on request. A hung delete doesn't keep
    /// whoever waits for it.
    fn forget<'a>(
        &'a self,
        rpc: &'a mut Rpc,
        _exe: &'a Path,
        session: &'a str,
    ) -> BoxFuture<'a, ()> {
        async move {
            let delete = rpc.call("session/delete", json!({"sessionId": session}));
            let _ = tokio::time::timeout(acp::FORGET_TIMEOUT, delete).await;
        }
        .boxed()
    }

    /// Ask mode answers questions without code changes.
    fn job_mode(&self) -> &'static str {
        "ask"
    }

    fn job_budget(&self, budget: &Budget) -> (f64, &'static str) {
        (budget.acu, "ACU")
    }
}

/// The `cognition.ai/<key>` extension in a `_meta`.
fn extension<'a>(meta: &'a Value, key: &str) -> Option<&'a Value> {
    meta.get(format!("cognition.ai/{key}"))
}

/// The params of `_cognition.ai/agent_stopped`.
#[derive(Debug, Default, Deserialize)]
struct AgentStopped {
    #[serde(default)]
    stats: StopStats,
    /// Says which subagent stopped, if it wasn't the root.
    #[serde(rename = "_meta", default)]
    meta: Value,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StopStats {
    /// What the turn cost, in ACU, subagents included.
    #[serde(default)]
    acu_cost: Option<f64>,
}

/// The form of an `elicitation/create` request: its properties are the
/// questions, with each question's text as its description.
#[derive(Debug, Default, Deserialize)]
struct ElicitationSchema {
    #[serde(default)]
    properties: BTreeMap<String, ElicitationProperty>,
}

#[derive(Debug, Deserialize)]
struct ElicitationProperty {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

/// The transcript names Devin's tool calls come under.
fn tool_name(inference: &str) -> &str {
    match inference {
        "exec" => "Bash",
        "read" => "Read",
        "edit" => "Edit",
        "write" => "Write",
        "ask_user_question" => "AskUserQuestion",
        "exit_plan_mode" => "ExitPlanMode",
        "grep" => "Grep",
        "glob" => "Glob",
        other => other,
    }
}

/// The plan an `exit_plan_mode` call carries: the plan file's contents
/// without its front matter, or else the `plan` in its input.
fn plan_input(raw_input: &Value, meta: &Value) -> Value {
    let mut input = raw_input.clone();
    let body = extension(meta, "planFilePath")
        .and_then(Value::as_str)
        .and_then(|p| std::fs::read_to_string(p).ok());
    if let (Some(body), Some(fields)) = (body, input.as_object_mut()) {
        fields.insert("plan".into(), strip_front_matter(&body).into());
    }
    input
}

/// The markdown after a plan file's `---`-framed front matter.
fn strip_front_matter(text: &str) -> &str {
    let text = text.trim_start();
    let Some(rest) = text.strip_prefix("---") else {
        return text;
    };
    match rest.find("\n---") {
        Some(end) => rest[end + 4..].trim_start(),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Devin's modes and cost unit.
    #[test]
    fn devin_modes() {
        let devin = AgentBackend::Devin;
        assert_eq!(
            devin.modes(),
            [
                ("accept-edits", "Code"),
                ("smart", "Smart"),
                ("ask", "Ask"),
                ("plan", "Plan first"),
                ("bypass", "Bypass permissions"),
            ]
        );
        assert_eq!(devin.default_mode(), "accept-edits");
        assert_eq!(devin.after_plan(), ["accept-edits", "smart", "bypass"]);
        assert_eq!(devin.plan_default_mode(), "smart");
        assert_eq!(devin.cost_unit(), grenadine_core::api::CostUnit::Acu);
    }

    /// An array property takes its answers as a JSON array, anything
    /// else as a joined string.
    #[test]
    fn builds_the_elicitations_content() {
        let schema = json!({
            "properties": {
                "q0": {
                    "title": "Drinks",
                    "description": "Which drinks?",
                    "type": "array",
                    "minItems": 1,
                    "items": {"anyOf": [{"const": "Tea"}, {"const": "Coffee"}]},
                },
                "q1": {
                    "title": "Drink",
                    "description": "Tea or coffee?",
                    "oneOf": [{"const": "Tea"}, {"const": "Coffee"}],
                },
            },
        });
        let answers = BTreeMap::from([
            (
                "Which drinks?".to_owned(),
                vec!["Tea".to_owned(), "Coffee".to_owned()],
            ),
            ("Tea or coffee?".to_owned(), vec!["Tea".to_owned()]),
        ]);
        assert_eq!(
            DIALECT.elicitation_content(&schema, &answers),
            Some(serde_json::Map::from_iter([
                ("q0".to_owned(), json!(["Tea", "Coffee"])),
                ("q1".to_owned(), json!("Tea")),
            ]))
        );
    }
}
