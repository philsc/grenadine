//! Claude Code sessions: a sidebar listing them by repository, a form that
//! starts one, and a session's page with its live transcript, permission
//! requests and a box for follow-up prompts.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use grenadine_core::api::{
    AgentBackend, AgentBackendInfo, AgentEvent, AgentEventKind, AgentModelInfo, AgentPr, AgentPrs,
    AgentSession, AgentStatus, AnswerHandoff, Approval, ApprovalKind, ApprovalOption, Attachment,
    CiStatus, CleanupState, CostUnit, FollowUps, GENERAL, Landed, NewAgent, NewCleanupSession,
    PatchHunk, PermissionMode, PrKey, RepoSettings, SessionKind, TaskStatus, WorktreeFile, WrapUp,
    WrapUpTarget, WriteHandoff, leading_command, with_skill,
};
use grenadine_core::edit::{self, Fragment};
use leptos::prelude::*;
use leptos::task::spawn_local;
use serde::Deserialize;
use wasm_bindgen::prelude::*;

use crate::composer::draft_signal;
use crate::dictation::{Dictation, DictationLine, RecordButton};
use crate::diffview::{EditDiff, WorktreeDiff};
use crate::drafts::{self, Draft, Drafts};
use crate::files::{self, FileChips, Files};
use crate::global_settings::GlobalSettings;
use crate::image_drafts;
use crate::images::{self, AttachButton, Attached, Attachments};
use crate::inboxes::{load_flag, save_flag, storage};
use crate::markdown::SessionRef;
use crate::settings::{Settings, SettingsButton};
use crate::sidebar::{CHANGES_SIDEBAR, SidePanel, Sidebar};
use crate::slash::{self, SlashList, Suggest};
use crate::tool_summaries::{self, ToolSummaries};
use crate::{GithubLink, Route, Updates, api, github_url, hash_for, highlight, markdown};

fn agent_hash(id: &str) -> String {
    format!("#/agents/{id}")
}

/// The page of the session `id`, which is `kind`.
pub fn session_hash(id: &str, kind: SessionKind) -> String {
    match kind {
        SessionKind::Interactive => agent_hash(id),
        SessionKind::AutoReview => crate::auto_reviews::hash(id),
    }
}

pub fn go(hash: &str) {
    crate::navigate::push(hash);
}

pub fn status_label(s: AgentStatus) -> &'static str {
    match s {
        AgentStatus::Creating => "creating worktree",
        AgentStatus::Idle => "idle",
        AgentStatus::Running => "working…",
        AgentStatus::AwaitingApproval => "needs approval",
        AgentStatus::Background => "waiting on background task",
        AgentStatus::Interrupted => "interrupted",
        AgentStatus::Failed => "failed",
    }
}

pub fn status_class(s: AgentStatus) -> &'static str {
    match s {
        AgentStatus::Creating => "agent-status running",
        AgentStatus::Idle => "agent-status",
        AgentStatus::Running => "agent-status running",
        AgentStatus::AwaitingApproval => "agent-status attention",
        AgentStatus::Background => "agent-status waiting",
        AgentStatus::Interrupted => "agent-status",
        AgentStatus::Failed => "agent-status failed",
    }
}

/// Whether the session waits for the user's answer to what its agent
/// last wrote: it's idle, and the message asks for something or couldn't
/// be checked for it.
pub fn needs_input(s: &AgentSession) -> bool {
    s.status == AgentStatus::Idle && s.needs_input
}

/// What the session's status reads as: `status_label`, except for an idle
/// session that needs input.
pub fn session_status_label(s: &AgentSession) -> &'static str {
    status_label_with(s.status, s.needs_input)
}

/// The class of the session's status, as `session_status_label` words it.
pub fn session_status_class(s: &AgentSession) -> &'static str {
    status_class_with(s.status, s.needs_input)
}

/// `session_status_label` of a session with `status` and `needs_input`.
pub fn status_label_with(status: AgentStatus, needs_input: bool) -> &'static str {
    if status == AgentStatus::Idle && needs_input {
        "needs input"
    } else {
        status_label(status)
    }
}

/// `session_status_class` of a session with `status` and `needs_input`.
pub fn status_class_with(status: AgentStatus, needs_input: bool) -> &'static str {
    if status == AgentStatus::Idle && needs_input {
        "agent-status attention"
    } else {
        status_class(status)
    }
}

/// `amount` in `unit`, as the page shows it.
pub fn cost(amount: f64, unit: CostUnit) -> String {
    match unit {
        CostUnit::Usd => format!("${amount:.2}"),
        CostUnit::Acu => format!("{amount:.3} ACU"),
        // The cut-offs are of the rounded amounts, so 999.6 shows as 1.0k
        // rather than 1000.
        CostUnit::Tokens if amount < 999.5 => format!("{amount:.0} tokens"),
        CostUnit::Tokens if amount < 999_950.0 => format!("{:.1}k tokens", amount / 1e3),
        CostUnit::Tokens => format!("{:.1}M tokens", amount / 1e6),
    }
}

/// The backends the server offers, loaded once for the page; a model
/// picker loads them again when they came without models.
pub(crate) fn backends() -> LocalResource<api::Result<Vec<AgentBackendInfo>>> {
    expect_context()
}

/// The sessions, refetched when they change.
pub(crate) fn sessions() -> LocalResource<api::Result<Vec<AgentSession>>> {
    expect_context()
}

/// Lists `session`, which was just started, without waiting for the list
/// to be refetched; until it's listed, it counts as deleted.
fn list_started(
    sessions: LocalResource<api::Result<Vec<AgentSession>>>,
    updates: Updates,
    session: &AgentSession,
) {
    let listed = sessions
        .with_untracked(|l| matches!(l, Some(Ok(l)) if l.iter().any(|s| s.id == session.id)));
    if listed {
        return;
    }
    // The newest session comes first. This drops the answer of a refetch
    // on its way, which may predate the session, so ask for another.
    sessions.update(|l| {
        if let Some(Ok(l)) = l {
            l.insert(0, session.clone());
        }
    });
    updates.agents.update(|n| *n += 1);
}

/// The sessions that text in the transcript of session `own` may refer to.
/// Doesn't change with what only the sessions' pages show, like a status.
fn session_refs(own: String) -> Memo<Vec<SessionRef>> {
    let sessions = sessions();
    Memo::new(move |prev: Option<&Vec<SessionRef>>| match sessions.get() {
        Some(Ok(list)) => list
            .into_iter()
            .map(|s| SessionRef {
                hash: session_hash(&s.id, s.kind),
                own: s.id == own,
                title: session_name(&s),
                id: s.id,
            })
            .collect(),
        _ => prev.cloned().unwrap_or_default(),
    })
}

/// The ones of `known` that `text` may refer to, so that only text that
/// does is rendered again when they change.
fn refs_in(text: &str, known: Memo<Vec<SessionRef>>) -> Memo<Vec<SessionRef>> {
    let text = text.to_owned();
    Memo::new(move |_| known.with(|k| k.iter().filter(|s| s.may_be_in(&text)).cloned().collect()))
}

/// Markdown of a transcript as HTML, with the sessions it refers to linked.
fn linked_markdown(
    text: &str,
    repo: &str,
    known: Memo<Vec<SessionRef>>,
) -> impl Fn() -> String + Clone + Send + Sync + 'static + use<> {
    let refs = refs_in(text, known);
    let (text, repo) = (text.to_owned(), repo.to_owned());
    move || refs.with(|r| markdown::to_html_with_sessions(&text, &repo, r))
}

/// Like `linked_markdown`, with the words of `quotes` marked.
fn quoted_markdown(
    text: &str,
    repo: &str,
    known: Memo<Vec<SessionRef>>,
    quotes: Memo<Vec<String>>,
) -> impl Fn() -> String + Clone + Send + Sync + 'static + use<> {
    let refs = refs_in(text, known);
    let (text, repo) = (text.to_owned(), repo.to_owned());
    move || refs.with(|r| quotes.with(|q| markdown::to_html_with_quotes(&text, &repo, r, q)))
}

/// Plain text of a transcript as HTML, with the sessions it refers to
/// linked.
fn linked_text(
    text: &str,
    known: Memo<Vec<SessionRef>>,
) -> impl Fn() -> String + Clone + Send + Sync + 'static + use<> {
    let refs = refs_in(text, known);
    let text = text.to_owned();
    move || refs.with(|r| markdown::text_to_html(&text, r))
}

/// The models `backend` offers: `None` until the backends are in, an
/// empty list when they can't be.
pub(crate) fn listed_models(backend: Signal<AgentBackend>) -> Memo<Option<Vec<AgentModelInfo>>> {
    Memo::new(move |_| {
        let backend = backend.get();
        backends().get().map(|r| {
            r.unwrap_or_default()
                .into_iter()
                .find(|i| i.backend == backend)
                .map(|i| i.models)
                .unwrap_or_default()
        })
    })
}

/// A token count in a few characters, e.g. `950`, `41.5k` or `1M`.
fn format_tokens(n: u64) -> String {
    let short = |v: f64| {
        let s = format!("{v:.1}");
        s.strip_suffix(".0").map(str::to_owned).unwrap_or(s)
    };
    let k = n as f64 / 1_000.0;
    if n < 1_000 {
        n.to_string()
    } else if k < 999.95 {
        format!("{}k", short(k))
    } else {
        format!("{}M", short(k / 1_000.0))
    }
}

/// The colour of the context meter at `percent` full.
fn usage_level(percent: f64) -> &'static str {
    if percent < 25.0 {
        "green"
    } else if percent < 50.0 {
        "yellow"
    } else if percent <= 75.0 {
        "orange"
    } else {
        "red"
    }
}

/// Where a session's work went, in a few words.
fn landed_label(landed: &Landed) -> String {
    match landed {
        Landed::Checkout { sha } => format!("merged {}", &sha[..sha.len().min(8)]),
        Landed::PullRequest { number, .. } => format!("PR #{number}"),
        Landed::Stack { prs } => match (prs.first(), prs.last()) {
            (Some(bottom), Some(top)) => format!("PRs #{}–#{}", bottom.number, top.number),
            _ => "no PRs".into(),
        },
    }
}

/// `landed_label`, linking to the PR, or the top PR of a stack.
#[component]
fn LandedBadge(landed: Landed, repo: String) -> impl IntoView {
    let label = landed_label(&landed);
    match landed.prs().pop() {
        None => view! { <span class="agent-landed">{label}</span> }.into_any(),
        Some(top) => {
            // A session in no repository has no in-app page for its PR.
            let hash = (repo != GENERAL).then(|| {
                hash_for(&PrKey {
                    repo,
                    number: top.number,
                })
            });
            match hash {
                Some(hash) => view! {
                    <a class="agent-landed" href=hash>{label}</a>
                    <GithubLink url=top.url.clone() />
                }
                .into_any(),
                None => view! {
                    <a class="agent-landed" href=top.url target="_blank" rel="noopener noreferrer">
                        {label}
                    </a>
                }
                .into_any(),
            }
        }
    }
}

/// What a repository picker or the sidebar calls `repo`.
fn repo_label(repo: &str) -> &str {
    if repo == GENERAL { "General" } else { repo }
}

/// The configured repositories, then `GENERAL` for a session in none.
fn with_general(mut repos: Vec<String>) -> Vec<String> {
    repos.push(GENERAL.to_owned());
    repos
}

/// Asks before deleting `session`, then deletes it and calls `deleted`, or
/// `failed` with what went wrong.
pub fn delete_session(
    session: &AgentSession,
    deleted: impl FnOnce() + 'static,
    failed: impl FnOnce(String) + 'static,
) {
    let message = if session.repo == GENERAL {
        "Delete this session? Its directory is deleted too, with everything in it."
    } else {
        "Delete this session? Its worktree and branch are deleted too, with any changes that weren't pushed."
    };
    let confirmed = window().confirm_with_message(message).unwrap_or(false);
    let id = session.id.clone();
    if !confirmed {
        return;
    }
    spawn_local(async move {
        match api::delete_agent(&id).await {
            Ok(()) => {
                if let Some(s) = storage() {
                    let _ = s.remove_item(&draft_key(&id));
                    let _ = s.remove_item(&mode_key(&id));
                    let _ = s.remove_item(&mode_change_key(&id));
                    let _ = s.remove_item(&session_model_key(&id));
                }
                forget_unsent(&id);
                forget_sent(&id);
                forget_question_drafts(&id);
                crate::terminal::forget(&id);
                image_drafts::forget(&image_drafts::agent_key(&id));
                files::forget(&image_drafts::agent_key(&id));
                deleted()
            }
            Err(e) => failed(e),
        }
    });
}

#[component]
fn TrashIcon() -> impl IntoView {
    view! {
        <svg
            class="trash"
            viewBox="0 0 16 16"
            width="14"
            height="14"
            fill="none"
            stroke="currentColor"
            stroke-width="1.4"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
        >
            <path d="M2.5 4h11M6 4V2.5h4V4M3.8 4l.7 9.5h7l.7-9.5M6.6 6.5v4.5M9.4 6.5v4.5" />
        </svg>
    }
}

#[component]
fn PencilIcon() -> impl IntoView {
    view! {
        <svg
            viewBox="0 0 16 16"
            width="10"
            height="10"
            fill="none"
            stroke="currentColor"
            stroke-width="1.4"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
        >
            <path d="M10.5 2.5l3 3-8 8h-3v-3zM8.5 4.5l3 3" />
        </svg>
    }
}

#[component]
fn PrIcon() -> impl IntoView {
    view! {
        <svg
            viewBox="0 0 16 16"
            width="12"
            height="12"
            fill="none"
            stroke="currentColor"
            stroke-width="1.4"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
        >
            <circle cx="4" cy="3.5" r="1.5" />
            <circle cx="4" cy="12.5" r="1.5" />
            <circle cx="12" cy="12.5" r="1.5" />
            <path d="M4 5v6M12 11V6.5a2 2 0 0 0-2-2H7.5M9 3 7.5 4.5 9 6" />
        </svg>
    }
}

/// How many of the PRs a session opened are merged, e.g. "1/2". It turns
/// purple once they all are, when the session is likely done, and red
/// while any open one conflicts with its base or has failing checks,
/// when it needs attention.
#[component]
fn PrCount(prs: AgentPrs) -> impl IntoView {
    let AgentPrs {
        merged,
        total,
        conflicting,
        failing,
    } = prs;
    let done = total > 0 && merged == total;
    let conflict = conflicting + failing > 0;
    let noun = if total == 1 { "PR" } else { "PRs" };
    let mut title = format!("{merged} of {total} {noun} merged");
    if conflicting > 0 {
        title.push_str(&format!(", {conflicting} with conflicts"));
    }
    if failing > 0 {
        title.push_str(&format!(", {failing} with failing checks"));
    }
    view! {
        <span class="agent-prs" class:done=done class:conflict=conflict title=title>
            <PrIcon />
            {format!("{merged}/{total}")}
        </span>
    }
}

#[component]
fn FileDiffIcon() -> impl IntoView {
    view! {
        <svg
            viewBox="0 0 16 16"
            width="12"
            height="12"
            fill="none"
            stroke="currentColor"
            stroke-width="1.4"
            stroke-linecap="round"
            stroke-linejoin="round"
            aria-hidden="true"
        >
            <path d="M9.5 1.5H4a1 1 0 0 0-1 1v11a1 1 0 0 0 1 1h8a1 1 0 0 0 1-1V5z" />
            <path d="M9.5 1.5V5H13M8 6.5v4M6 8.5h4M6 12.5h4" />
        </svg>
    }
}

/// How many files in the session's worktree have unstaged changes, i.e.
/// work it hasn't committed yet.
#[component]
fn UnstagedCount(count: u32) -> impl IntoView {
    let noun = if count == 1 { "file" } else { "files" };
    view! {
        <span class="agent-unstaged" title=format!("{count} {noun} with unstaged changes")>
            <FileDiffIcon />
            {count}
        </span>
    }
}

/// The session's status, as `session_status_label` words it.
#[component]
fn StatusBadge<'a>(session: &'a AgentSession) -> impl IntoView + use<> {
    view! { <span class=session_status_class(session)>{session_status_label(session)}</span> }
}

/// Turns a session that needs input back to idle, for when the user is
/// done with what its agent last asked.
#[component]
fn MarkDone(
    /// The session's id.
    id: String,
) -> impl IntoView {
    let error = RwSignal::new(None::<String>);
    let clear = move |_| {
        let id = id.clone();
        error.set(None);
        spawn_local(async move {
            if let Err(e) = api::clear_needs_input(&id).await {
                error.set(Some(e));
            }
        });
    };
    view! {
        " "
        <button
            class="link"
            title="The agent's last message needs nothing from you: show the session as idle"
            on:click=clear
        >
            "Mark as done"
        </button>
        {move || error.get().map(|e| view! { " " <span class="error">{e}</span> })}
    }
}

/// A repository's section in the sidebar: the ids of the drafts in it,
/// then its sessions.
#[derive(Clone, PartialEq)]
struct RepoGroup {
    repo: String,
    drafts: Vec<String>,
    sessions: Vec<AgentSession>,
}

/// The group for `repo`, added at the end if there's none yet.
fn group<'a>(groups: &'a mut Vec<RepoGroup>, repo: &str) -> &'a mut RepoGroup {
    let i = match groups.iter().position(|g| g.repo == repo) {
        Some(i) => i,
        None => {
            groups.push(RepoGroup {
                repo: repo.to_owned(),
                drafts: Vec::new(),
                sessions: Vec::new(),
            });
            groups.len() - 1
        }
    };
    &mut groups[i]
}

/// The sessions, and the drafts given as `(repo, id)`, grouped by
/// repository: every one of `repos` in order, even without either, then any
/// other repository a session or draft is in.
fn by_repo(
    repos: Vec<String>,
    sessions: Vec<AgentSession>,
    drafts: Vec<(String, String)>,
) -> Vec<RepoGroup> {
    let mut groups = Vec::new();
    for r in repos {
        group(&mut groups, &r);
    }
    for s in sessions {
        group(&mut groups, &s.repo.clone()).sessions.push(s);
    }
    for (repo, id) in drafts {
        group(&mut groups, &repo).drafts.push(id);
    }
    groups
}

/// The sessions down the left of the agents' pages, a section per
/// repository.
#[component]
pub fn Sidebar(
    /// The page shown, to highlight its session.
    route: Signal<Route>,
) -> impl IntoView {
    let repos = LocalResource::new(api::repos);
    let all = sessions();
    // Reviews have a tab of their own.
    let sessions = Memo::new(move |_| {
        all.get().map(|r| {
            r.map(|list| {
                list.into_iter()
                    .filter(|s| s.kind == SessionKind::Interactive)
                    .collect::<Vec<_>>()
            })
        })
    });
    let drafts = expect_context::<Drafts>();
    // Only changes when a draft is added, removed or moved, so typing in
    // one doesn't redraw the sidebar.
    let listed = Memo::new(move |_| {
        route.with(|r| {
            let open = match r {
                Route::Draft(id) => Some(id.as_str()),
                _ => None,
            };
            drafts.listed(open)
        })
    });
    let loaded = Memo::new(move |_| match (repos.get(), sessions.get()) {
        (Some(Err(e)), _) | (_, Some(Err(e))) => Some(Err(e)),
        (Some(Ok(repos)), Some(Ok(sessions))) => {
            Some(Ok(by_repo(with_general(repos), sessions, listed.get())))
        }
        _ => None,
    });
    // Whether the sections show. They stay while only what's in them
    // changes, so that a click or the focus in one isn't lost.
    let state = Memo::new(move |_| {
        loaded.with(|l| {
            l.as_ref()
                .map(|r| r.as_ref().map(|_| ()).map_err(String::clone))
        })
    });
    let groups = Memo::new(move |_| {
        loaded.with(|l| match l {
            Some(Ok(groups)) => groups.clone(),
            _ => Vec::new(),
        })
    });
    let names =
        Memo::new(move |_| groups.with(|g| g.iter().map(|g| g.repo.clone()).collect::<Vec<_>>()));
    // Deleting from the sidebar failed.
    let error = RwSignal::new(None::<String>);
    // The repository whose settings are open.
    let settings = RwSignal::new(None::<String>);
    // A draft whose session started while the page was away, e.g. a
    // reload or a closed tab mid-request, becomes the session's entry.
    Effect::new(move |_| {
        let Some(Ok(list)) = sessions.get() else {
            return;
        };
        for s in &list {
            let open = route
                .with_untracked(|r| matches!(r, Route::Draft(x) if Some(x) == s.draft.as_ref()));
            if adopt_draft(drafts, s) && open {
                go(&agent_hash(&s.id));
            }
        }
    });

    view! {
        <aside class="agent-sidebar">
            <a class="agent-new" href="#/agents">"+ New session"</a>
            {move || error.get().map(|e| view! { <p class="error pad">{e}</p> })}
            {move || match state.get() {
                None => view! { <p class="muted pad">"Loading…"</p> }.into_any(),
                Some(Err(e)) => view! { <p class="error pad">{e}</p> }.into_any(),
                Some(Ok(())) => view! {
                    <For
                        each=move || names.get()
                        key=|r| r.clone()
                        let:repo
                    >
                        <RepoSessions repo groups route error settings />
                    </For>
                }.into_any(),
            }}
            <CleanupSection route=route />
            <Settings open=settings />
        </aside>
    }
}

/// The cleanup items and the running scans, refetched when they change.
fn cleanup_resource() -> LocalResource<api::Result<CleanupState>> {
    let updates = expect_context::<Updates>();
    LocalResource::new(move || {
        updates.cleanup.track();
        api::cleanup()
    })
}

/// "1 session", "2 items", ….
fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// The sidebar's last section, always there: what deleted sessions left
/// behind, linking to the page that lists it.
#[component]
fn CleanupSection(route: Signal<Route>) -> impl IntoView {
    let cleanup = cleanup_resource();
    let summary = move || match cleanup.get() {
        Some(Ok(c)) => {
            let title = match c.items.len() {
                0 => "Nothing to clean up".to_owned(),
                n => format!("{} to clean up", count(n, "item")),
            };
            let meta = match c.scanning.len() {
                0 => "Left behind by deleted sessions".to_owned(),
                n => format!("Scanning {}…", count(n, "deleted session")),
            };
            (title, meta)
        }
        Some(Err(e)) => ("Cleanup".to_owned(), e),
        None => ("Cleanup".to_owned(), "Loading…".to_owned()),
    };
    view! {
        <section class="agent-repo agent-cleanup">
            <h2 class="agent-repo-name">"Cleanup"</h2>
            <ul class="agent-list">
                <li>
                    <a
                        class="agent-item"
                        class:selected=move || route.with(|r| *r == Route::Cleanup)
                        href="#/agents/cleanup"
                    >
                        <span class="agent-title">{move || summary().0}</span>
                        <span class="agent-meta muted">{move || summary().1}</span>
                    </a>
                </li>
            </ul>
        </section>
    }
}

/// A muted time under a transcript message, when the event has one,
/// worded as the Timestamps setting says.
fn turn_time(at: Option<i64>) -> Option<impl IntoView> {
    at.map(|ms| view! { <crate::timestamps::Stamp secs=ms.div_euclid(1000) class="turn-time" /> })
}

/// The last line of a question's or a plan's card: when the agent asked,
/// and when and how that ended. `outcome` words the ending; it is `None`
/// when its time shouldn't show.
#[component]
fn AskTimes(
    /// When the agent asked, in Unix milliseconds.
    asked: Option<i64>,
    /// When it ended, in Unix milliseconds.
    #[prop(into)]
    ended: Signal<Option<i64>>,
    #[prop(into)] outcome: Signal<Option<&'static str>>,
) -> impl IntoView {
    move || {
        let end = outcome.get().zip(ended.get());
        (asked.is_some() || end.is_some()).then(|| {
            view! {
                <p class="ask-times">
                    {asked.map(|at| view! { "Asked " {turn_time(Some(at))} })}
                    {(asked.is_some() && end.is_some()).then_some(" · ")}
                    {end.map(|(outcome, at)| view! { {outcome} " " {turn_time(Some(at))} })}
                </p>
            }
        })
    }
}

/// A day, as the browser writes dates.
fn date(unix_seconds: i64) -> String {
    js_sys::Date::new(&JsValue::from_f64(unix_seconds as f64 * 1000.0))
        .to_locale_date_string("default", &JsValue::UNDEFINED)
        .into()
}

/// What deleted sessions left behind. Items can be deleted one by one, or
/// picked and handed off to a new session that plans how to clean them up.
#[component]
pub fn CleanupView() -> impl IntoView {
    let updates = expect_context::<Updates>();
    let listed = sessions();
    let cleanup = cleanup_resource();
    let repos = LocalResource::new(api::repos);
    let picked = RwSignal::new(Vec::<i64>::new());
    // What items describe is outside any worktree, so the session needs
    // none unless a repository is picked.
    let repo = RwSignal::new(GENERAL.to_owned());
    let model = model_signal(Signal::stored(AgentBackend::Claude));
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);

    let items = move || match cleanup.get() {
        Some(Ok(c)) => c.items,
        _ => Vec::new(),
    };
    let all = move || {
        let items = items();
        !items.is_empty() && picked.with(|p| items.iter().all(|i| p.contains(&i.id)))
    };
    // Items that are gone can't stay picked.
    Effect::new(move |_| {
        if let Some(Ok(c)) = cleanup.get() {
            picked.update(|p| p.retain(|id| c.items.iter().any(|i| i.id == *id)));
        }
    });

    let delete = move |id: i64| {
        error.set(None);
        spawn_local(async move {
            if let Err(e) = api::delete_cleanup_item(id).await {
                error.set(Some(e));
            }
        });
    };
    let hand_off = move |_| {
        let ids = picked.get_untracked();
        if busy.get_untracked() || ids.is_empty() {
            return;
        }
        let picked = model.get_untracked();
        let req = NewCleanupSession {
            ids,
            repo: repo.get_untracked(),
            backend: AgentBackend::Claude,
            model: model_arg(model),
        };
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            match api::create_cleanup_session(&req).await {
                Ok(session) => {
                    // The server starts it out planning, with the model
                    // picked here.
                    if let Some(s) = storage() {
                        let _ = s.set_item(&mode_key(&session.id), PermissionMode::plan().as_str());
                        let _ = s.set_item(&session_model_key(&session.id), &picked);
                    }
                    list_started(listed, updates, &session);
                    go(&agent_hash(&session.id));
                }
                Err(e) => error.set(Some(e)),
            }
            busy.set(false);
        });
    };

    view! {
        <div class="agents cleanup">
            <h2>"Cleanup"</h2>
            <p class="hint muted">"When a session is deleted, Claude Haiku reads its transcript for what it left behind outside its worktree, like containers, files elsewhere or pushed branches. Deleting an item here only forgets it. To get rid of what items describe, pick them and start a session that plans how to clean them up."</p>
            {move || cleanup.get().map(|c| match c {
                Err(e) => view! { <p class="error">{e}</p> }.into_any(),
                Ok(c) => view! {
                    {c.scanning.into_iter().map(|title| view! {
                        <p class="cleanup-scanning muted">{format!("Scanning \u{201c}{title}\u{201d}…")}</p>
                    }).collect_view()}
                    {c.items.is_empty().then(|| view! { <p class="muted">"Nothing to clean up."</p> })}
                }.into_any(),
            })}
            {move || (!items().is_empty()).then(|| view! {
                <label class="cleanup-pick cleanup-all">
                    <input
                        type="checkbox"
                        prop:checked=all
                        prop:indeterminate=move || !all() && picked.with(|p| !p.is_empty())
                        on:change=move |ev| {
                            if event_target_checked(&ev) {
                                picked.set(items().iter().map(|i| i.id).collect());
                            } else {
                                picked.set(Vec::new());
                            }
                        }
                    />
                    "Select all"
                </label>
            })}
            <ul class="cleanup-items">
                <For each=items key=|i| (i.id, i.handed_off_to.clone()) let:item>
                    {
                        let id = item.id;
                        let checked = move || picked.with(|p| p.contains(&id));
                        let toggle = move |ev| {
                            let on = event_target_checked(&ev);
                            picked.update(|p| {
                                p.retain(|i| *i != id);
                                if on {
                                    p.push(id);
                                }
                            });
                        };
                        let meta = format!(
                            "From \u{201c}{}\u{201d} in {} · {}",
                            item.session_title,
                            item.repo,
                            date(item.created_at)
                        );
                        view! {
                            <li class="cleanup-item">
                                <div class="cleanup-head">
                                    <label class="cleanup-pick">
                                        <input type="checkbox" prop:checked=checked on:change=toggle />
                                        <span class="cleanup-title">{item.title.clone()}</span>
                                    </label>
                                    <button
                                        class="link danger"
                                        title="Forget this item; what it describes stays"
                                        on:click=move |_| delete(id)
                                    >"Delete"</button>
                                </div>
                                <p class="cleanup-meta muted">
                                    {meta}
                                    {item.handed_off_to.clone().map(|s| view! {
                                        " · " <a href=agent_hash(&s)>"handed off"</a>
                                    })}
                                </p>
                                <div
                                    class="cleanup-detail markdown"
                                    inner_html=markdown::to_html(&item.detail, &item.repo)
                                ></div>
                            </li>
                        }
                    }
                </For>
            </ul>
            {move || error.get().map(|e| view! { <p class="error">{e}</p> })}
            <div class="cleanup-hand-off">
                <label>"Repository"
                    <select
                        prop:value=move || repo.get()
                        on:change=move |ev| repo.set(event_target_value(&ev))
                    >
                        {move || repos.get().and_then(Result::ok).map(with_general).unwrap_or_default().into_iter().map(|r| {
                            let value = r.clone();
                            let selected = move || repo.with(|v| *v == value);
                            view! { <option value=r.clone() selected=selected>{repo_label(&r).to_owned()}</option> }
                        }).collect_view()}
                    </select>
                </label>
                <label>"Model" <ModelSelect model=model backend=Signal::stored(AgentBackend::Claude) /></label>
                <button
                    class="primary"
                    disabled=move || busy.get() || picked.with(Vec::is_empty)
                    on:click=hand_off
                >
                    {move || match (busy.get(), picked.with(Vec::len)) {
                        (true, _) if repo.with(|r| r == GENERAL) => "Starting…".to_owned(),
                        (true, _) => "Creating worktree…".to_owned(),
                        (false, 0) => "Pick items to clean up".to_owned(),
                        (false, n) => format!("Clean up {} in a new session", count(n, "item")),
                    }}
                </button>
            </div>
        </div>
    }
}

/// A repository's drafts, then its sessions.
#[component]
fn RepoSessions(
    repo: String,
    groups: Memo<Vec<RepoGroup>>,
    route: Signal<Route>,
    error: RwSignal<Option<String>>,
    settings: RwSignal<Option<String>>,
) -> impl IntoView {
    let new = format!("#/agents/new/{repo}");
    let (title, none) = if repo == GENERAL {
        (
            "New session in no repository".to_owned(),
            "No general sessions yet. ",
        )
    } else {
        (
            format!("New session in {repo}"),
            "No agents in this repository yet. ",
        )
    };
    let configurable = repo != GENERAL;
    let group = {
        let repo = repo.clone();
        Memo::new(move |_| groups.with(|g| g.iter().find(|g| g.repo == repo).cloned()))
    };
    let drafts = move || group.with(|g| g.as_ref().map(|g| g.drafts.clone()).unwrap_or_default());
    let sessions =
        move || group.with(|g| g.as_ref().map(|g| g.sessions.clone()).unwrap_or_default());
    let empty = Memo::new(move |_| {
        group.with(|g| {
            g.as_ref()
                .is_none_or(|g| g.drafts.is_empty() && g.sessions.is_empty())
        })
    });
    view! {
        <section class="agent-repo">
            <h2 class="agent-repo-name">
                <span>{repo_label(&repo).to_owned()}</span>
                {configurable.then(|| view! { <SettingsButton repo=repo.clone() open=settings /> })}
                <a href=new.clone() title=title>"+"</a>
            </h2>
            {move || if empty.get() {
                view! {
                    <p class="agent-none muted">{none} <a href=new.clone()>"Start one"</a></p>
                }.into_any()
            } else {
                view! {
                    <ul class="agent-list">
                        <For each=drafts key=|id| id.clone() let:id>
                            <DraftEntry id route />
                        </For>
                        <For
                            each=sessions
                            key=|s| s.id.clone()
                            children=move |s| {
                                // What was last listed; once it isn't any
                                // more, the entry is about to go.
                                let current = Memo::new(move |prev: Option<&AgentSession>| {
                                    group
                                        .with(|g| {
                                            let all = &g.as_ref()?.sessions;
                                            all.iter().find(|x| x.id == s.id).cloned()
                                        })
                                        .unwrap_or_else(|| prev.unwrap_or(&s).clone())
                                });
                                view! { <SessionEntry session=current route error /> }
                            }
                        />
                    </ul>
                }.into_any()
            }}
        </section>
    }
}

/// A session's entry in the sidebar. It changes in place, so that what the
/// pointer or the focus is on stays. If one update lists several sessions
/// above it, though, `For` takes the entry out of the page and puts it back,
/// which loses the focus.
#[component]
fn SessionEntry(
    session: Memo<AgentSession>,
    route: Signal<Route>,
    error: RwSignal<Option<String>>,
) -> impl IntoView {
    let id = session.with_untracked(|s| s.id.clone());
    let href = agent_hash(&id);
    let selected = {
        let id = id.clone();
        move || route.with(|r| matches!(r, Route::Agent(s) if *s == id))
    };
    let delete = move |_| {
        error.set(None);
        // Its page can't show it any more.
        let leave = route.with_untracked(|r| matches!(r, Route::Agent(s) if *s == id));
        delete_session(
            &session.get_untracked(),
            move || {
                if leave {
                    go("#/agents")
                }
            },
            move |e| error.set(Some(e)),
        );
    };
    // Whether a prompt sent to it was dropped depends on the statuses it
    // has been seen with since. The sidebar is shown wherever it can be
    // stopped.
    Effect::new(move |_| {
        session.with(|s| {
            if s.unnamed_terminal() {
                saw_sent(s);
            }
        })
    });
    let title = Memo::new(move |_| session.with(prompt_title));
    let label = Memo::new(move |_| session.with(session_name));
    let status =
        Memo::new(move |_| session.with(|s| (session_status_class(s), session_status_label(s))));
    let unstaged = Memo::new(move |_| session.with(|s| s.unstaged));
    let prs = Memo::new(move |_| session.with(|s| s.prs));
    let meta = Memo::new(move |_| {
        session.with(|s| {
            let mut meta: Vec<String> = vec![cost(s.cost, s.cost_unit)];
            if let Some(n) = s.pr {
                meta.insert(0, format!("#{n}"));
            }
            // The PR count covers a wrap-up's PR.
            if let Some(landed @ Landed::Checkout { .. }) = &s.landed {
                meta.push(landed_label(landed));
            }
            meta.join(" · ")
        })
    });
    view! {
        <li class="agent-entry">
            <a class="agent-item" class:selected=selected href=href>
                <span class="agent-title" title=move || title.get()>{move || label.get()}</span>
                <span class="agent-status-line">
                    <span class=move || status.get().0>{move || status.get().1}</span>
                    {move || (unstaged.get() > 0).then(|| view! { <UnstagedCount count=unstaged.get() /> })}
                    {move || prs.get().map(|prs| view! { <PrCount prs /> })}
                    <span class="agent-meta muted">{move || meta.get()}</span>
                </span>
            </a>
            <button
                class="icon agent-delete"
                title="Delete session"
                aria-label="Delete session"
                on:click=delete
            >
                <TrashIcon />
            </button>
        </li>
    }
}

/// A new session still being written, linking to its form. It looks
/// unlike the sessions so that it's clear it hasn't started.
#[component]
fn DraftEntry(id: String, route: Signal<Route>) -> impl IntoView {
    let drafts = expect_context::<Drafts>();
    let href = drafts::hash(&id);
    // The prompt's first line, if anything was written yet.
    let title = {
        let id = id.clone();
        move || {
            drafts
                .with(&id, |d| d.prompt.trim().lines().next().map(str::to_owned))
                .flatten()
        }
    };
    let meta = {
        let id = id.clone();
        move || {
            drafts
                .with(&id, |d| {
                    let label = d.backend.mode_label(d.mode.as_str());
                    let mut meta = vec![label.unwrap_or(d.mode.as_str()).to_owned()];
                    let pr = d.pr.trim().trim_start_matches('#');
                    if !pr.is_empty() {
                        meta.insert(0, format!("#{pr}"));
                    }
                    meta.join(" · ")
                })
                .unwrap_or_default()
        }
    };
    let selected = {
        let id = id.clone();
        move || route.with(|r| matches!(r, Route::Draft(s) if *s == id))
    };
    // While its session is starting the draft can't be discarded.
    let status = {
        let id = id.clone();
        move || {
            if drafts.is_starting(&id) {
                "Starting…"
            } else {
                "Draft"
            }
        }
    };
    let discardable = {
        let id = id.clone();
        move || !drafts.is_starting(&id)
    };
    let discard = move |_| {
        let open = route.with_untracked(|r| matches!(r, Route::Draft(s) if *s == id));
        drafts.remove(&id);
        forget_start(&id);
        // Its form can't show it any more.
        if open {
            go("#/agents");
        }
    };
    view! {
        <li class="agent-entry">
            <a class="agent-draft" class:selected=selected href=href>
                {move || match title() {
                    Some(t) => view! { <span class="agent-title" title=t.clone()>{t.clone()}</span> }.into_any(),
                    None => view! { <span class="agent-title muted">"New session"</span> }.into_any(),
                }}
                <span class="agent-status-line">
                    <span class="agent-status draft"><PencilIcon />{status}</span>
                    <span class="agent-meta muted">{meta}</span>
                </span>
            </a>
            <button
                class="icon agent-delete"
                class:hidden=move || !discardable()
                title="Discard draft"
                aria-label="Discard draft"
                on:click=discard
            >
                <TrashIcon />
            </button>
        </li>
    }
}

/// Where the permission mode a session's next prompt goes with is kept.
/// Each session has its own, so that starting one in plan mode doesn't
/// change what the others go on with.
fn mode_key(id: &str) -> String {
    format!("grenadine.agent-permission-mode.{id}")
}

/// Where the seq of the last `ModeChanged` the session's picker took is
/// kept, so the picker takes each of the agent's mode changes once and a
/// mode the user picks after it sticks.
fn mode_change_key(id: &str) -> String {
    format!("grenadine.agent-mode-change.{id}")
}

/// The latest mode the agent switched to on its own since the last
/// prompt or approved plan, with its event's seq. A prompt after it hides
/// it: the user's go with a mode they picked, which the turn switched the
/// agent to. The prompt a denial's feedback makes goes on in the agent's
/// mode instead, so a page that first opens the session after it misses
/// the change. An approved plan hides it too, since the agent goes on in
/// the mode the user approved the plan in. A switch to a mode that
/// `AgentBackend::only_user_picks` is skipped, so the next prompt goes with
/// the mode from before it.
fn agent_mode_change(
    backend: AgentBackend,
    events: &[Arc<AgentEvent>],
) -> Option<(u64, PermissionMode)> {
    let mut plan = None;
    let mut change = None;
    for e in events {
        match &e.kind {
            AgentEventKind::Prompt(_) => change = None,
            AgentEventKind::ApprovalRequested { id, tool_name, .. }
                if tool_name == "ExitPlanMode" =>
            {
                plan = Some(id);
            }
            AgentEventKind::ApprovalResolved {
                id, allow: true, ..
            } if plan == Some(id) => change = None,
            AgentEventKind::ModeChanged(m) if !backend.only_user_picks(m.as_str()) => {
                if let Some(seq) = e.seq {
                    change = Some((seq, m));
                }
            }
            _ => {}
        }
    }
    change.map(|(seq, m)| (seq, m.clone()))
}

/// Has the session's picker follow the agent's own mode changes: each
/// one newer than the last it took, and only to a mode the backend
/// offers. Whether the page saw it happen or opens the session later, but
/// before another prompt, the next prompt then goes on in the agent's mode
/// rather than switching it back.
///
/// The first of the session's tabs to see a change takes it for all of
/// them. The others go on with the mode stored for the session: the
/// agent's, or the one the user picked since.
fn follow_agent_mode(
    id: &str,
    backend: Signal<Option<AgentBackend>>,
    events: RwSignal<Vec<Arc<AgentEvent>>>,
    mode: RwSignal<PermissionMode>,
) {
    let (key, taken_key) = (mode_key(id), mode_change_key(id));
    let change = Memo::new(move |_| {
        backend
            .get()
            .and_then(|b| events.with(|e| agent_mode_change(b, e)))
    });
    // Keeps the seq of the last change this view handled, so that it
    // handles each once, however often the session updates.
    Effect::new(move |handled: Option<Option<u64>>| {
        let handled = handled.flatten();
        let Some(backend) = backend.get() else {
            return handled;
        };
        let Some((seq, changed)) = change.get() else {
            return handled;
        };
        if handled.is_some_and(|h| h >= seq) {
            return handled;
        }
        let Some(s) = storage() else { return handled };
        let taken = s
            .get_item(&taken_key)
            .ok()
            .flatten()
            .and_then(|t| t.parse::<u64>().ok())
            .is_some_and(|t| t >= seq);
        let offered = backend.has_mode(changed.as_str());
        let next = if taken {
            stored_mode(&key).filter(|m| offered && backend.has_mode(m))
        } else {
            offered.then(|| changed.as_str().to_owned())
        };
        if !taken {
            // The mode goes first: a tab that sees the change as taken
            // reads it.
            if let Some(m) = &next {
                let _ = s.set_item(&key, m);
            }
            let _ = s.set_item(&taken_key, &seq.to_string());
        }
        if let Some(m) = next.map(PermissionMode::new)
            && m != mode.get_untracked()
        {
            mode.set(m);
        }
        Some(seq)
    });
}

/// What the keys of a session's half-answered questions start with.
fn question_draft_prefix(session: &str) -> String {
    format!("grenadine.agent-question.{session}.")
}

/// Where the half-answered question card of the request `tool` in
/// `session` is kept, so it survives switching to another session and
/// back.
fn question_draft_key(session: &str, tool: &str) -> String {
    format!("{}{tool}", question_draft_prefix(session))
}

/// Drops every half-answered question card kept for `session`.
fn forget_question_drafts(session: &str) {
    let Some(s) = storage() else { return };
    let prefix = question_draft_prefix(session);
    let keys: Vec<String> = (0..s.length().unwrap_or(0))
        .filter_map(|i| s.key(i).ok().flatten())
        .filter(|k| k.starts_with(&prefix))
        .collect();
    for k in keys {
        let _ = s.remove_item(&k);
    }
}

/// What the user has picked and written so far for one of a card's
/// questions.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, Deserialize)]
struct QuestionDraft {
    picked: Vec<String>,
    other: String,
}

impl QuestionDraft {
    fn is_empty(&self) -> bool {
        self.picked.is_empty() && self.other.is_empty()
    }
}

/// The half-answered card kept under `key` for `questions`, one entry per
/// question. Nothing is restored if it doesn't fit the questions any more,
/// and picks that aren't among a question's options are dropped.
fn load_question_draft(key: &str, questions: &[Question]) -> Vec<QuestionDraft> {
    let stored: Option<Vec<QuestionDraft>> = storage()
        .and_then(|s| s.get_item(key).ok().flatten())
        .and_then(|v| serde_json::from_str(&v).ok());
    match stored {
        Some(list) if list.len() == questions.len() => questions
            .iter()
            .zip(list)
            .map(|(q, mut d)| {
                d.picked.retain(|p| q.options.iter().any(|o| o.label == *p));
                d
            })
            .collect(),
        _ => vec![QuestionDraft::default(); questions.len()],
    }
}

/// Where a session's "Show thinking" pick is kept. Each session has its
/// own.
fn show_thinking_key(id: &str) -> String {
    format!("grenadine.agent-show-thinking.{id}")
}

/// The mode a draft's session starts in, kept until the session's page
/// can take it over: the server shows the session before the start's
/// answer reaches the page, which would otherwise lose the mode.
fn start_mode_key(draft: &str) -> String {
    format!("grenadine.agent-start-mode.{draft}")
}

/// The model a draft's session starts with, kept like its start mode.
fn start_model_key(draft: &str) -> String {
    format!("grenadine.agent-start-model.{draft}")
}

/// The prompt a draft started terminal-only with, kept like its start
/// mode until the session's composer takes it over, with the draft's
/// attachments, unsent. Its presence says they haven't moved yet; the
/// text itself only counts if the draft is gone, see `adopt_start`.
fn start_carry_key(draft: &str) -> String {
    format!("grenadine.agent-start-carry.{draft}")
}

/// Keeps the prompt a draft starts terminal-only with until its session's
/// composer takes it over; see `adopt_start`.
fn save_carry(draft: &str, prompt: &str) {
    if let Some(s) = storage() {
        let _ = s.set_item(&start_carry_key(draft), prompt);
    }
}

/// Keeps the mode and model a draft's session starts with until its page
/// takes them over.
fn save_start(draft: &str, mode: &PermissionMode, model: &str) {
    if let Some(s) = storage() {
        let _ = s.set_item(&start_mode_key(draft), mode.as_str());
        let _ = s.set_item(&start_model_key(draft), model);
    }
}

/// Drops what `save_start` and `save_carry` keep, for a draft that won't
/// become a session.
fn forget_start(draft: &str) {
    if let Some(s) = storage() {
        let _ = s.remove_item(&start_mode_key(draft));
        let _ = s.remove_item(&start_model_key(draft));
        let _ = s.remove_item(&start_carry_key(draft));
    }
}

/// The draft a session started from.
#[derive(Clone, Debug, PartialEq)]
struct StartedFrom {
    draft: String,
    /// Whether it started without the draft's prompt.
    terminal_only: bool,
}

impl StartedFrom {
    fn of(s: &AgentSession) -> Option<StartedFrom> {
        Some(StartedFrom {
            draft: s.draft.clone()?,
            terminal_only: s.terminal_only,
        })
    }
}

/// Moves a draft's start mode and model onto the session it became,
/// once: a second call finds no start keys and leaves what the page has
/// stored since alone. A terminal-only session's composer gets the
/// draft's prompt and attachments, unsent. Any other session got them
/// when it started, even if a terminal-only start failed before. This
/// runs before the draft is removed, which would delete the attachments,
/// and before the session's page opens.
fn adopt_start(from: &StartedFrom, session: &str) {
    let Some(s) = storage() else { return };
    let draft = from.draft.as_str();
    let carried = s.get_item(&start_carry_key(draft)).ok().flatten();
    let _ = s.remove_item(&start_carry_key(draft));
    if let Some(carried) = carried.filter(|_| from.terminal_only) {
        // The prompt box stays editable while the session starts, so the
        // draft's text is newer than the one the start went with.
        let prompt = drafts::stored_prompt(draft).unwrap_or(carried);
        if !prompt.is_empty() {
            let _ = s.set_item(&draft_key(session), &prompt);
            set_unsent(session, &prompt);
        }
        let (from, to) = (
            image_drafts::new_session_key(draft),
            image_drafts::agent_key(session),
        );
        image_drafts::rename(&from, &to);
        files::rename(&from, &to);
    }
    if let Ok(Some(mode)) = s.get_item(&start_mode_key(draft)) {
        let _ = s.set_item(&mode_key(session), &mode);
        let _ = s.remove_item(&start_mode_key(draft));
    }
    if let Ok(Some(model)) = s.get_item(&start_model_key(draft)) {
        let _ = s.set_item(&session_model_key(session), &model);
        let _ = s.remove_item(&start_model_key(draft));
    }
}

/// Moves what's kept for the draft that `s` started from onto `s` and
/// removes the draft, if it's still there: the start's answer hasn't come
/// yet or was lost. Every list of sessions does this, since a draft that
/// stays is offered again, and starting it again only returns `s`.
/// Returns whether the draft was there.
pub fn adopt_draft(drafts: Drafts, s: &AgentSession) -> bool {
    let Some(from) = StartedFrom::of(s).filter(|f| drafts.contains(&f.draft)) else {
        return false;
    };
    adopt_start(&from, &s.id);
    drafts.remove(&from.draft);
    true
}

/// The mode stored under `key`, if any.
fn stored_mode(key: &str) -> Option<String> {
    storage().and_then(|s| s.get_item(key).ok().flatten())
}

/// The mode a prompt to `backend` goes with when `stored` was picked
/// last: `stored` if the backend offers it, or else its default.
fn offered_mode(backend: AgentBackend, stored: Option<&str>) -> PermissionMode {
    match stored {
        Some(m) if backend.has_mode(m) => PermissionMode::new(m),
        _ => PermissionMode::new(backend.default_mode()),
    }
}

/// The permission mode the session's next prompt goes with: the last
/// one picked for it, or the backend's default mode. `backend` is `None`
/// until the session is in; until then the stored mode is neither checked
/// nor stored again. A session started from `draft`, e.g. by an agent's
/// handoff, takes the mode the draft started it in.
fn mode_signal(
    id: &str,
    backend: Signal<Option<AgentBackend>>,
    draft: Memo<Option<StartedFrom>>,
) -> RwSignal<PermissionMode> {
    let key = mode_key(id);
    let stored = stored_mode(&key);
    let mode = RwSignal::new(match (backend.get_untracked(), stored) {
        (Some(b), stored) => offered_mode(b, stored.as_deref()),
        (None, Some(stored)) => PermissionMode::new(stored),
        (None, None) => offered_mode(AgentBackend::default(), None),
    });
    // A session that wasn't in yet is looked up again once it is, and so
    // is one whose draft shows up: the sidebar may have moved the draft's
    // start mode onto it meanwhile, which the mode read above mustn't
    // replace. The draft's start keys are moved here too, right before
    // the mode is read, so the sidebar's `adopt_start`, whether it runs
    // before or after this, can't come between the two.
    let stale = StoredValue::new(backend.get_untracked().is_none());
    Effect::new({
        let (id, key) = (id.to_owned(), key.clone());
        move |seen: Option<Option<StartedFrom>>| {
            let seen = seen.flatten();
            let Some(backend) = backend.get() else {
                return seen;
            };
            let draft = draft.get();
            let arrived = draft.is_some() && draft != seen;
            if arrived && let Some(d) = &draft {
                adopt_start(d, &id);
            }
            let mut m = mode.get_untracked();
            if stale.get_value() || arrived {
                stale.set_value(false);
                if let Some(stored) = stored_mode(&key) {
                    m = PermissionMode::new(stored);
                }
            }
            let offered = offered_mode(backend, Some(m.as_str()));
            if offered != mode.get_untracked() {
                mode.set(offered);
            }
            draft
        }
    });
    Effect::new(move |_| {
        let mode = mode.get();
        if backend.with(Option::is_some)
            && !stale.get_value()
            && let Some(s) = storage()
        {
            let _ = s.set_item(&key, mode.as_str());
        }
    });
    mode
}

/// Picks one of `backend`'s permission modes, or with `after_plan`, one
/// a turn can go on in once a plan is approved. `picked`, if given, is
/// set once the user picks a mode.
#[component]
fn ModeSelect(
    mode: RwSignal<PermissionMode>,
    backend: Signal<AgentBackend>,
    #[prop(default = false)] after_plan: bool,
    #[prop(default = "Permissions")] label: &'static str,
    #[prop(optional)] picked: Option<RwSignal<bool>>,
) -> impl IntoView {
    view! {
        <select
            class="agent-mode"
            aria-label=label
            title=move || format!("What {} may do without asking here", backend.get().agent_name())
            prop:value=move || mode.with(|m| m.as_str().to_owned())
            on:change=move |ev| {
                mode.set(PermissionMode::new(event_target_value(&ev)));
                if let Some(picked) = picked {
                    picked.set(true);
                }
            }
        >
            {move || {
                let backend = backend.get();
                backend
                    .modes()
                    .iter()
                    .filter(move |(m, _)| !after_plan || backend.allows_after_plan(m))
                    .map(|&(value, label)| view! {
                        <option value=value selected=move || mode.with(|m| m.as_str() == value)>{label}</option>
                    })
                    .collect_view()
            }}
        </select>
    }
}

const MODEL_KEY: &str = "grenadine.agent-model";
const BACKEND_KEY: &str = "grenadine.agent-backend";

/// What the model picker shows for the backend's configured default.
pub(crate) const DEFAULT_MODEL: &str = "default";

/// What a session's model picker shows for the model the session runs
/// now. Its prompts ask for no model, which a resumed session takes as
/// staying on its own, with all of its name: the name it reports may be
/// missing parts of it, e.g. Claude Code's `[1m]`.
const CURRENT_MODEL: &str = "";

/// The models a picker of `backend`'s models offers: `models`, a
/// "Default" entry first unless the list has one, and `picked` marked
/// "(not listed)" when the list doesn't have it.
pub(crate) fn model_options(
    mut options: Vec<AgentModelInfo>,
    backend: AgentBackend,
    picked: &str,
) -> Vec<AgentModelInfo> {
    if !options.iter().any(|m| m.value == DEFAULT_MODEL) {
        options.insert(
            0,
            AgentModelInfo {
                value: DEFAULT_MODEL.into(),
                display_name: "Default".into(),
                description: format!("{}'s configured default", backend.label()),
            },
        );
    }
    if picked != CURRENT_MODEL && !options.iter().any(|m| m.value == picked) {
        options.push(AgentModelInfo {
            display_name: format!("{picked} (not listed)"),
            description: format!("{} didn't list this model", backend.label()),
            value: picked.to_owned(),
        });
    }
    options
}

/// Each backend's model memory, so a model never lands on a backend that
/// doesn't offer it.
fn model_key(backend: AgentBackend) -> String {
    format!("{MODEL_KEY}.{}", backend.as_str())
}

/// The model picked last for `backend`, an `AgentModelInfo::value`; its
/// default at first.
pub(crate) fn last_model(backend: AgentBackend) -> String {
    storage()
        .and_then(|s| s.get_item(&model_key(backend)).ok().flatten())
        .unwrap_or_else(|| DEFAULT_MODEL.to_owned())
}

fn save_model(backend: AgentBackend, model: &str) {
    if let Some(s) = storage() {
        let _ = s.set_item(&model_key(backend), model);
    }
}

/// Where the model a session's next prompt goes with is kept. Each
/// session has its own, apart from the backend's last pick that new
/// sessions start with, so that picking one for a session doesn't move
/// the others onto it.
fn session_model_key(id: &str) -> String {
    format!("{MODEL_KEY}.session.{id}")
}

fn stored_session_model(id: &str) -> Option<String> {
    storage().and_then(|s| s.get_item(&session_model_key(id)).ok().flatten())
}

/// The backend picked last; the default at first.
pub(crate) fn last_backend() -> AgentBackend {
    storage()
        .and_then(|s| s.get_item(BACKEND_KEY).ok().flatten())
        .and_then(|v| AgentBackend::parse(&v))
        .unwrap_or_default()
}

fn save_backend(backend: AgentBackend) {
    if let Some(s) = storage() {
        let _ = s.set_item(BACKEND_KEY, backend.as_str());
    }
}

/// The model a new session starts with: the last one picked for the
/// backend, again whenever the backend changes. `ModelSelect` saves the
/// picks. A session's page has its own, `session_model_signal`.
fn model_signal(backend: Signal<AgentBackend>) -> RwSignal<String> {
    let model = RwSignal::new(last_model(backend.get_untracked()));
    Effect::watch(
        move || backend.get(),
        move |b, _, _| model.set(last_model(*b)),
        false,
    );
    model
}

/// The model session `id`'s next prompt goes with: the one picked for it
/// last, or else the one it runs now. A pick lives in this browser only,
/// so a session started elsewhere, or before picks were kept per
/// session, stays on its model. A session started with the backend's
/// default runs that, so staying on its model is the same. `ModelSelect`
/// saves the picks.
fn session_model_signal(id: &str) -> RwSignal<String> {
    RwSignal::new(session_pick(stored_session_model(id)))
}

/// What a session's picker shows for `stored`, the model picked for it
/// or for the draft it started from: the backend's default, which a
/// session's picker doesn't offer, and no pick both stay on the model
/// the session runs.
fn session_pick(stored: Option<String>) -> String {
    stored
        .filter(|m| m != DEFAULT_MODEL)
        .unwrap_or_else(|| CURRENT_MODEL.to_owned())
}

/// On a session's page, the session `ModelSelect`'s picks are kept for,
/// and the model it reported running, which the picker's entry for
/// staying on it names.
#[derive(Clone, Copy)]
struct SessionPick {
    id: StoredValue<String>,
    reported: Signal<Option<String>>,
}

/// Where a session's half-written follow-up is kept, so it survives
/// switching to another session and back.
fn draft_key(id: &str) -> String {
    format!("grenadine.agent-draft.{id}")
}

thread_local! {
    /// What each session's follow-up box holds, as far as this page has
    /// seen, so that the sidebar can name a terminal-only session after
    /// the prompt it hasn't sent yet, as it names a draft. A session that
    /// isn't in it has what `draft_key` keeps.
    static UNSENT: ArcRwSignal<HashMap<String, String>> = ArcRwSignal::new(HashMap::new());
}

/// Notes that session `id`'s follow-up box holds `text`.
fn set_unsent(id: &str, text: &str) {
    let unsent = UNSENT.with(Clone::clone);
    if unsent.with_untracked(|u| u.get(id).map(String::as_str) != Some(text)) {
        unsent.update(|u| {
            u.insert(id.to_owned(), text.to_owned());
        });
    }
}

/// Forgets what session `id`'s follow-up box held.
fn forget_unsent(id: &str) {
    let unsent = UNSENT.with(Clone::clone);
    if unsent.with_untracked(|u| u.contains_key(id)) {
        unsent.update(|u| {
            u.remove(id);
        });
    }
}

thread_local! {
    /// The prompt that was sent first to each terminal-only session that
    /// no prompt had named yet. The server names the session after it
    /// only when its turn comes, which may be after a worktree build or
    /// whatever else is queued ahead of it, so the sidebar goes on naming
    /// the session after the prompt until then instead of going back to
    /// "Terminal session".
    static SENT: ArcRwSignal<HashMap<String, Sent>> = ArcRwSignal::new(HashMap::new());
}

/// A prompt sent to a terminal-only session that no prompt had named yet.
#[derive(Clone, Debug, PartialEq)]
struct Sent {
    text: String,
    /// Whether the session has been seen other than interrupted since the
    /// prompt was sent. A session that was interrupted when it was sent
    /// stays so until the prompt's turn starts it again.
    active: bool,
}

impl Sent {
    fn new(text: &str, status: AgentStatus) -> Sent {
        Sent {
            text: text.to_owned(),
            active: status != AgentStatus::Interrupted,
        }
    }

    /// Whether seeing the session with `status` changes `active`.
    fn waking(&self, status: AgentStatus) -> bool {
        !self.active && status != AgentStatus::Interrupted
    }

    /// Notes that the session was seen with `status`.
    fn saw(&mut self, status: AgentStatus) {
        self.active |= status != AgentStatus::Interrupted;
    }

    /// Whether the prompt was dropped without naming a session that is
    /// now `status`: stopping the session, or the server restarting,
    /// empties its queue and leaves it interrupted.
    ///
    /// One prompt is counted as dropped for a moment although it isn't:
    /// after a Stop during the worktree build, a prompt sent while the
    /// session is still creating is queued after the Stop emptied the
    /// queue. When the build ends, the session shows as interrupted
    /// before the prompt's turn names it, so until then the row falls
    /// back to the box's text and a send replaces this prompt. Telling
    /// that apart would take more state than the flicker is worth.
    fn dropped(&self, status: AgentStatus) -> bool {
        self.active && status == AgentStatus::Interrupted
    }
}

/// Notes that `text` was sent to `session`, which no prompt has named
/// yet. Only the first counts, as its turn is the one that names it,
/// unless it was dropped.
fn set_sent(session: &AgentSession, text: &str) {
    let sent = SENT.with(Clone::clone);
    if sent.with_untracked(|s| s.get(&session.id).is_none_or(|e| e.dropped(session.status))) {
        sent.update(|s| {
            s.insert(session.id.clone(), Sent::new(text, session.status));
        });
    }
}

/// Notes that `session` was seen with its status, for the prompt sent to
/// it, if any.
fn saw_sent(session: &AgentSession) {
    let sent = SENT.with(Clone::clone);
    // Only when it changes something, so the rows aren't redrawn on
    // every refetch.
    if sent.with_untracked(|s| s.get(&session.id).is_some_and(|e| e.waking(session.status))) {
        sent.update(|s| {
            if let Some(e) = s.get_mut(&session.id) {
                e.saw(session.status);
            }
        });
    }
}

/// Forgets what was sent to session `id`.
fn forget_sent(id: &str) {
    let sent = SENT.with(Clone::clone);
    if sent.with_untracked(|s| s.contains_key(id)) {
        sent.update(|s| {
            s.remove(id);
        });
    }
}

/// The first line of the prompt that was sent to `session` and will name
/// it, or else of what its follow-up box holds, if anything's written
/// there yet, tracked like a draft's prompt.
fn unsent_line(session: &AgentSession) -> Option<String> {
    let id = &session.id;
    let first = |t: &str| t.trim().lines().next().map(str::to_owned);
    SENT.with(Clone::clone)
        .with(|s| {
            s.get(id)
                .filter(|e| !e.dropped(session.status))
                .and_then(|e| first(&e.text))
        })
        .or_else(|| {
            UNSENT
                .with(Clone::clone)
                .with(|u| u.get(id).map(|t| first(t)))
                .unwrap_or_else(|| {
                    storage()
                        .and_then(|s| s.get_item(&draft_key(id)).ok().flatten())
                        .and_then(|t| first(&t))
                })
        })
}

/// What `session` is called wherever it's shown, except on the debug page,
/// which has its own copy of the rule for its usage rows: its summary, else
/// its title. A terminal-only session that no prompt has named yet is named
/// after the one being written in it, as a draft is.
pub(crate) fn session_name(session: &AgentSession) -> String {
    unnamed_line(session)
        .or_else(|| session.summary.clone())
        .unwrap_or_else(|| session.title.clone())
}

/// The title `session` got from its first prompt, which its name's
/// tooltip shows, or the prompt that will name it.
fn prompt_title(session: &AgentSession) -> String {
    unnamed_line(session).unwrap_or_else(|| session.title.clone())
}

/// `unsent_line`, for a session that no prompt has named yet.
fn unnamed_line(session: &AgentSession) -> Option<String> {
    session
        .unnamed_terminal()
        .then(|| unsent_line(session))
        .flatten()
}

/// The listed session `id`'s name; `None` if there's no such session.
fn listed_name(id: String) -> Memo<Option<String>> {
    let sessions = sessions();
    Memo::new(move |_| {
        sessions.with(|l| {
            let list = l.as_ref()?.as_ref().ok()?;
            list.iter().find(|s| s.id == id).map(session_name)
        })
    })
}

/// The heading of a session's page, named as the sidebar names it.
#[component]
fn SessionHeading(session: Signal<AgentSession>) -> impl IntoView {
    let title = Memo::new(move |_| session.with(prompt_title));
    let name = Memo::new(move |_| {
        Some(session.with(session_name))
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "New session".into())
    });
    view! { <h1 title=move || title.get()>{move || name.get()}</h1> }
}

/// The model a request asks for; `None` leaves it to the backend: its
/// default for a new session, a resumed one's own model.
fn model_arg(model: RwSignal<String>) -> Option<String> {
    Some(model.get_untracked()).filter(|m| m != DEFAULT_MODEL && m != CURRENT_MODEL)
}

/// Picks one of `backend`'s models. Until they're listed, or when they
/// can't be, its configured default is offered, and the model picked
/// last stays, marked as not listed. The picks are saved for `session`,
/// or else as the backend's last pick.
#[component]
fn ModelSelect(
    model: RwSignal<String>,
    backend: Signal<AgentBackend>,
    #[prop(optional)] session: Option<SessionPick>,
) -> impl IntoView {
    let models = listed_models(backend);
    // Models that couldn't be listed when the page loaded may be now.
    if models.get_untracked().is_some_and(|m| m.is_empty()) {
        backends().refetch();
    }
    let options = Memo::new(move |_| {
        let mut options = model_options(
            models.get().unwrap_or_default(),
            backend.get(),
            &model.get(),
        );
        // A session can always stay on the model it runs. It can't go
        // back to the backend's default: asking for no model keeps a
        // resumed session on its own, and what the default resolves to
        // isn't known here.
        if let Some(s) = session {
            options.retain(|m| m.value != DEFAULT_MODEL);
            let name = s.reported.get();
            options.insert(
                0,
                AgentModelInfo {
                    value: CURRENT_MODEL.into(),
                    display_name: match &name {
                        Some(n) => format!("Current ({n})"),
                        None => "Current".into(),
                    },
                    description: "The model the session runs now".into(),
                },
            );
        }
        options
    });
    // A pick that's no longer offered goes back to the default, or on a
    // session's page to the model the session runs. Without a list
    // there's no telling, and the pick stays.
    let fallback = if session.is_some() {
        CURRENT_MODEL
    } else {
        DEFAULT_MODEL
    };
    Effect::new(move |_| {
        let stale = models.with(|ms| {
            ms.as_ref().is_some_and(|ms| {
                !ms.is_empty()
                    && model.with_untracked(|m| {
                        m != DEFAULT_MODEL
                            && m != CURRENT_MODEL
                            && !ms.iter().any(|i| &i.value == m)
                    })
            })
        });
        if stale {
            model.set(fallback.into());
        }
    });
    view! {
        <select
            class="agent-model-select"
            aria-label="Model"
            title=move || format!("The model {} runs with", backend.get().agent_name())
            prop:value=move || model.get()
            on:change=move |ev| {
                // Only a pick is saved, for the session or under the
                // backend it was picked for; a model reset because the
                // backend doesn't offer it isn't, so it can't overwrite
                // another backend's pick.
                let picked = event_target_value(&ev);
                match session {
                    Some(s) => {
                        if let Some(st) = storage() {
                            let _ = st.set_item(&session_model_key(&s.id.get_value()), &picked);
                        }
                    }
                    None => save_model(backend.get_untracked(), &picked),
                }
                model.set(picked);
            }
        >
            {move || options.get().into_iter().map(|m| {
                let value = m.value.clone();
                let selected = move || model.with(|v| *v == value);
                view! {
                    <option value=m.value title=m.description selected=selected>{m.display_name}</option>
                }
            }).collect_view()}
        </select>
    }
}

/// How the permissions work for `backend`, for the new session form.
fn permissions_hint(backend: AgentBackend) -> String {
    let agent = backend.agent_name();
    let plan = backend
        .mode_label(PermissionMode::plan().as_str())
        .unwrap_or("Plan");
    format!(
        " {agent} asks here before it uses a tool, unless the permissions let it go ahead. \
         {plan} has {agent} look around without changing anything, then asks you to approve its \
         plan before it goes ahead. Every prompt can pick different permissions and a different \
         model."
    )
}

/// Whether a key in a prompt sends it: Enter does, Shift+Enter adds a line,
/// and Enter that picks an input method's candidate does neither.
fn submits(ev: &web_sys::KeyboardEvent) -> bool {
    ev.key() == "Enter" && !ev.shift_key() && !ev.is_composing()
}

/// The mode the repository starts a session of `backend` with; `plan`
/// until its settings say otherwise.
fn repo_default_mode(settings: Option<&RepoSettings>, backend: AgentBackend) -> PermissionMode {
    settings
        .and_then(|s| s.session_modes.get(&backend).cloned())
        .filter(|m| backend.has_mode(m.as_str()))
        .unwrap_or_else(PermissionMode::plan)
}

/// The handoff proposal a `NewSession` form answers: the session
/// `agent` it's in, and the id `tool` of the agent's `handoff` request
/// or of the proposal written for the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffRequest {
    pub agent: String,
    pub tool: String,
    /// Whether the user asked for the handoff, so no agent waits for the
    /// answer.
    pub by_user: bool,
}

impl HandoffRequest {
    /// Starts `req`, or declines the proposal without one, telling a
    /// waiting agent `reason`.
    async fn answer(&self, req: Option<NewAgent>, reason: Option<String>) -> Result<(), String> {
        if self.by_user {
            return api::answer_handoff(&self.agent, &self.tool, &AnswerHandoff { start: req })
                .await;
        }
        let approval = Approval {
            id: self.tool.clone(),
            allow: req.is_some(),
            message: reason,
            mode: None,
            option: None,
            answers: None,
            handoff: req,
        };
        api::approve(&self.agent, &approval).await
    }
}

/// The form that starts a session, filled in from the draft with id
/// `draft` and kept in it as it changes. With `pr`, the session is
/// locked to that PR: its repository and "Start from PR" aren't offered,
/// and the draft takes them whatever it held. With `handoff`, the form
/// is a handoff proposal in a session's transcript, the agent's or one
/// written for the user: starting it answers the proposal with the
/// session as the form has it, and it can be declined.
#[component]
pub fn NewSession(
    draft: String,
    #[prop(optional)] pr: Option<PrKey>,
    #[prop(optional)] handoff: Option<HandoffRequest>,
) -> impl IntoView {
    let drafts = expect_context::<Drafts>();
    let updates = expect_context::<Updates>();
    let repos = LocalResource::new(api::repos);
    let listed = sessions();
    let saved = drafts.open(&draft);
    // Drafts saved before they defaulted to `GENERAL` have no repository.
    let repo = RwSignal::new(match &pr {
        Some(key) => key.repo.clone(),
        None if saved.repo.is_empty() => GENERAL.to_owned(),
        None => saved.repo,
    });
    let number = RwSignal::new(match &pr {
        Some(key) => key.number.to_string(),
        None => saved.pr,
    });
    let prompt = RwSignal::new(saved.prompt);
    // The backend the draft picked, and the one the form goes with: a
    // backend the server doesn't offer, e.g. Devin once it can't list its
    // models, can't start the session, so the form goes with the first
    // one it does. Only a pick is kept in the draft, so a backend that's
    // missing for a while gets it back.
    let picked = RwSignal::new(saved.backend);
    let backend = Memo::new(move |_| {
        let picked = picked.get();
        match backends().get() {
            Some(Ok(list)) if !list.iter().any(|i| i.backend == picked) => {
                list.first().map_or(picked, |i| i.backend)
            }
            _ => picked,
        }
    });
    let mode = RwSignal::new(offered_mode(saved.backend, Some(saved.mode.as_str())));
    // Whether the user picked the mode; until then it follows the
    // repository's default for the backend.
    let mode_picked = RwSignal::new(saved.mode_picked);
    // The repository's session defaults, refetched when they change and
    // tagged with the repository they were fetched for; a session in no
    // repository has none, and a failed fetch counts as none.
    let settings = LocalResource::new(move || {
        updates.repo_settings.track();
        let repo = repo.get();
        async move {
            if repo == GENERAL {
                (GENERAL.to_owned(), None)
            } else {
                (repo.clone(), api::repo_settings(&repo).await.ok())
            }
        }
    });
    // The fetched repository's settings while they are the current
    // repository's; `None` while the fetch for a newly picked repository
    // is still in flight, so nothing reads the previous repository's.
    let current_settings = Memo::new(move |_| {
        settings
            .get()
            .and_then(|(fetched, s)| (fetched == repo.get()).then_some(s))
    });
    // The mode the repository starts a session of this backend with;
    // `plan` until it says otherwise.
    let default_mode = Memo::new(move |_| {
        repo_default_mode(current_settings.get().flatten().as_ref(), backend.get())
    });
    // The skill the repository starts a session's first prompt with.
    let default_skill = Memo::new(move |_| {
        current_settings
            .get()
            .flatten()
            .and_then(|s| s.session_skill)
    });
    // An unpicked mode follows the repository's default for the backend;
    // a picked one the backend doesn't offer goes back to its default.
    Effect::new(move |_| {
        let m = mode.get_untracked();
        let offered = if mode_picked.get() {
            offered_mode(backend.get(), Some(m.as_str()))
        } else {
            default_mode.get()
        };
        if offered != m {
            mode.set(offered);
        }
    });
    // The draft's model goes until the backend changes.
    let model = model_signal(backend.into());
    model.set(saved.model);
    // The images pasted so far, kept with the draft in IndexedDB, and the
    // other files, kept in localStorage.
    let images = image_drafts::draft_images(image_drafts::new_session_key(&draft));
    let files = Files::draft(image_drafts::new_session_key(&draft));
    let attached = Attached { images, files };
    let error = RwSignal::new(None::<String>);
    let textarea = NodeRef::<leptos::html::Textarea>::new();
    let dictation = Dictation::new(prompt, textarea);
    // The prompt gets the focus, with the caret at the end of any draft
    // text; a proposal in a transcript leaves the focus alone.
    let focus = handoff.is_none();
    Effect::new(move |_| {
        if let Some(t) = textarea.get().filter(|_| focus) {
            let _ = t.focus();
            let end = t.value().encode_utf16().count() as u32;
            let _ = t.set_selection_range(end, end);
        }
    });
    let suggest = Suggest::new(
        textarea,
        prompt,
        Signal::derive(move || slash::Source::Repo {
            repo: repo.get(),
            backend: backend.get(),
        }),
    );
    let id = StoredValue::new(draft.clone());

    Effect::new(move |_| {
        let (repo, pr, prompt, backend, mode, mode_picked, model) = (
            repo.get(),
            number.get(),
            prompt.get(),
            picked.get(),
            mode.get(),
            mode_picked.get(),
            model.get(),
        );
        drafts.update(&id.get_value(), |d| {
            *d = Draft {
                repo,
                pr,
                prompt,
                backend,
                mode,
                mode_picked,
                model,
                has_images: images.with(|i| !i.is_empty()),
                has_files: !files.is_empty(),
                ..d.clone()
            }
        });
    });
    // A form left without writing anything isn't worth keeping.
    on_cleanup(move || drafts.remove_if_blank(&draft));
    // Whether the draft's session is being started; it outlives the form,
    // which may be gone by the time the start answers.
    let busy = move || drafts.is_starting(&id.get_value());

    let general = Memo::new(move |_| repo.with(|r| r == GENERAL));

    // Whether the backends are known to be none: a start without one
    // fails, so the form says so instead.
    let none_installed = move || matches!(backends().get(), Some(Ok(list)) if list.is_empty());

    let handoff = StoredValue::new(handoff);
    // Starts the session with the prompt, or with a worktree and a
    // terminal but no agent when `terminal_only`. Then the prompt and its
    // attachments wait, unsent, in the session's composer.
    let start = move |terminal_only: bool| {
        if busy()
            || none_installed()
            || dictation.busy()
            || (!terminal_only && prompt.with_untracked(|p| p.trim().is_empty()))
            || files.pending_untracked()
        {
            return;
        }
        let pr = match number.get_untracked().trim() {
            _ if general.get_untracked() => None,
            "" => None,
            n => match n.trim_start_matches('#').parse() {
                Ok(n) => Some(n),
                Err(_) => {
                    error.set(Some("The PR must be a number.".into()));
                    return;
                }
            },
        };
        let known = current_settings.get_untracked();
        let repo = repo.get_untracked();
        let backend = backend.get_untracked();
        let mode = mode.get_untracked();
        let mode_picked = mode_picked.get_untracked();
        let raw_prompt = prompt.get_untracked();
        let picked = model.get_untracked();
        let model = model_arg(model);
        let (images, attachments) = if terminal_only {
            (Vec::new(), Vec::new())
        } else {
            (images.get_untracked(), files.ids())
        };
        let id = id.get_value();
        // Read here because the task outlives the form, which owns it.
        let handoff = handoff.get_value();
        drafts.set_starting(&id, true);
        // The last attempt's error doesn't carry into this one.
        drafts.set_start_error(&id, None);
        error.set(None);
        spawn_local(async move {
            // A start asked for before the repository's settings arrived
            // fetches them itself, so the session gets the repository's
            // skill and mode. It lives in the task because the start
            // outlives the form.
            let settings = match known {
                Some(s) => s,
                None if repo == GENERAL => None,
                None => api::repo_settings(&repo).await.ok(),
            };
            let req = NewAgent {
                terminal_only,
                backend,
                repo,
                pr,
                prompt: if terminal_only {
                    String::new()
                } else {
                    with_skill(
                        &raw_prompt,
                        settings.as_ref().and_then(|s| s.session_skill.as_deref()),
                    )
                },
                permission_mode: if mode_picked {
                    mode
                } else {
                    repo_default_mode(settings.as_ref(), backend)
                },
                model,
                images,
                attachments,
                draft: Some(id.clone()),
            };
            // A proposal starts once its request is allowed with it. Its
            // draft stays until the session shows up, when the sidebar
            // moves the start mode onto it and removes the draft, as it
            // does for a start whose answer the page missed.
            if let Some(h) = handoff {
                save_start(&id, &req.permission_mode, &picked);
                if let Err(e) = h.answer(Some(req), None).await {
                    forget_start(&id);
                    drafts.set_start_error(&id, Some(e));
                }
                drafts.set_starting(&id, false);
                return;
            }
            // The session shows before this answer arrives, and its page
            // would lose the mode and model it starts with without the
            // start keys, and a terminal-only start's prompt and
            // attachments with them.
            save_start(&id, &req.permission_mode, &picked);
            if terminal_only {
                save_carry(&id, &raw_prompt);
            }
            // The form may be unmounted by the time the start answers, so
            // only what outlives it is touched here.
            match api::create_agent(&req).await {
                Ok(session) => {
                    // Its follow-ups go on in the mode and with the model
                    // it started with. First, since removing the draft
                    // deletes the attachments a terminal-only start keeps.
                    if let Some(from) = StartedFrom::of(&session) {
                        adopt_start(&from, &session.id);
                    }
                    drafts.remove(&id);
                    // An earlier start of the draft may have made the
                    // session, so this goes by what it is.
                    if session.terminal_only {
                        crate::terminal::open_once(&session.id);
                    }
                    list_started(listed, updates, &session);
                    // Go to the session only while its draft is still
                    // open; the user may have moved on while it started.
                    if crate::current_hash() == drafts::hash(&id) {
                        go(&agent_hash(&session.id));
                    }
                }
                // The session may exist even so, if only the answer was
                // lost, so the start keys stay: `adopt_draft` moves them
                // when the session shows up, and another start replaces
                // them.
                Err(e) => drafts.set_start_error(&id, Some(e)),
            }
            drafts.set_starting(&id, false);
        });
    };

    // Locked to a PR, or proposed by an agent, the run hints collapse
    // behind a summary.
    let proposed = handoff.with_value(Option::is_some);
    let locked = pr.is_some() || proposed;
    // Why the user declines a proposal, told to the agent that made it.
    let reason = RwSignal::new(String::new());
    let asks_why = handoff.with_value(|h| h.as_ref().is_some_and(|h| !h.by_user));
    let declining = RwSignal::new(false);
    let decline = move |_| {
        let Some(h) = handoff.get_value() else { return };
        let why = Some(reason.get_untracked()).filter(|r| !r.trim().is_empty());
        let id = id.get_value();
        declining.set(true);
        spawn_local(async move {
            match h.answer(None, why).await {
                Ok(()) => drafts.remove(&id),
                Err(e) => drafts.set_start_error(&id, Some(e)),
            }
            declining.set(false);
        });
    };
    view! {
        <div class=if proposed { "handoff" } else { "agents" }>
            <form
                class="agent-form"
                class:locked=pr.is_some()
                on:submit=move |ev| {
                    ev.prevent_default();
                    start(false);
                }
                on:dragover=images::drag_over
                on:drop=move |ev| images::drop(ev, attached)
            >
                <h2>{if proposed { "Hand off to a new session" } else { "New session" }}</h2>
                {pr.clone().map(|key| view! {
                    <p class="muted">{format!("Starts from #{} in {}", key.number, key.repo)}</p>
                })}
                <div class="agent-form-row">
                    {pr.is_none().then(|| view! {
                        <label>"Repository"
                            <select
                                prop:value=move || repo.get()
                                on:change=move |ev| repo.set(event_target_value(&ev))
                            >
                                {move || repos.get().and_then(Result::ok).map(with_general).unwrap_or_default().into_iter().map(|r| {
                                    let selected = repo.get_untracked() == r;
                                    view! { <option value=r.clone() selected=selected>{repo_label(&r).to_owned()}</option> }
                                }).collect_view()}
                            </select>
                        </label>
                    })}
                    {move || {
                        let list = backends().get().and_then(Result::ok).unwrap_or_default();
                        // Hidden only when there's nothing else to pick.
                        let only = matches!(list.as_slice(), [i] if i.backend == backend.get());
                        (!list.is_empty() && !only).then(|| view! {
                            <label>"Backend"
                                <select
                                    prop:value=move || backend.get().as_str()
                                    on:change=move |ev| {
                                        let b = AgentBackend::parse(&event_target_value(&ev)).unwrap_or_default();
                                        save_backend(b);
                                        picked.set(b);
                                    }
                                >
                                    {list.into_iter().map(|i| {
                                        let b = i.backend;
                                        view! {
                                            <option value=b.as_str() selected=move || backend.get() == b>{b.label()}</option>
                                        }
                                    }).collect_view()}
                                </select>
                            </label>
                        })
                    }}
                    {pr.is_none().then(|| view! {
                        <label>"Start from PR"
                            <input
                                type="text"
                                class="agent-pr"
                                placeholder=move || if general.get() { "" } else { "trunk" }
                                disabled=general
                                prop:value=move || number.get()
                                on:input=move |ev| number.set(event_target_value(&ev))
                            />
                        </label>
                    })}
                    <label>"Permissions"
                        <ModeSelect mode=mode backend=backend.into() picked=mode_picked />
                    </label>
                    <label>"Model" <ModelSelect model=model backend=backend.into() /></label>
                </div>
                <div class="slash-anchor">
                    <textarea
                        node_ref=textarea
                        class="agent-prompt"
                        class:dictating=move || dictation.busy()
                        prop:readOnly=move || dictation.busy()
                        rows="5"
                        placeholder=move || format!("What should {} do? (Enter starts, Shift+Enter for a new line)", backend.get().agent_name())
                        aria-label="Prompt"
                        prop:value=move || prompt.get()
                        on:input=move |ev| {
                            prompt.set(event_target_value(&ev));
                            suggest.input();
                        }
                        on:paste=move |ev| images::paste(ev, attached)
                        on:keydown=move |ev| {
                            if suggest.keydown(&ev) {
                                return;
                            }
                            if submits(&ev) {
                                ev.prevent_default();
                                start(false);
                            }
                        }
                        on:keyup=move |ev| suggest.keyup(&ev)
                        on:click=move |_| suggest.clicked()
                        on:blur=move |_| suggest.blur()
                    ></textarea>
                    <SlashList suggest=suggest />
                </div>
                <DictationLine dictation=dictation />
                <Attachments images=images />
                <FileChips files=files />
                {move || {
                    let hints = view! {
                        <p class="hint muted">{move || if general.get() { "The session gets an empty directory of its own, in no repository, for questions that aren't about one." } else { "The session gets its own git worktree on a new branch." }} {move || permissions_hint(backend.get())}</p>
                        {move || default_skill.get().map(|skill| view! {
                            <p class="hint muted">
                                {format!("Starts as /{skill} …, unless the prompt starts with a /skill of its own.")}
                            </p>
                        })}
                    };
                    if locked {
                        view! {
                            <details class="session-hints">
                                <summary>{move || mode.with(|m| format!("How this session runs · {}", backend.get().mode_label(m.as_str()).unwrap_or_else(|| m.as_str())))}</summary>
                                {hints}
                            </details>
                        }.into_any()
                    } else {
                        hints.into_any()
                    }
                }}
                {move || {
                    let list = backends().get().and_then(Result::ok).unwrap_or_default();
                    let b = backend.get();
                    list.into_iter()
                        .find(|i| i.backend == b)
                        .and_then(|i| i.error)
                        .map(|e| {
                            let first = e.lines().next().unwrap_or_default().to_owned();
                            view! {
                                <p class="hint" title=e>
                                    {format!("{} couldn't list its models: {first}", b.agent_name())}
                                </p>
                            }
                        })
                }}
                {move || error.get().or_else(|| drafts.start_error(&id.get_value())).map(|e| view! { <p class="error">{e}</p> })}
                {move || none_installed().then(|| view! { <p class="error">"No agent backend is installed on the server."</p> })}
                <div class="form-buttons">
                    <button
                        type="submit"
                        class="primary"
                        disabled=move || busy() || none_installed() || dictation.busy() || prompt.with(|p| p.trim().is_empty()) || files.pending()
                    >
                        {move || if busy() { "Starting…" } else { "Start" }}
                    </button>
                    {(!proposed).then(|| view! {
                        <button
                            type="button"
                            class="terminal-only"
                            title="Start with a worktree and a terminal; the prompt waits in the session's prompt box, and sending it starts the agent"
                            disabled=move || busy() || none_installed() || dictation.busy() || files.pending()
                            on:click=move |_| start(true)
                        >
                            "Terminal only"
                        </button>
                    })}
                    <RecordButton dictation=dictation />
                    <AttachButton attached=attached />
                    {asks_why.then(|| view! {
                        <input
                            type="text"
                            class="handoff-reason"
                            placeholder="Why not? (optional)"
                            aria-label="Why not"
                            prop:value=move || reason.get()
                            on:input=move |ev| reason.set(event_target_value(&ev))
                        />
                    })}
                    {proposed.then(|| view! {
                        <button
                            type="button"
                            class:handoff-decline=!asks_why
                            disabled=move || busy() || declining.get()
                            on:click=decline
                        >"Decline"</button>
                    })}
                </div>
            </form>
        </div>
    }
}

/// Something that arrived over the stream and waits for the next frame.
enum Incoming {
    Event(AgentEvent),
    /// The stream (re)opened.
    Opened,
}

/// How a batch changes the text being streamed.
enum Streaming {
    Keep,
    Replace(String),
    Append(String),
}

/// What the queued messages change, applied in one update per signal.
struct Batch {
    events: Vec<Arc<AgentEvent>>,
    streaming: Streaming,
    /// The same for the thinking being streamed.
    thinking: Streaming,
    usage: Option<(Option<u64>, Option<u64>)>,
    model: Option<String>,
    follow_ups: Option<FollowUps>,
    /// The newest `at` the messages carried, stored or ephemeral.
    last_event: Option<i64>,
}

/// Turns queued stream messages into the signals' next values, as though
/// each had been applied in order. `last_seq` is the transcript's last
/// seq: a stored event repeats from there, so both it and a seq repeated
/// inside the batch are skipped. A stored event or a reopen ends the
/// text being streamed: deltas before it are discarded.
fn drain(queue: Vec<Incoming>, last_seq: Option<u64>) -> Batch {
    let mut batch = Batch {
        events: Vec::new(),
        streaming: Streaming::Keep,
        thinking: Streaming::Keep,
        usage: None,
        model: None,
        follow_ups: None,
        last_event: None,
    };
    let mut last = last_seq;
    // Text and thinking appended since the last clear.
    let mut delta = String::new();
    let mut thinking_delta = String::new();
    let mut cleared = false;
    for incoming in queue {
        match incoming {
            Incoming::Opened => {
                delta.clear();
                thinking_delta.clear();
                cleared = true;
            }
            Incoming::Event(event) => {
                if let Some(at) = event.at {
                    batch.last_event = Some(at);
                }
                match event.seq {
                    None => match event.kind {
                        AgentEventKind::TextDelta(t) => delta.push_str(&t),
                        AgentEventKind::ThinkingDelta(t) => thinking_delta.push_str(&t),
                        AgentEventKind::Usage { tokens, window } => {
                            let (t, w) = batch.usage.get_or_insert((None, None));
                            *t = tokens.or(*t);
                            *w = window.or(*w);
                        }
                        AgentEventKind::Model(m) => batch.model = Some(m),
                        AgentEventKind::FollowUps(f) => batch.follow_ups = Some(f),
                        _ => {}
                    },
                    Some(seq) => {
                        if last.is_some_and(|l| seq <= l) {
                            continue;
                        }
                        last = Some(seq);
                        // The streamed text and thinking are complete once
                        // anything else comes along.
                        delta.clear();
                        thinking_delta.clear();
                        cleared = true;
                        batch.events.push(Arc::new(event));
                    }
                }
            }
        }
    }
    batch.streaming = match (cleared, delta.is_empty()) {
        (false, false) => Streaming::Append(delta),
        (false, true) => Streaming::Keep,
        (true, _) => Streaming::Replace(delta),
    };
    batch.thinking = match (cleared, thinking_delta.is_empty()) {
        (false, false) => Streaming::Append(thinking_delta),
        (false, true) => Streaming::Keep,
        (true, _) => Streaming::Replace(thinking_delta),
    };
    batch
}

/// Follows a session's event stream while the page is open. Events arrive
/// in `seq` order; a reconnect replays the transcript, which is skipped up
/// to the last event seen. `usage` gets the context window's tokens and
/// size as Claude Code reports them, `model` the model it runs,
/// `follow_ups` what becomes of the user's prompts, and `last_event` the
/// time of the newest event seen.
///
/// Messages queue up and flush once per frame, so replaying a long
/// transcript is one update per signal per frame rather than one per
/// stored event.
#[allow(clippy::too_many_arguments)]
fn follow(
    id: &str,
    events: RwSignal<Vec<Arc<AgentEvent>>>,
    streaming: RwSignal<String>,
    thinking_streaming: RwSignal<String>,
    usage: RwSignal<(Option<u64>, Option<u64>)>,
    model: RwSignal<Option<String>>,
    follow_ups: RwSignal<FollowUps>,
    last_event: RwSignal<Option<i64>>,
) {
    let queue = StoredValue::new(Vec::<Incoming>::new());
    let scheduled = StoredValue::new(false);
    let flush = move || {
        scheduled.set_value(false);
        let mut pending = Vec::new();
        queue.update_value(|q| std::mem::swap(q, &mut pending));
        if pending.is_empty() {
            return;
        }
        let last = events.with_untracked(|e| e.last().and_then(|e| e.seq));
        let batch = drain(pending, last);
        if !batch.events.is_empty() {
            events.update(|e| e.extend(batch.events));
        }
        match batch.streaming {
            Streaming::Keep => {}
            Streaming::Replace(s) => streaming.set(s),
            Streaming::Append(t) => streaming.update(|s| s.push_str(&t)),
        }
        match batch.thinking {
            Streaming::Keep => {}
            Streaming::Replace(s) => thinking_streaming.set(s),
            Streaming::Append(t) => thinking_streaming.update(|s| s.push_str(&t)),
        }
        if let Some((tokens, window)) = batch.usage {
            usage.update(|(t, w)| {
                *t = tokens.or(*t);
                *w = window.or(*w);
            });
        }
        if let Some(m) = batch.model {
            model.set(Some(m));
        }
        if let Some(f) = batch.follow_ups {
            follow_ups.set(f);
        }
        if batch.last_event.is_some() && last_event.get_untracked() != batch.last_event {
            last_event.set(batch.last_event);
        }
    };
    let push = move |incoming: Incoming| {
        queue.update_value(|q| q.push(incoming));
        if !scheduled.get_value() {
            scheduled.set_value(true);
            request_animation_frame(flush);
        }
    };
    let on_message = move |data: String| {
        let Ok(event) = serde_json::from_str::<AgentEvent>(&data) else {
            return;
        };
        push(Incoming::Event(event));
    };
    // Text streamed on a connection that died is incomplete; the replay
    // brings the finished message.
    let on_open = move || push(Incoming::Opened);
    crate::events::subscribe(
        format!("/api/agents/{id}/events").into(),
        on_message,
        on_open,
    );
}

/// `command` with a leading `cd` into `worktree` or a directory inside it
/// shortened. A `cd` into `worktree` itself is dropped, because commands
/// already run there; a `cd` into a directory inside it names that directory
/// relative to `worktree`, keeping its quotes and the `&&` or `;` after it.
/// Agents often prefix every command with an absolute `cd`, which would
/// otherwise fill a one-line summary.
fn shorten_cd<'a>(command: &'a str, worktree: &str) -> Cow<'a, str> {
    let unchanged = Cow::Borrowed(command);
    if worktree.is_empty() {
        return unchanged;
    }
    let Some(rest) = command.trim_start().strip_prefix("cd") else {
        return unchanged;
    };
    if !rest.starts_with(char::is_whitespace) {
        return unchanged;
    }
    let rest = rest.trim_start();
    let (quote, dir, rest) = if let Some(r) = rest.strip_prefix('"') {
        match r.split_once('"') {
            Some((dir, rest)) => ("\"", dir, rest),
            None => return unchanged,
        }
    } else if let Some(r) = rest.strip_prefix('\'') {
        match r.split_once('\'') {
            Some((dir, rest)) => ("'", dir, rest),
            None => return unchanged,
        }
    } else {
        let (dir, rest) = match rest.find(|c: char| c.is_whitespace() || c == ';' || c == '&') {
            Some(i) => rest.split_at(i),
            None => (rest, ""),
        };
        ("", dir, rest)
    };
    let relative = relative_to(dir, worktree);
    if relative == dir {
        return unchanged;
    }
    let relative = relative.trim_end_matches('/');
    let rest = rest.trim_start();
    if rest.is_empty() && relative != "." {
        return Cow::Owned(format!("cd {quote}{relative}{quote}"));
    }
    let (separator, rest) = match rest.strip_prefix("&&") {
        Some(rest) => (" &&", rest),
        None => match rest.strip_prefix(';') {
            Some(rest) => (";", rest),
            None => return unchanged,
        },
    };
    let rest = rest.trim_start();
    match (rest.is_empty(), relative) {
        (true, _) => unchanged,
        (false, ".") => Cow::Borrowed(rest),
        (false, _) => Cow::Owned(format!("cd {quote}{relative}{quote}{separator} {rest}")),
    }
}

/// `path` relative to `worktree` when it is inside it, or the path unchanged.
/// `worktree` may end in a `/`. A `path` equal to `worktree` becomes "."; a
/// path outside `worktree`, including a sibling sharing a prefix like
/// "<worktree>-other", stays absolute. The result never has `..` or a `./`.
fn relative_to<'a>(path: &'a str, worktree: &str) -> &'a str {
    let worktree = worktree.trim_end_matches('/');
    if worktree.is_empty() {
        return path;
    }
    if path == worktree {
        return ".";
    }
    match path
        .strip_prefix(worktree)
        .and_then(|r| r.strip_prefix('/'))
    {
        Some(rest) if !rest.is_empty() => rest,
        Some(_) => ".",
        None => path,
    }
}

/// The full path for a summary that `relative_to` shortened, so a tooltip can
/// show it; `None` when the summary shows the path or the input has no path.
/// A file tool's `file_path` wins over a search tool's `path`.
fn summary_title(input: &serde_json::Value, summary: &str) -> Option<String> {
    if let Some(path) = input["file_path"].as_str() {
        return (path != summary).then(|| path.to_owned());
    }
    input["path"]
        .as_str()
        .filter(|path| !summary.contains(*path))
        .map(str::to_owned)
}

/// A one-line summary of a tool call's input, e.g. the command or the path.
/// `worktree` shortens a leading `cd` into it in a `Bash` command and
/// shortens a file tool's or a search tool's path inside it.
fn tool_summary(name: &str, input: &serde_json::Value, worktree: Option<&str>) -> String {
    let field = match name {
        "Bash" => "command",
        "Write to command" => "stdin",
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => "file_path",
        "Grep" | "Glob" | "find_file_by_name" => {
            let pattern = input["query"]
                .as_str()
                .or_else(|| input["pattern"].as_str());
            let Some(pattern) = pattern else {
                return String::new();
            };
            let mut summary = pattern.lines().next().unwrap_or_default().to_owned();
            let path = input["path"].as_str().unwrap_or_default();
            let path = match worktree {
                Some(worktree) => relative_to(path, worktree),
                None => path,
            };
            if !path.is_empty() && path != "." {
                summary.push_str(" in ");
                summary.push_str(path);
            }
            let filter = input["file_pattern"]
                .as_str()
                .or_else(|| input["glob"].as_str())
                .unwrap_or_default();
            if !filter.is_empty() {
                summary.push_str(" (");
                summary.push_str(filter);
                summary.push(')');
            }
            return summary;
        }
        "WebFetch" | "webfetch" => "url",
        "WebSearch" | "web_search" => "query",
        "Task" | "Agent" => "description",
        "run_subagent" => "title",
        "Skill" | "skill" => "skill",
        "ExitPlanMode" => "plan",
        "AskUserQuestion" => {
            return question_parts(
                input["questions"][0]["question"]
                    .as_str()
                    .unwrap_or_default(),
            )
            .0
            .to_owned();
        }
        _ => "",
    };
    match input.get(field).and_then(|v| v.as_str()) {
        Some(s) => {
            let s = match worktree {
                Some(worktree) if name == "Bash" => shorten_cd(s, worktree),
                Some(worktree) if field == "file_path" => Cow::Borrowed(relative_to(s, worktree)),
                _ => Cow::Borrowed(s),
            };
            s.lines().next().unwrap_or_default().to_owned()
        }
        None => String::new(),
    }
}

/// The file a file tool changes and the pieces of it that change, or `None`
/// for other tools. The `patch` from the tool's result places the pieces in
/// the file; without it, they are numbered from the first line.
fn edit_fragments(
    name: &str,
    input: &serde_json::Value,
    patch: &[PatchHunk],
) -> Option<(String, Vec<Fragment>)> {
    let text =
        |v: &serde_json::Value, field: &str| v[field].as_str().unwrap_or_default().to_owned();
    let fragments = match name {
        "Edit" | "MultiEdit" | "Write" if !patch.is_empty() => edit::from_patch(patch),
        "Edit" => vec![edit::from_strings(
            &text(input, "old_string"),
            &text(input, "new_string"),
        )],
        "MultiEdit" => input["edits"]
            .as_array()?
            .iter()
            .map(|e| edit::from_strings(&text(e, "old_string"), &text(e, "new_string")))
            .collect(),
        "Write" => vec![edit::from_strings("", &text(input, "content"))],
        _ => return None,
    };
    Some((input["file_path"].as_str()?.to_owned(), fragments))
}

/// What a file tool's `input` says about the change besides its text, e.g.
/// where the file moves or why the agent asks.
fn edit_note(input: &serde_json::Value) -> Option<String> {
    let note = input["description"].as_str()?.trim();
    (!note.is_empty()).then(|| note.to_owned())
}

fn pretty(json: &str) -> String {
    serde_json::from_str::<serde_json::Value>(json)
        .and_then(|v| serde_json::to_string_pretty(&v))
        .unwrap_or_else(|_| json.to_owned())
}

/// A Bash call's command and, when the call carries other inputs, a line
/// naming them, `key: value` pairs joined by " · ". Strings are bare;
/// other values are compact JSON.
fn bash_view(input: &serde_json::Value) -> Option<(String, Option<String>)> {
    let object = input.as_object()?;
    let command = object.get("command")?.as_str()?.to_owned();
    let fields: Vec<String> = object
        .iter()
        .filter(|(key, _)| key.as_str() != "command")
        .map(|(key, value)| match value.as_str() {
            Some(s) => format!("{key}: {s}"),
            None => format!(
                "{key}: {}",
                serde_json::to_string(value).unwrap_or_default()
            ),
        })
        .collect();
    let fields = (!fields.is_empty()).then(|| fields.join(" · "));
    Some((command, fields))
}

/// A tool call's input. A Bash command is highlighted as bash, with a
/// toggle for the raw input; anything else is the input pretty-printed
/// and highlighted as JSON.
#[component]
fn ToolInput(name: String, input: String) -> impl IntoView {
    // Highlighted by the worker when its answer comes; escaped until
    // then and for languages it doesn't know.
    let code = |lang: &str, text: &str| {
        let html = RwSignal::new(highlight::escape(text));
        highlight::request_code(
            lang,
            &highlight::code_id(lang, text),
            text,
            true,
            move |h| {
                if let Some(h) = h.first() {
                    html.set(h.clone());
                }
            },
        );
        html
    };
    let json = code("json", &pretty(&input));
    let value: serde_json::Value = serde_json::from_str(&input).unwrap_or_default();
    let view = (name == "Bash").then(|| bash_view(&value)).flatten();
    let Some((command, fields)) = view else {
        return view! { <pre class="tool-input" inner_html=move || json.get()></pre> }.into_any();
    };
    let raw = RwSignal::new(false);
    let command = code("bash", &command);
    view! {
        <div class="tool-input-wrap">
            <button
                type="button"
                class="tool-input-toggle"
                aria-pressed=move || raw.get().to_string()
                on:click=move |_| raw.update(|r| *r = !*r)
            >
                "JSON"
            </button>
            {move || {
                if raw.get() {
                    view! { <pre class="tool-input" inner_html=json.get()></pre> }.into_any()
                } else {
                    view! {
                        <pre class="tool-input" inner_html=command.get()></pre>
                        {fields.clone().map(|f| view! { <p class="tool-fields muted">{f}</p> })}
                    }
                        .into_any()
                }
            }}
        </div>
    }
    .into_any()
}

/// Where loading the session stands.
#[derive(Clone, Debug, PartialEq)]
enum Load {
    Loading,
    Failed(String),
    Missing,
    Ready,
}

/// A session's page. A review's page is `read_only`: nobody prompts it,
/// so it has no composer, and the session can only be stopped or
/// deleted.
#[component]
pub fn AgentView(
    id: String,
    #[prop(optional)] read_only: bool,
    /// Fits the session into a narrow sidebar: a slim header, no changes
    /// pane and no terminal panel.
    #[prop(optional)]
    compact: bool,
) -> impl IntoView {
    let updates = expect_context::<Updates>();
    let session = {
        let id = id.clone();
        LocalResource::new(move || {
            updates.agents.track();
            let id = id.clone();
            async move { api::agent(&id).await }
        })
    };
    // Refetches only update the parts that show the session's state, so a
    // half-written follow-up or an open tool call survives them.
    let load = Memo::new(move |prev: Option<&Load>| match session.get() {
        None => prev.cloned().unwrap_or(Load::Loading),
        Some(Err(e)) => Load::Failed(e),
        Some(Ok(None)) => Load::Missing,
        Some(Ok(Some(_))) => Load::Ready,
    });
    let current = Memo::new(move |prev: Option<&Option<AgentSession>>| {
        session
            .get()
            .and_then(Result::ok)
            .flatten()
            .or_else(|| prev.cloned().flatten())
    });
    let events = RwSignal::new(Vec::<Arc<AgentEvent>>::new());
    let streaming = RwSignal::new(String::new());
    let thinking_streaming = RwSignal::new(String::new());
    let live_usage = RwSignal::new((None, None));
    let live_model = RwSignal::new(None);
    let follow_ups = RwSignal::new(FollowUps::default());
    let last_event = RwSignal::new(None::<i64>);
    follow(
        &id,
        events,
        streaming,
        thinking_streaming,
        live_usage,
        live_model,
        follow_ups,
        last_event,
    );
    // Whether the transcript shows the agent's thinking; off until the
    // session's own pick says otherwise. A read-only session has no
    // toggle to turn it on.
    let show_thinking = RwSignal::new(load_flag(&show_thinking_key(&id), false));
    Effect::new({
        let id = id.clone();
        move |_| {
            save_flag(&show_thinking_key(&id), show_thinking.get());
        }
    });
    // A memo, so that the mode is only stored when it or the backend
    // changes. Storing it on every update of the session would put a
    // background tab's old mode over one that another tab just stored.
    let backend: Signal<Option<AgentBackend>> =
        Memo::new(move |_| current.with(|s| s.as_ref().map(|s| s.backend))).into();
    // A session the page didn't start itself, e.g. one an agent's handoff
    // started, takes the mode and model its draft started it with once
    // the session says which draft that was. The sidebar may get there
    // first.
    let draft = Memo::new(move |_| current.with(|s| s.as_ref().and_then(StartedFrom::of)));
    // Approving a plan also picks the mode the follow-ups go with.
    let mode = mode_signal(&id, backend, draft);
    follow_agent_mode(&id, backend, events, mode);
    // The model the session last said it runs; the stream's is newer
    // than the loaded session's.
    let reported = Signal::derive(move || {
        live_model
            .get()
            .or_else(|| current.with(|s| s.as_ref().and_then(|s| s.model.clone())))
    });
    let model = session_model_signal(&id);
    // Like the mode, the model is read again once the draft shows up,
    // right after its start keys are moved, whoever moves them.
    Effect::new({
        let id = id.clone();
        move |_| {
            let Some(d) = draft.get() else { return };
            adopt_start(&d, &id);
            model.set(session_pick(stored_session_model(&id)));
        }
    });
    // Whether the session is a general one, so the pane below only
    // remounts when that flips, not on every session update.
    let general =
        Memo::new(move |_| current.with(|s| s.as_ref().is_some_and(|s| s.repo == GENERAL)));
    // The session's repo for the pane below, likewise narrow; a
    // session's repo never changes.
    let repo = Memo::new(move |_| {
        current.with(|s| s.as_ref().map(|s| s.repo.clone()).unwrap_or_default())
    });
    // `.agent-panes` is the row the changes pane's sidebar sits in; it
    // measures it. A compact view has no room for the pane.
    let panes = NodeRef::<leptos::html::Div>::new();
    let changes_sidebar = (!compact).then(|| Sidebar::new(&CHANGES_SIDEBAR, panes));
    let pane_id = StoredValue::new_local(id.clone());

    // The latest prompt starts the current turn: the activity bar times
    // it and the transcript's timers cover only calls after it. The
    // pointer comparison keeps a new event from resending the same one.
    let turn = Memo::new_with_compare(
        move |_| {
            events.with(|events| {
                events
                    .iter()
                    .rev()
                    .find(|e| matches!(e.kind, AgentEventKind::Prompt(_)))
                    .cloned()
            })
        },
        |prev, cur| match (prev, cur) {
            (Some(Some(p)), Some(Some(c))) => !Arc::ptr_eq(p, c),
            (Some(None), Some(None)) => false,
            _ => true,
        },
    );

    // The page's clock for the timers that show how long the agent has
    // been at something; it only ticks while it is working.
    let now = RwSignal::new(js_sys::Date::now() as i64);
    Effect::new(move |_| {
        let working = current.with(|s| {
            s.as_ref().is_some_and(|s| {
                matches!(
                    s.status,
                    AgentStatus::Creating
                        | AgentStatus::Running
                        | AgentStatus::AwaitingApproval
                        | AgentStatus::Background
                )
            })
        });
        if !working {
            return;
        }
        let tick = move || now.set(js_sys::Date::now() as i64);
        tick();
        let handle = set_interval_with_handle(tick, Duration::from_secs(1));
        on_cleanup(move || {
            if let Ok(h) = handle {
                h.clear();
            }
        });
    });

    // A session shows on the page of its kind; a view embedded in
    // another page doesn't redirect that page.
    Effect::new(move || {
        if compact {
            return;
        }
        if let Some(s) = current.get() {
            let review = s.kind == SessionKind::AutoReview;
            if review != read_only {
                crate::navigate::replace(&session_hash(&s.id, s.kind));
            }
        }
    });
    let terminal_id = id.clone();
    view! {
        <div class="agent-page" class:compact=compact>
            <div class="agent-panes" node_ref=panes>
                <main class="main">
                    <div class="agent">
                        {move || match load.get() {
                            Load::Loading => view! { <p class="muted">"Loading…"</p> }.into_any(),
                            Load::Failed(e) => view! { <p class="error">{e}</p> }.into_any(),
                            Load::Missing => view! {
                                <p class="muted">"There is no such session. " <a href="#/agents">"Start a new one"</a></p>
                            }.into_any(),
                            Load::Ready => {
                                // Ready means a session was loaded, and `current` keeps it.
                                let session = Signal::derive(move || current.get().expect("a loaded session"));
                                // The stream's values are newer than the loaded session's.
                                let usage = Signal::derive(move || {
                                    let (tokens, window) = live_usage.get();
                                    session.with(|s| (tokens.or(s.context_tokens), window.or(s.context_window)))
                                });
                                let active_model = reported;
                                let writing_handoff = Memo::new(move |_| events.with(|e| writes_handoff(e)));
                                view! {
                                    {if compact {
                                        view! {
                                            <header class="agent-header compact">
                                                <SessionHeading session=session />
                                                {move || {
                                                    let s = session.get();
                                                    view! {
                                                        <p class="muted">
                                                            <StatusBadge session=&s />
                                                            " "
                                                            <a href=session_hash(&s.id, s.kind)>"Open in Agents tab"</a>
                                                        </p>
                                                    }
                                                }}
                                            </header>
                                        }.into_any()
                                    } else {
                                        view! { <AgentHeader session=session /> }.into_any()
                                    }}
                                    <Transcript session=session events=events streaming=streaming thinking_streaming=thinking_streaming show_thinking=show_thinking.into() mode=mode model=model turn=turn now=now />
                                    <div class="agent-footer">
                                        <ActivityBar session=session events=events streaming=streaming last_event=last_event turn=turn now=now />
                                        {if read_only {
                                            view! { <ReviewActions session=session /> }.into_any()
                                        } else {
                                            view! {
                                                <ShowQuestion session=session events=events />
                                                <QueuedPrompts id=session.with_untracked(|s| s.id.clone()) follow_ups=follow_ups.into() />
                                                <Composer session=session usage=usage active_model=active_model mode=mode model=model writing_handoff=writing_handoff.into() follow_ups=follow_ups.into() />
                                                <AgentActions session=session mode=mode model=model show_thinking=show_thinking compact=compact writing_handoff=writing_handoff.into() />
                                            }.into_any()
                                        }}
                                    </div>
                                }.into_any()
                            }
                        }}
                    </div>
                </main>
                // A general session's directory isn't a git worktree, and a
                // compact view has no room for the changes.
                {move || {
                    let Some(sidebar) = changes_sidebar else {
                        return ().into_any();
                    };
                    if load.get() != Load::Ready || general.get() {
                        ().into_any()
                    } else if sidebar.shown() {
                        view! {
                            <SidePanel sidebar=sidebar class="changes-pane">
                                <div class="changes-body">
                                    <div class="sidebar-head">
                                        {sidebar.button(false)}
                                    </div>
                                    <ChangesPane
                                        id=pane_id.get_value()
                                        repo=repo.get_untracked()
                                        events=events
                                        creating=Signal::derive(move || current.with(|s| s.as_ref().is_some_and(|s| s.status == AgentStatus::Creating)))
                                    />
                                </div>
                            </SidePanel>
                        }
                        .into_any()
                    } else {
                        sidebar.button(true).into_any()
                    }
                }}
            </div>
            {move || (load.get() == Load::Ready).then(|| view! {
                <crate::terminal::TerminalPanel id=terminal_id.clone() compact=compact />
            })}
        </div>
    }
}

/// How often at most the pane refetches while events stream in.
const CHANGES_THROTTLE: Duration = Duration::from_millis(500);

/// The unstaged changes in the session's worktree, in the sidebar next
/// to the transcript. They are refetched as the session's events come
/// in, since those are when the agent changes files. The pane unmounts
/// while the sidebar is hidden, so nothing fetches then.
#[component]
fn ChangesPane(
    id: String,
    repo: String,
    events: RwSignal<Vec<Arc<AgentEvent>>>,
    creating: Signal<bool>,
) -> impl IntoView {
    let updates = expect_context::<Updates>();
    // A StoredValue so the reactive blocks below can copy it in; the id
    // never changes for the pane's lifetime.
    let session = StoredValue::new(id.clone());

    let tick = RwSignal::new(0u32);
    let pending = StoredValue::new(false);
    Effect::new(move |_| {
        events.track();
        updates.agents.track();
        if !pending.get_value() {
            pending.set_value(true);
            set_timeout(
                move || {
                    pending.try_set_value(false);
                    tick.try_update(|t| *t += 1);
                },
                CHANGES_THROTTLE,
            );
        }
    });
    let changes = LocalResource::new(move || {
        tick.track();
        let id = id.clone();
        async move { api::agent_changes(&id).await.map(|c| c.files) }
    });
    // Keeps the last changes while refetching so that the files don't
    // flicker.
    let loaded = Memo::new(
        move |prev: Option<&Option<Result<Vec<WorktreeFile>, String>>>| match changes.get() {
            Some(r) => Some(r),
            None => prev.cloned().flatten(),
        },
    );
    let files = Signal::derive(move || {
        loaded.with(|l| {
            l.as_ref()
                .and_then(|r| r.as_ref().ok())
                .cloned()
                .unwrap_or_default()
        })
    });

    view! {
        <AssociatedPrs id=session.get_value() repo=repo.clone() />
        <h2>"Unstaged changes"</h2>
        {move || {
            if creating.get() {
                return view! { <p class="muted">"Creating worktree…"</p> }.into_any();
            }
            match loaded.get() {
                None => view! { <p class="muted">"Loading…"</p> }.into_any(),
                Some(Err(e)) => view! { <p class="error">{e}</p> }.into_any(),
                Some(Ok(f)) if f.is_empty() => {
                    view! { <p class="muted">"No unstaged changes."</p> }.into_any()
                }
                // WorktreeDiff shows the count and the totals.
                Some(Ok(_)) => ().into_any(),
            }
        }}
        {move || {
            (!creating.get()).then(move || {
                view! { <WorktreeDiff files=files session=session.get_value() /> }
            })
        }}
    }
}

/// The icon class and tooltip of a PR a session opened. A queued PR
/// shows as queued before a conflict does, and a conflict outranks the
/// checks; a closed PR shows none of them.
fn pr_state(pr: &AgentPr) -> (&'static str, &'static str) {
    match pr.state.as_str() {
        "MERGED" => ("merged", "Merged"),
        "CLOSED" => ("closed", "Closed without merging"),
        _ if pr.queued => ("queued", "In the merge queue"),
        _ if pr.conflicting => ("conflict", "Conflicts with its base"),
        _ => match pr.ci {
            Some(CiStatus::Failing) => ("failing", "Checks failing"),
            Some(CiStatus::Running) => ("running", "Checks running"),
            Some(CiStatus::Passing) => ("passing", "Checks passing"),
            None => ("open", "No checks"),
        },
    }
}

/// The PRs the session started from or opened, above the unstaged
/// changes. Nothing renders until the first fetch comes back with at
/// least one.
#[component]
fn AssociatedPrs(id: String, repo: String) -> impl IntoView {
    let updates = expect_context::<Updates>();
    let prs = LocalResource::new(move || {
        updates.agents.track();
        let id = id.clone();
        async move { api::agent_prs(&id).await }
    });
    // Keeps the last list while refetching so that the rows don't
    // flicker.
    let loaded = Memo::new(move |prev: Option<&Vec<AgentPr>>| {
        prs.get()
            .and_then(|r| r.ok())
            .or_else(|| prev.cloned())
            .unwrap_or_default()
    });

    move || {
        let list = loaded.get();
        (!list.is_empty()).then(|| {
            view! {
                <section class="associated-prs">
                    <h2>"Associated PRs"</h2>
                    <ul>
                        {list
                            .into_iter()
                            .map(|pr| {
                                let (class, tooltip) = pr_state(&pr);
                                let label = match pr.key.repo == repo {
                                    true => format!("#{}", pr.key.number),
                                    false => format!("{}#{}", pr.key.repo, pr.key.number),
                                };
                                view! {
                                    <li>
                                        <a href=hash_for(&pr.key)>
                                            <span class=format!("pr-state {class}") title=tooltip>
                                                <PrIcon />
                                            </span>
                                            {label} " " {pr.title.clone().unwrap_or_default()}
                                        </a>
                                        <GithubLink url=github_url(&pr.key) />
                                    </li>
                                }
                            })
                            .collect_view()}
                    </ul>
                </section>
            }
        })
    }
}

/// Which session handed this one off, linked, if one did.
#[component]
fn HandedOffFrom(session: Option<String>) -> impl IntoView {
    session.map(|parent| {
        let name = listed_name(parent.clone());
        view! {
            <p class="muted handed-off-from">
                "Handed off from "
                {move || match name.get() {
                    Some(t) => view! { <a href=agent_hash(&parent)>{t}</a> }.into_any(),
                    None => "a session that's gone".into_any(),
                }}
            </p>
        }
    })
}

#[component]
fn AgentHeader(session: Signal<AgentSession>) -> impl IntoView {
    view! {
        <header class="agent-header">
            <SessionHeading session=session />
            {move || {
                let s = session.get();
                if s.repo == GENERAL {
                    return view! {
                        <HandedOffFrom session=s.handed_off_from.clone() />
                        <p class="muted">
                            <StatusBadge session=&s />
                            {needs_input(&s).then(|| view! { <MarkDone id=s.id.clone() /> })}
                            " in no repository"
                            {format!(" · {}", cost(s.cost, s.cost_unit))}
                        </p>
                        <p class="muted agent-worktree"><code>{s.worktree.clone()}</code></p>
                    }
                    .into_any();
                }
                let from = match s.pr {
                    Some(n) => {
                        let key = PrKey {
                            repo: s.repo.clone(),
                            number: n,
                        };
                        view! {
                            <a href=hash_for(&key)>{format!("{}#{n}", s.repo)}</a>
                            <GithubLink url=github_url(&key) />
                        }.into_any()
                    }
                    None => view! { <span>{format!("{} trunk", s.repo)}</span> }.into_any(),
                };
                view! {
                    <HandedOffFrom session=s.handed_off_from.clone() />
                    <p class="muted">
                        <StatusBadge session=&s />
                        {needs_input(&s).then(|| view! { <MarkDone id=s.id.clone() /> })}
                        " from " {from}
                        // Empty while the worktree is being created.
                        {(!s.base_sha.is_empty()).then(|| {
                            view! { " at " <code>{s.base_sha.chars().take(8).collect::<String>()}</code> }
                        })}
                        " on " <code>{s.branch.clone()}</code>
                        {format!(" · {}", cost(s.cost, s.cost_unit))}
                        {s.landed.clone().map(|l| view! { " · " <LandedBadge landed=l repo=s.repo.clone() /> })}
                    </p>
                    <p class="muted agent-worktree"><code>{s.worktree.clone()}</code></p>
                }
                .into_any()
            }}
        </header>
    }
}

/// The session's wrap-up and delete buttons, under the composer so they stay
/// in reach however long the transcript gets.
#[component]
fn AgentActions(
    session: Signal<AgentSession>,
    mode: RwSignal<PermissionMode>,
    model: RwSignal<String>,
    /// Whether the transcript shows the agent's thinking.
    show_thinking: RwSignal<bool>,
    /// Whether the session shows embedded in another page: deleting it
    /// mustn't navigate that page away.
    #[prop(optional)]
    compact: bool,
    /// Whether a handoff the user asked for is being written.
    writing_handoff: Signal<bool>,
) -> impl IntoView {
    let error = RwSignal::new(None::<String>);
    // A wrap-up asked for during a turn waits for the turn, so the buttons
    // stay usable while Claude works.
    let wrapping = RwSignal::new(false);
    // Claude may get prompts to commit or to resolve conflicts first;
    // they go with the mode and model the composer has picked.
    let wrap_up = move |target| {
        let id = session.with_untracked(|s| s.id.clone());
        let req = WrapUp {
            target,
            permission_mode: mode.get_untracked(),
            model: model_arg(model),
        };
        wrapping.set(true);
        error.set(None);
        spawn_local(async move {
            if let Err(e) = api::wrap_up_agent(&id, &req).await {
                error.set(Some(e));
            }
            wrapping.set(false);
        });
    };
    // The box that asks what a handoff written from the transcript
    // should have the new session do.
    let handing_off = RwSignal::new(false);
    let instruction = RwSignal::new(String::new());
    let asking = RwSignal::new(false);
    // A turn would change the transcript under the job that reads it,
    // and the agent can hand off itself then. The server refuses a second
    // handoff while one is being written too.
    let working = move || {
        writing_handoff.get()
            || session.with(|s| {
                matches!(
                    s.status,
                    AgentStatus::Creating
                        | AgentStatus::Running
                        | AgentStatus::AwaitingApproval
                        | AgentStatus::Background
                )
            })
    };
    let write_handoff = move || {
        let id = session.with_untracked(|s| s.id.clone());
        let req = WriteHandoff {
            instruction: instruction.get_untracked(),
            permission_mode: mode.get_untracked(),
            model: model_arg(model),
        };
        asking.set(true);
        error.set(None);
        spawn_local(async move {
            match api::write_handoff(&id, &req).await {
                Ok(()) => {
                    handing_off.set(false);
                    instruction.set(String::new());
                }
                Err(e) => error.set(Some(e)),
            }
            asking.set(false);
        });
    };
    let delete = move |_| {
        session.with_untracked(|s| {
            if compact {
                delete_session(s, || {}, move |e| error.set(Some(e)));
            } else {
                delete_session(s, || go("#/agents"), move |e| error.set(Some(e)));
            }
        });
    };
    view! {
        {move || error.get().map(|e| view! { <p class="error">{e}</p> })}
        <Show when=move || handing_off.get()>
            <form
                class="handoff-ask"
                on:submit=move |ev| {
                    ev.prevent_default();
                    write_handoff();
                }
            >
                <p class="hint">
                    "Writes a new session's first prompt from this transcript, without a turn \
                     in this session. You can change it before it starts."
                </p>
                <textarea
                    rows="2"
                    placeholder="What should the new session do? (optional)"
                    aria-label="What the new session should do"
                    prop:value=move || instruction.get()
                    on:input=move |ev| instruction.set(event_target_value(&ev))
                />
                <div class="form-buttons">
                    <button type="submit" class="primary" disabled=move || asking.get() || working()>
                        "Write handoff"
                    </button>
                    <button type="button" on:click=move |_| handing_off.set(false)>"Cancel"</button>
                </div>
            </form>
        </Show>
        <div class="agent-actions">
            <button
                class="link"
                title="Have a new session take over from here: its first prompt is written from this transcript, without a turn in this session"
                disabled=working
                on:click=move |_| handing_off.update(|h| *h = !*h)
            >"Hand off"</button>
            // A general session has nothing to land.
            <Show when=move || session.with(|s| s.repo != GENERAL)>
                <button
                    class="link"
                    title="Rebase the session's commits onto the server's checkout and fast-forward it"
                    disabled=wrapping
                    on:click=move |_| wrap_up(WrapUpTarget::Checkout)
                >"Merge into checkout"</button>
                <button
                    class="link"
                    title="Push each of the session's commits to GitHub and open a stack of pull requests, one per commit"
                    disabled=wrapping
                    on:click=move |_| wrap_up(WrapUpTarget::PullRequest)
                >"Open PR"</button>
            </Show>
            <button class="link danger" on:click=delete>"Delete"</button>
            <label class="show-thinking">
                <input
                    type="checkbox"
                    prop:checked=show_thinking
                    on:change=move |e| show_thinking.set(event_target_checked(&e))
                />
                "Show thinking"
            </label>
        </div>
    }
}

/// What a review's page offers instead of the composer: stopping the
/// review and deleting the session.
#[component]
fn ReviewActions(session: Signal<AgentSession>) -> impl IntoView {
    let error = RwSignal::new(None::<String>);
    let busy = move || {
        session.with(|s| {
            matches!(
                s.status,
                AgentStatus::Creating
                    | AgentStatus::Running
                    | AgentStatus::AwaitingApproval
                    | AgentStatus::Background
            )
        })
    };
    let stop = move |_| {
        let id = session.with_untracked(|s| s.id.clone());
        spawn_local(async move {
            if let Err(e) = api::interrupt_agent(&id).await {
                error.set(Some(e));
            }
        });
    };
    let delete = move |_| {
        session.with_untracked(|s| {
            delete_session(
                s,
                || go(crate::auto_reviews::LIST),
                move |e| error.set(Some(e)),
            )
        });
    };
    view! {
        {move || error.get().map(|e| view! { <p class="error">{e}</p> })}
        <div class="agent-actions">
            <span class="muted review-note">
                "This review runs unattended; tools that need approval are denied."
            </span>
            <Show when=busy>
                <button class="link" on:click=stop>"Stop"</button>
            </Show>
            <button class="link danger" on:click=delete>"Delete"</button>
        </div>
    }
}

/// The transcript of a deleted session, as the server kept it: nothing
/// streams in and nothing can be answered. It sits in a `.agent`, after
/// the page's header.
#[component]
pub fn SavedTranscript(session: AgentSession, events: Vec<AgentEvent>) -> impl IntoView {
    let session = Signal::stored(session);
    let events = RwSignal::new(events.into_iter().map(Arc::new).collect::<Vec<_>>());
    // Only answers use these, and nothing here can be answered.
    let mode = RwSignal::new(offered_mode(session.with_untracked(|s| s.backend), None));
    let model = RwSignal::new(String::new());
    let turn = Memo::new(move |_| {
        events.with(|events| {
            events
                .iter()
                .rev()
                .find(|e| matches!(e.kind, AgentEventKind::Prompt(_)))
                .cloned()
        })
    });
    view! {
        <Transcript
            session=session
            events=events
            streaming=RwSignal::new(String::new())
            thinking_streaming=RwSignal::new(String::new())
            show_thinking=Signal::stored(false)
            mode=mode
            model=model
            turn=turn
            now=RwSignal::new(js_sys::Date::now() as i64)
        />
    }
}

/// The events to show, without the repeated ends of a turn that older
/// servers stored: one for each background task that finished after the
/// answer. A hint shows where the agent got it, or where it was dropped,
/// and one still on its way to the agent goes last.
fn shown(events: &[Arc<AgentEvent>]) -> Vec<Arc<AgentEvent>> {
    let ended = |e: &Arc<AgentEvent>| matches!(e.kind, AgentEventKind::TurnEnded { .. });
    let settled: HashSet<&str> = events
        .iter()
        .filter_map(|e| match &e.kind {
            AgentEventKind::HintDelivered { id } | AgentEventKind::HintDropped { id } => {
                Some(id.as_str())
            }
            _ => None,
        })
        .collect();
    let (pending, mut shown): (Vec<_>, Vec<_>) = events
        .iter()
        .enumerate()
        .filter(|&(i, e)| {
            !(matches!(e.kind, AgentEventKind::TurnEnded { error: None, .. })
                && i > 0
                && ended(&events[i - 1]))
        })
        .filter(|(_, e)| {
            !matches!(&e.kind, AgentEventKind::Hint { id, .. } if settled.contains(id.as_str()))
        })
        .map(|(_, e)| e.clone())
        .partition(|e| matches!(e.kind, AgentEventKind::Hint { .. }));
    shown.extend(pending);
    shown
}

/// The words that ask the user something in the messages of `events`, by
/// the message's `seq`.
fn asked_quotes(events: &[Arc<AgentEvent>]) -> HashMap<u64, Vec<String>> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            AgentEventKind::Asks { text, quotes } => Some((*text, quotes.clone())),
            _ => None,
        })
        .collect()
}

/// The `seq` of the message that asked the user something last, unless
/// something came after it that settles that, or that the session needs
/// input for instead.
fn last_asking(events: &[Arc<AgentEvent>]) -> Option<u64> {
    events.iter().rev().find_map(|e| match &e.kind {
        AgentEventKind::Asks { text, .. } => Some(Some(*text)),
        AgentEventKind::Prompt(_)
        | AgentEventKind::HintDelivered { .. }
        | AgentEventKind::Landed(_)
        | AgentEventKind::WrapUpFailed(_) => Some(None),
        _ => None,
    })?
}

/// The `seq` of the message whose question still waits for the user.
fn open_question(
    session: Signal<AgentSession>,
    events: RwSignal<Vec<Arc<AgentEvent>>>,
) -> Memo<Option<u64>> {
    Memo::new(move |_| {
        session
            .with(needs_input)
            .then(|| events.with(|e| last_asking(e)))
            .flatten()
    })
}

/// How far below the top of what's visible in the pane "Show question" puts
/// the question.
const QUESTION_MARGIN: f64 = 24.0;

/// Where the visible part of a session's `pane` starts. The compact header
/// sticks to the pane's top and covers what scrolls under it.
fn visible_top(pane: &web_sys::Element) -> f64 {
    let top = pane.get_bounding_client_rect().top();
    pane.query_selector(".agent-header.compact")
        .ok()
        .flatten()
        .map_or(top, |h| h.get_bounding_client_rect().bottom().max(top))
}

/// A button in the footer that scrolls to the question that waits for the
/// user, while there is one and none of it is in view.
#[component]
fn ShowQuestion(
    session: Signal<AgentSession>,
    events: RwSignal<Vec<Arc<AgentEvent>>>,
) -> impl IntoView {
    let open = open_question(session, events);
    let place = NodeRef::<leptos::html::Div>::new();
    // The arrow towards the question, while none of it is in view.
    let away = RwSignal::new(None::<&'static str>);
    let main = StoredValue::new_local(None::<web_sys::Element>);
    // The marked words of the open question. None if its quotes weren't
    // found in the message.
    let marks = move || -> Vec<web_sys::Element> {
        let found = main
            .try_get_value()
            .flatten()
            .and_then(|m| m.query_selector_all(".turn-text.asks mark.asked").ok());
        let Some(found) = found else {
            return Vec::new();
        };
        (0..found.length())
            .filter_map(|i| found.item(i)?.dyn_into().ok())
            .collect()
    };
    let check = move || {
        let Some(Some(pane)) = main.try_get_value() else {
            return;
        };
        let marks = marks();
        // The footer covers the end of the pane.
        let top = visible_top(&pane);
        let bottom = place
            .try_get_untracked()
            .flatten()
            .and_then(|p| p.closest(".agent-footer").ok().flatten())
            .map_or(f64::INFINITY, |f| f.get_bounding_client_rect().top());
        let in_view = marks.iter().any(|m| {
            let r = m.get_bounding_client_rect();
            r.bottom() > top && r.top() < bottom
        });
        // The button scrolls to the first mark.
        let arrow = marks.first().filter(|_| !in_view).map(|m| {
            if m.get_bounding_client_rect().bottom() <= top {
                "↑"
            } else {
                "↓"
            }
        });
        if away.try_get_untracked().is_some_and(|a| a != arrow) {
            away.set(arrow);
        }
    };
    let on_scroll = StoredValue::new_local(Closure::<dyn FnMut()>::new(check));
    let sizes = StoredValue::new_local(None::<(web_sys::ResizeObserver, Closure<dyn FnMut()>)>);
    Effect::new(move |_| {
        open.track();
        let Some(el) = place.get() else { return };
        if main.with_value(Option::is_none) {
            let Some(pane) = el.closest(".main").ok().flatten() else {
                return;
            };
            on_scroll.with_value(|f| {
                let _ = pane.add_event_listener_with_callback("scroll", f.as_ref().unchecked_ref());
            });
            let on_size = Closure::<dyn FnMut()>::new(check);
            if let Ok(observer) = web_sys::ResizeObserver::new(on_size.as_ref().unchecked_ref()) {
                observer.observe(&pane);
                for part in [".agent-header", ".transcript", ".agent-footer"] {
                    if let Ok(Some(part)) = pane.query_selector(part) {
                        observer.observe(&part);
                    }
                }
                sizes.set_value(Some((observer, on_size)));
            }
            main.set_value(Some(pane));
        }
        // Once the transcript shows the change too.
        request_animation_frame(check);
    });
    on_cleanup(move || {
        sizes.try_with_value(|s| {
            if let Some((observer, _)) = s {
                observer.disconnect();
            }
        });
        if let Some(Some(pane)) = main.try_get_value() {
            on_scroll.try_with_value(|f| {
                let _ =
                    pane.remove_event_listener_with_callback("scroll", f.as_ref().unchecked_ref());
            });
        }
    });
    let show = move |_| {
        let (Some(pane), Some(first)) = (main.get_value(), marks().into_iter().next()) else {
            return;
        };
        let below = first.get_bounding_client_rect().top() - visible_top(&pane);
        pane.set_scroll_top(pane.scroll_top() + (below - QUESTION_MARGIN) as i32);
    };
    view! {
        <div class="show-question" node_ref=place>
            <Show when=move || open.get().is_some() && away.get().is_some()>
                <button on:click=show title="Scroll to what the agent asks you">
                    {move || away.get()}
                    " Show question"
                </button>
            </Show>
        </div>
    }
}

/// The hints in `events`, by id.
fn hints(events: &[Arc<AgentEvent>]) -> HashMap<String, Arc<AgentEvent>> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            AgentEventKind::Hint { id, .. } => Some((id.clone(), e.clone())),
            _ => None,
        })
        .collect()
}

/// A hint the user sent into a turn, `hint` being its `Hint` event, as
/// the transcript shows it: `label` says how it went, `at` is when.
fn hint_view(session: &str, hint: &AgentEvent, label: &'static str, at: Option<i64>) -> AnyView {
    let AgentEventKind::Hint {
        prompt,
        images,
        attachments,
        ..
    } = &hint.kind
    else {
        return ().into_any();
    };
    sent_view(session, label, prompt, images, attachments, at)
}

/// A prompt of the user's with its images and files, under `label`.
fn sent_view(
    session: &str,
    label: &'static str,
    prompt: &str,
    images: &[String],
    attachments: &[Attachment],
    at: Option<i64>,
) -> AnyView {
    view! {
        <div class="turn-msg turn-msg-user turn-hint">
            <span class="turn-hint-label">{label}</span>
            {(!prompt.trim().is_empty()).then(|| view! { <div class="turn-prompt">{prompt.to_owned()}</div> })}
            {(!images.is_empty()).then(|| view! {
                <div class="turn-images">
                    {images.iter().map(|name| {
                        let url = format!("/api/agents/{session}/images/{name}");
                        view! {
                            <a href=url.clone() target="_blank" rel="noopener">
                                <img src=url.clone() alt="Image sent with the message" />
                            </a>
                        }
                    }).collect_view()}
                </div>
            })}
            {(!attachments.is_empty()).then(|| view! {
                <div class="turn-files">
                    {attachments.iter().map(|f| {
                        let url = format!(
                            "/api/agents/{session}/attachments/{}/{}",
                            f.dir,
                            js_sys::encode_uri_component(&f.name),
                        );
                        view! {
                            <a class="file-chip" href=url download=f.name.clone() title="Download the file">
                                <span class="prompt-file-name">{f.name.clone()}</span>
                                <span class="prompt-file-status">{files::human_size(f.size)}</span>
                            </a>
                        }
                    }).collect_view()}
                </div>
            })}
            {turn_time(at)}
        </div>
    }
    .into_any()
}

/// The seqs of prompts whose images or files come in the next event, and
/// of images whose prompt's files do. A message's time goes under its
/// last piece, which is the images or the files there.
fn pieces_followed_by_more(events: &[Arc<AgentEvent>]) -> HashSet<u64> {
    events
        .iter()
        .zip(events.iter().skip(1))
        .filter(|(e, next)| {
            matches!(
                (&e.kind, &next.kind),
                (
                    AgentEventKind::Prompt(_),
                    AgentEventKind::Images(_) | AgentEventKind::Attachments(_),
                ) | (AgentEventKind::Images(_), AgentEventKind::Attachments(_))
            )
        })
        .filter_map(|(e, _)| e.seq)
        .collect()
}

/// The pieces of a `ToolResult` event's `kind`, when it is one.
fn tool_result(e: &AgentEvent) -> Option<(&str, bool, &[PatchHunk], &[String])> {
    let AgentEventKind::ToolResult {
        content,
        is_error,
        patch,
        images,
        ..
    } = &e.kind
    else {
        return None;
    };
    Some((content, *is_error, patch, images))
}

/// A duration in milliseconds as the page shows it: `42s` under a
/// minute, `1m 42s` under an hour, `1h 05m` past it.
fn elapsed(ms: i64) -> String {
    let secs = (ms / 1000).max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, secs % 3600 / 60)
    }
}

/// How long a finished tool call took, when it's worth showing: both ends
/// timed and ten seconds or more.
fn tool_duration(start: Option<i64>, end: Option<i64>) -> Option<i64> {
    let took = end? - start?;
    (took >= 10_000).then_some(took)
}

/// How the task of a tool call stands, for a task that went on after the
/// call's result came: one that runs in the background.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackgroundTask {
    /// Not over, as far as the transcript says. It only still runs while
    /// the turn's process does. `since` is when the task started, in Unix
    /// milliseconds: later than the call when that waited for an approval.
    Running { since: Option<i64> },
    /// Over; it ran from `since` to `at`, in Unix milliseconds.
    Ended {
        status: TaskStatus,
        since: Option<i64>,
        at: Option<i64>,
    },
    /// Its turn's process was over before the task reported an end.
    Lost,
}

/// The tasks that run, or ran, in the background, by their tool call's
/// id. A task that ends before its call's result is a foreground one,
/// such as a subagent the agent waits for, and isn't listed. A prompt
/// starts a new process, which the tasks of the one before don't outlive.
fn background_tasks(events: &[Arc<AgentEvent>]) -> HashMap<String, BackgroundTask> {
    // The tasks that haven't ended, with when each started.
    let mut started = HashMap::new();
    let mut results = HashSet::new();
    let mut tasks = HashMap::new();
    for e in events {
        match &e.kind {
            AgentEventKind::Prompt(_) => {
                started.clear();
                for task in tasks.values_mut() {
                    if matches!(task, BackgroundTask::Running { .. }) {
                        *task = BackgroundTask::Lost;
                    }
                }
            }
            AgentEventKind::TaskStarted { id, .. } => {
                started.insert(id.as_str(), e.at);
                if results.contains(id.as_str()) {
                    tasks.insert(id.clone(), BackgroundTask::Running { since: e.at });
                }
            }
            AgentEventKind::ToolResult { id, .. } => {
                results.insert(id.as_str());
                if let Some(since) = started.get(id.as_str()) {
                    tasks.insert(id.clone(), BackgroundTask::Running { since: *since });
                }
            }
            AgentEventKind::TaskEnded { id, status, .. } => {
                started.remove(id.as_str());
                if let Some(task) = tasks.get_mut(id)
                    && let BackgroundTask::Running { since } = *task
                {
                    *task = BackgroundTask::Ended {
                        status: *status,
                        since,
                        at: e.at,
                    };
                }
            }
            _ => {}
        }
    }
    tasks
}

/// The tool calls whose tasks still run in the background, oldest first,
/// each with when its task started.
fn running_in_background(events: &[Arc<AgentEvent>]) -> Vec<(Arc<AgentEvent>, Option<i64>)> {
    let tasks = background_tasks(events);
    events
        .iter()
        .filter_map(|e| match &e.kind {
            AgentEventKind::ToolUse {
                id, parent: None, ..
            } => match tasks.get(id) {
                Some(BackgroundTask::Running { since }) => Some((e.clone(), *since)),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Scrolls `id`'s element to the middle of what scrolls it, clear of
/// headers and footers that stick to the edges.
fn scroll_to_center(id: &str) {
    let Some(el) = document().get_element_by_id(id) else {
        return;
    };
    // Called by name, as the options' types aren't among the `web-sys`
    // features this crate builds.
    let options = js_sys::Object::new();
    let _ = js_sys::Reflect::set(&options, &"block".into(), &"center".into());
    if let Ok(scroll) = js_sys::Reflect::get(&el, &"scrollIntoView".into())
        && let Some(scroll) = scroll.dyn_ref::<js_sys::Function>()
    {
        let _ = scroll.call1(&el, &options);
    }
}

/// The id of a tool call's row in the transcript.
fn tool_row_id(tool: &str) -> String {
    format!("tool-{tool}")
}

/// What the activity bar shows the agent doing.
#[derive(Clone, Debug, PartialEq)]
enum Activity {
    /// A top-level tool call has no result yet; `more` counts the other
    /// unfinished calls.
    Tool {
        name: String,
        summary: String,
        since: Option<i64>,
        more: usize,
    },
    /// The newest event is a subagent's tool call.
    Subagent {
        name: String,
        summary: String,
        since: Option<i64>,
    },
    /// Text is streaming in.
    Writing { since: Option<i64> },
    /// Nothing else is going on.
    Thinking { since: Option<i64> },
}

/// Picks what the agent is doing from its transcript. `last_event` is the
/// newest stored event's time. `worktree` hides a redundant leading `cd`
/// into it in `Bash` summaries. Only calls since the latest prompt count
/// as the turn's; a subagent's calls never get results, so they can't be
/// unfinished `Tool`s. Task events aren't the agent's doing, so the
/// newest event is the newest other one.
fn current_activity(
    events: &[Arc<AgentEvent>],
    streaming: bool,
    last_event: Option<i64>,
    worktree: &str,
) -> Activity {
    let turn = events
        .iter()
        .rposition(|e| matches!(e.kind, AgentEventKind::Prompt(_)))
        .map(|i| i + 1)
        .unwrap_or(0);
    let results: Vec<&str> = events[turn..]
        .iter()
        .filter_map(|e| match &e.kind {
            AgentEventKind::ToolResult { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    let unfinished: Vec<&Arc<AgentEvent>> = events[turn..]
        .iter()
        .filter(|e| {
            matches!(&e.kind, AgentEventKind::ToolUse { id, parent: None, .. }
                if !results.contains(&id.as_str()))
        })
        .collect();
    let summary = |name: &str, input: &str| {
        tool_summary(
            name,
            &serde_json::from_str(input).unwrap_or_default(),
            Some(worktree),
        )
    };
    if let Some(e) = unfinished.last() {
        let AgentEventKind::ToolUse { name, input, .. } = &e.kind else {
            unreachable!()
        };
        return Activity::Tool {
            name: name.clone(),
            summary: summary(name, input),
            since: e.at,
            more: unfinished.len() - 1,
        };
    }
    if streaming {
        return Activity::Writing { since: last_event };
    }
    let mut newest = events.iter().rev().filter(|e| !e.kind.is_task());
    if let Some(e) = newest.clone().next()
        && let AgentEventKind::ToolUse {
            name,
            input,
            parent: Some(_),
            ..
        } = &e.kind
    {
        return Activity::Subagent {
            name: name.clone(),
            summary: summary(name, input),
            since: e.at,
        };
    }
    Activity::Thinking {
        since: newest.find_map(|e| e.at).or(last_event),
    }
}

/// The line above the composer that shows what the agent is doing, while
/// it works or waits for an approval or a background task. Everything it reads from the
/// transcript sits behind a memo, so the `now` tick only reformats the
/// times rather than rescanning it.
#[component]
fn ActivityBar(
    session: Signal<AgentSession>,
    events: RwSignal<Vec<Arc<AgentEvent>>>,
    streaming: RwSignal<String>,
    last_event: RwSignal<Option<i64>>,
    turn: Memo<Option<Arc<AgentEvent>>>,
    now: RwSignal<i64>,
) -> impl IntoView {
    // Whether text is streaming in; a delta alone doesn't recompute the
    // activity below.
    let streaming_text = Memo::new(move |_| streaming.with(|s| !s.is_empty()));
    // When the agent last did something; a task's start or end isn't that.
    let stored_at = Memo::new(move |_| {
        events.with(|e| {
            e.iter()
                .rev()
                .find(|e| !e.kind.is_task())
                .and_then(|e| e.at)
        })
    });
    let activity = Memo::new(move |_| {
        let worktree = session.with(|s| s.worktree.clone());
        events.with(|e| current_activity(e, streaming_text.get(), stored_at.get(), &worktree))
    });
    let approval_at = Memo::new(move |_| {
        events.with(|events| {
            events
                .iter()
                .rev()
                .find(|e| matches!(e.kind, AgentEventKind::ApprovalRequested { .. }))
                .and_then(|e| e.at)
        })
    });
    let turn_at = Signal::derive(move || turn.get().and_then(|e| e.at));
    let summary_choice = expect_context::<GlobalSettings>().tool_summaries;
    // The calls still running in the background: each one's id, what its
    // row says and when its task started.
    let background = Memo::new(move |_| {
        let worktree = session.with(|s| s.worktree.clone());
        let describe = summary_choice.get() == ToolSummaries::Description;
        events.with(|events| {
            running_in_background(events)
                .iter()
                .filter_map(|(e, since)| {
                    let AgentEventKind::ToolUse {
                        id, name, input, ..
                    } = &e.kind
                    else {
                        return None;
                    };
                    let value = serde_json::from_str(input).unwrap_or_default();
                    let summary = tool_summaries::description(name, &value)
                        .filter(|_| describe)
                        .map(str::to_owned)
                        .unwrap_or_else(|| tool_summary(name, &value, Some(&worktree)));
                    Some((id.clone(), format!("{name} {summary}"), *since))
                })
                .collect::<Vec<_>>()
        })
    });
    let answered_at = Memo::new(move |_| {
        events.with(|events| {
            events
                .iter()
                .rev()
                .find(|e| matches!(e.kind, AgentEventKind::TurnEnded { .. }))
                .and_then(|e| e.at)
        })
    });
    view! {
        {move || {
            match session.with(|s| s.status) {
                AgentStatus::Creating => {
                    view! {
                        <p class="activity">
                            <span class="spinner"></span>
                            "Creating worktree…"
                        </p>
                    }.into_any()
                }
                AgentStatus::AwaitingApproval => {
                    let waited = approval_at.get().map(|at| elapsed(now.get() - at));
                    view! {
                        <p class="activity attention">
                            "Waiting for your approval"
                            {waited.map(|d| format!(" · {d}"))}
                        </p>
                    }.into_any()
                }
                AgentStatus::Background => {
                    let title = "The agent has answered, and its process keeps running until a background task it started finishes. Stop ends the task too.";
                    let running = background.get();
                    // One task shows how long it has run, like its row;
                    // several, or none the backend named, how long the
                    // wait has been.
                    let since = match running.as_slice() {
                        [(_, _, at)] => *at,
                        _ => answered_at.get(),
                    };
                    let waited = since.map(|at| elapsed(now.get() - at));
                    let task = running.first().map(|(id, label, _)| {
                        let (text, hint) = match running.len() {
                            1 => (
                                format!("Waiting on {}", label.trim_end()),
                                "Show the tool call",
                            ),
                            n => (
                                format!("Waiting on {n} background tasks"),
                                "Show the oldest tool call",
                            ),
                        };
                        let row = tool_row_id(id);
                        view! {
                            <button type="button" class="link activity-task" title=hint on:click=move |_| scroll_to_center(&row)>{text}</button>
                        }
                    });
                    view! {
                        <p class="activity waiting" title=title>
                            {match task {
                                Some(task) => task.into_any(),
                                None => "Waiting on a background task".into_any(),
                            }}
                            {waited.map(|d| view! { <span class="activity-time">{format!("· {d}")}</span> })}
                        </p>
                    }.into_any()
                }
                AgentStatus::Running => {
                    let activity = activity.get();
                    let mut parts = Vec::new();
                    let since = match &activity {
                        Activity::Tool { name, summary, since, more } => {
                            let mut label = name.clone();
                            if !summary.is_empty() {
                                label = format!("{label} · {summary}");
                            }
                            if *more > 0 {
                                label = format!("{label} +{more} more");
                            }
                            parts.push(label);
                            *since
                        }
                        Activity::Subagent { name, summary, since } => {
                            let mut label = format!("Subagent · {name}");
                            if !summary.is_empty() {
                                label = format!("{label} · {summary}");
                            }
                            parts.push(label);
                            *since
                        }
                        Activity::Writing { since } => {
                            parts.push("Writing…".to_owned());
                            *since
                        }
                        Activity::Thinking { since } => {
                            parts.push("Thinking…".to_owned());
                            *since
                        }
                    };
                    if let Some(d) = since.map(|at| elapsed(now.get() - at)) {
                        parts.push(d);
                    }
                    if let Some(d) = turn_at.get().map(|at| elapsed(now.get() - at)) {
                        parts.push(format!("turn {d}"));
                    }
                    if let Some(ago) = last_event.get() {
                        let quiet = now.get() - ago;
                        if quiet >= 30_000 {
                            parts.push(format!("last event {} ago", elapsed(quiet)));
                        }
                    }
                    view! {
                        <p class="activity">
                            <span class="spinner"></span>
                            {parts.join(" · ")}
                        </p>
                    }.into_any()
                }
                _ => ().into_any(),
            }
        }}
    }
}

#[component]
fn Transcript(
    session: Signal<AgentSession>,
    events: RwSignal<Vec<Arc<AgentEvent>>>,
    streaming: RwSignal<String>,
    /// The thinking streaming in, kept apart from `streaming`.
    thinking_streaming: RwSignal<String>,
    /// Whether thinking shows at all.
    show_thinking: Signal<bool>,
    mode: RwSignal<PermissionMode>,
    model: RwSignal<String>,
    turn: Memo<Option<Arc<AgentEvent>>>,
    now: RwSignal<i64>,
) -> impl IntoView {
    let summary_choice = expect_context::<GlobalSettings>().tool_summaries;
    // Tool results and approval answers are shown with the event they
    // belong to. The map compares by pointer rather than by content, so a
    // rebuild doesn't re-read every result's text.
    let results = Memo::new_with_compare(
        move |_| {
            events.with(|events| {
                events
                    .iter()
                    .filter_map(|e| match &e.kind {
                        AgentEventKind::ToolResult { id, .. } => Some((id.clone(), e.clone())),
                        _ => None,
                    })
                    .collect::<HashMap<_, _>>()
            })
        },
        |prev, cur| match (prev, cur) {
            (None, None) => false,
            (Some(p), Some(c)) => {
                p.len() != c.len()
                    || c.iter()
                        .any(|(id, e)| p.get(id).is_none_or(|o| !Arc::ptr_eq(o, e)))
            }
            _ => true,
        },
    );
    // The handoffs the user asked for that are written, or failed.
    let handoffs_written = Memo::new(move |_| {
        events.with(|events| {
            events
                .iter()
                .filter_map(|e| match &e.kind {
                    AgentEventKind::HandoffProposed { id, .. }
                    | AgentEventKind::HandoffFailed { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect::<HashSet<_>>()
        })
    });
    let resolved = Memo::new(move |_| {
        events.with(|events| {
            events
                .iter()
                .filter_map(|e| match &e.kind {
                    AgentEventKind::ApprovalResolved {
                        id, allow, expired, ..
                    } => Some((id.clone(), Answer::of(*allow, *expired))),
                    _ => None,
                })
                .collect::<HashMap<_, _>>()
        })
    });
    // When each request was resolved, in Unix milliseconds.
    let resolved_at = Memo::new(move |_| {
        events.with(|events| {
            events
                .iter()
                .filter_map(|e| match &e.kind {
                    AgentEventKind::ApprovalResolved { id, .. } => Some((id.clone(), e.at?)),
                    _ => None,
                })
                .collect::<HashMap<_, _>>()
        })
    });
    // A prompt with images gets its time under the images, the last
    // piece of the message.
    let more_follows = Memo::new(move |_| events.with(|e| pieces_followed_by_more(e)));
    // The `AskUserQuestion` answers the user gave, by tool use id.
    let given_answers = Memo::new(move |_| {
        events.with(|events| {
            events
                .iter()
                .filter_map(|e| match &e.kind {
                    AgentEventKind::ApprovalResolved {
                        id,
                        answers: Some(answers),
                        ..
                    } => Some((id.clone(), answers.clone())),
                    _ => None,
                })
                .collect::<HashMap<_, _>>()
        })
    });
    // Calls with a row of their own carry the answer's mark, so a
    // resolved approval card with such a row doesn't render at all.
    let tool_rows = Memo::new(move |_| {
        events.with(|events| {
            events
                .iter()
                .filter_map(|e| match &e.kind {
                    AgentEventKind::ToolUse {
                        parent: None, id, ..
                    } => Some(id.clone()),
                    _ => None,
                })
                .collect::<HashSet<_>>()
        })
    });
    // The plan the last turn ended on, unanswered. Only it can still be
    // answered: once a server restart cuts the turn off, by starting a new
    // turn.
    let open_plan = Memo::new(move |_| {
        events.with(|events| {
            events.iter().fold(None, |plan, e| match &e.kind {
                AgentEventKind::ApprovalRequested { id, tool_name, .. }
                    if tool_name == "ExitPlanMode" =>
                {
                    Some(id.clone())
                }
                AgentEventKind::ApprovalResolved { id, .. } if plan.as_ref() == Some(id) => None,
                AgentEventKind::Prompt(_) => None,
                _ => plan,
            })
        })
    });
    // The calls whose tasks outlived their results.
    let tasks = Memo::new(move |_| events.with(|e| background_tasks(e)));
    let hints_by_id = Memo::new(move |_| events.with(|e| hints(e)));
    let quotes = Memo::new(move |_| events.with(|e| asked_quotes(e)));
    let open_question = open_question(session, events);
    // Calls from before the current turn that have no result belong to
    // interrupted turns, so they don't get a running timer.
    let turn_start = Signal::derive(move || turn.get().and_then(|e| e.seq));
    // The page may hear of a request before it refetches the status.
    let waiting = Signal::derive(move || {
        session.with(|s| {
            matches!(
                s.status,
                AgentStatus::Creating
                    | AgentStatus::Running
                    | AgentStatus::AwaitingApproval
                    | AgentStatus::Background
            )
        })
    });
    let (repo, id, unit, backend, worktree) = session.with_untracked(|s| {
        (
            s.repo.clone(),
            s.id.clone(),
            s.cost_unit,
            s.backend,
            s.worktree.clone(),
        )
    });
    let known = session_refs(id.clone());

    // Keeps the newest output in view, starting with the bottom of the
    // transcript, until the user scrolls up. Scrolling back down follows
    // it again. Whether to follow is decided by where the user scrolled
    // rather than by how far the bottom is, since replaying a long
    // transcript adds a lot of it at once.
    //
    // When the pane's height changes, as when the terminal panel opens
    // under it, it keeps its distance from the bottom rather than from
    // the top, so what was at the bottom stays in view.
    //
    // Content can also grow without a new event, as when the activity bar
    // shows in the sticky footer over the transcript's bottom once a
    // follow-up starts a turn, or an image loads. While following, any
    // change in the size of the transcript or the footer goes to the
    // bottom too.
    //
    // A hidden pane, like the PR page's collapsed Agents panel, has no
    // layout to scroll. When it is shown again it goes to the bottom if
    // following, else back to where the user left it.
    let end = NodeRef::<leptos::html::Div>::new();
    let follow = StoredValue::new(true);
    // Where the user last scrolled to, and the pane's height then. The
    // distance from the bottom is worked out when the height changes,
    // since content may have come in below without a scroll since. The
    // height is the last one while visible, since a hidden pane has none.
    let top = StoredValue::new(0);
    let height = StoredValue::new(0);
    let visible = StoredValue::new(false);
    let on_scroll = Closure::<dyn FnMut(web_sys::Event)>::new(move |e: web_sys::Event| {
        let Some(main) = e
            .current_target()
            .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
        else {
            return;
        };
        // A hidden pane reports a scroll position of 0, which must not
        // stop following or overwrite where the user scrolled to.
        if !visible.get_value() {
            return;
        }
        // A pane that grew can clamp its scroll position before the
        // resize observer restores the distance from the bottom.
        if main.client_height() != height.get_value() {
            return;
        }
        top.set_value(main.scroll_top());
        let below = main.scroll_height() - main.scroll_top() - main.client_height();
        follow.set_value(below < 40);
    });
    let on_scroll = StoredValue::new_local(on_scroll);
    let main = StoredValue::new_local(None::<web_sys::Element>);
    let resizes = StoredValue::new_local(None::<(web_sys::ResizeObserver, Closure<dyn FnMut()>)>);
    let grows = StoredValue::new_local(None::<(web_sys::ResizeObserver, Closure<dyn FnMut()>)>);
    Effect::new(move |_| {
        events.track();
        streaming.track();
        thinking_streaming.track();
        show_thinking.track();
        let Some(end) = end.get() else { return };
        let Some(el) = end.closest(".main").ok().flatten() else {
            return;
        };
        if main.with_value(Option::is_none) {
            on_scroll.with_value(|f| {
                let _ = el.add_event_listener_with_callback("scroll", f.as_ref().unchecked_ref());
            });
            main.set_value(Some(el.clone()));
            top.set_value(el.scroll_top());
            height.set_value(el.client_height());
            visible.set_value(el.client_height() > 0);
            let pane = el.clone();
            let on_resize = Closure::<dyn FnMut()>::new(move || {
                let h = pane.client_height();
                if h == 0 {
                    visible.set_value(false);
                    return;
                }
                let old = height.get_value();
                if h == old && visible.get_value() {
                    return;
                }
                height.set_value(h);
                visible.set_value(true);
                // Hiding a pane resets its scroll position, so the
                // distance from the bottom is restored even when the
                // height is unchanged.
                if follow.get_value() {
                    pane.set_scroll_top(pane.scroll_height());
                } else {
                    pane.set_scroll_top(top.get_value() - (h - old));
                }
            });
            if let Ok(observer) = web_sys::ResizeObserver::new(on_resize.as_ref().unchecked_ref()) {
                observer.observe(&el);
                resizes.set_value(Some((observer, on_resize)));
            }
            let pane = el.clone();
            let on_grow = Closure::<dyn FnMut()>::new(move || {
                if follow.get_value() && visible.get_value() {
                    pane.set_scroll_top(pane.scroll_height());
                }
            });
            if let Ok(observer) = web_sys::ResizeObserver::new(on_grow.as_ref().unchecked_ref()) {
                if let Some(transcript) = end.parent_element() {
                    observer.observe(&transcript);
                }
                if let Ok(Some(footer)) = el.query_selector(".agent-footer") {
                    observer.observe(&footer);
                }
                grows.set_value(Some((observer, on_grow)));
            }
        }
        if follow.get_value() {
            el.set_scroll_top(el.scroll_height());
        }
    });
    on_cleanup(move || {
        for observers in [resizes, grows] {
            observers.try_with_value(|r| {
                if let Some((observer, _)) = r {
                    observer.disconnect();
                }
            });
        }
        let Some(Some(m)) = main.try_get_value() else {
            return;
        };
        on_scroll.try_with_value(|f| {
            let _ = m.remove_event_listener_with_callback("scroll", f.as_ref().unchecked_ref());
        });
    });

    view! {
        <div class="transcript">
            <For
                each=move || events.with(|events| shown(events))
                key=|e| e.seq
                children=move |e| {
                    let repo = repo.clone();
                    let id = id.clone();
                    let at = e.at;
                    let seq = e.seq;
                    match &e.kind {
                        // A prompt can be only images.
                        AgentEventKind::Prompt(p) if p.trim().is_empty() => ().into_any(),
                        AgentEventKind::Prompt(p)
                        | AgentEventKind::ApprovalResolved { message: Some(p), .. } => {
                            let timed = move || !seq.is_some_and(|s| more_follows.with(|set| set.contains(&s)));
                            view! {
                                <div class="turn-msg turn-msg-user">
                                    <div class="turn-prompt">{p.clone()}</div>
                                    {move || turn_time(at.filter(|_| timed()))}
                                </div>
                            }.into_any()
                        }
                        AgentEventKind::Attachments(sent) => view! {
                            <div class="turn-msg turn-msg-user">
                                <div class="turn-files">
                                    {sent.iter().map(|f| {
                                        let url = format!(
                                            "/api/agents/{id}/attachments/{}/{}",
                                            f.dir,
                                            js_sys::encode_uri_component(&f.name),
                                        );
                                        view! {
                                            <a class="file-chip" href=url download=f.name.clone() title="Download the file">
                                                <span class="prompt-file-name">{f.name.clone()}</span>
                                                <span class="prompt-file-status">{files::human_size(f.size)}</span>
                                            </a>
                                        }
                                    }).collect_view()}
                                </div>
                                {turn_time(at)}
                            </div>
                        }.into_any(),
                        AgentEventKind::Images(names) => view! {
                            <div class="turn-msg turn-msg-user">
                                <div class="turn-images">
                                    {names.iter().map(|name| {
                                        let url = format!("/api/agents/{id}/images/{name}");
                                        view! {
                                            <a href=url.clone() target="_blank" rel="noopener">
                                                <img src=url.clone() alt="Image sent with the prompt" />
                                            </a>
                                        }
                                    }).collect_view()}
                                </div>
                                {move || turn_time(at.filter(|_| !seq.is_some_and(|s| more_follows.with(|set| set.contains(&s)))))}
                            </div>
                        }.into_any(),
                        AgentEventKind::Text(t) => {
                            let quotes = Memo::new(move |_| {
                                seq.and_then(|s| quotes.with(|q| q.get(&s).cloned()))
                                    .unwrap_or_default()
                            });
                            let asks = move || seq.is_some() && open_question.get() == seq;
                            view! {
                                <div class="turn-msg turn-msg-agent">
                                    <div
                                        class="turn-text markdown"
                                        class:asks=asks
                                        inner_html=quoted_markdown(t, &repo, known, quotes)
                                    ></div>
                                    {turn_time(at)}
                                </div>
                            }.into_any()
                        }
                        AgentEventKind::Thinking(t) => {
                            let html = linked_markdown(t, &repo, known);
                            view! {
                                {move || show_thinking.get().then(|| view! {
                                    <div class="turn-thinking">
                                        <span class="turn-thinking-label">"Thinking"</span>
                                        <div class="markdown" inner_html=html.clone()></div>
                                    </div>
                                })}
                            }.into_any()
                        }
                        AgentEventKind::ToolUse { parent: Some(_), .. } => ().into_any(),
                        AgentEventKind::ToolUse { id: tool, name, input, .. } => {
                            let value: serde_json::Value = serde_json::from_str(input).unwrap_or_default();
                            let summary = tool_summary(name, &value, Some(&worktree));
                            let title = summary_title(&value, &summary);
                            let description = tool_summaries::description(name, &value).map(str::to_owned);
                            let summary_view = move || match description.clone() {
                                Some(d) if summary_choice.get() == ToolSummaries::Description => {
                                    // Task and Agent summaries already are the
                                    // description, which needs no tooltip.
                                    let title = (!summary.is_empty() && summary != d)
                                        .then(|| summary.clone());
                                    view! { <span class="tool-description" title=title>{d}</span> }.into_any()
                                }
                                _ => view! { <code title=title.clone()>{summary.clone()}</code> }.into_any(),
                            };
                            let tool = tool.clone();
                            let approval_id = tool.clone();
                            let row_id = tool_row_id(&tool);
                            let task = Memo::new({
                                let tool = tool.clone();
                                move |_| tasks.with(|t| t.get(&tool).copied())
                            });
                            let result = Memo::new_with_compare(
                                move |_| results.with(|r| r.get(&tool).cloned()),
                                |prev, cur| match (prev, cur) {
                                    (Some(Some(p)), Some(Some(c))) => !Arc::ptr_eq(p, c),
                                    (Some(None), Some(None)) => false,
                                    _ => true,
                                },
                            );
                            let is_edit = edit_fragments(name, &value, &[]).is_some();
                            let body = {
                                let name = name.clone();
                                let input = input.clone();
                                move || {
                                    let patch = result.with(|r| {
                                        r.as_ref()
                                            .and_then(|e| tool_result(e))
                                            .map(|(_, _, p, _)| p.to_vec())
                                    });
                                    match edit_fragments(&name, &value, &patch.unwrap_or_default()) {
                                        Some((path, fragments)) => view! { <EditDiff path=path fragments=fragments /> }.into_any(),
                                        None => view! { <ToolInput name=name.clone() input=input.clone() /> }.into_any(),
                                    }
                                }
                            };
                            view! {
                                <details class="tool" id=row_id>
                                    <summary>
                                        {move || {
                                            let done = result.with(|r| {
                                                r.as_ref().map(|e| {
                                                    tool_result(e)
                                                        .map(|(_, is_error, _, _)| is_error)
                                                })
                                            });
                                            // The call returned, but what it
                                            // started may still run, and says
                                            // itself how it went.
                                            if done.is_some() && let Some(task) = task.get() {
                                                let (class, label) = match task {
                                                    BackgroundTask::Running { .. } if waiting.get() => {
                                                        return view! {
                                                            <span class="spinner background" role="img" aria-label="Running in background" title="Running in background"></span>
                                                        }
                                                        .into_any();
                                                    }
                                                    BackgroundTask::Running { .. } | BackgroundTask::Lost => ("interrupted", "Interrupted"),
                                                    BackgroundTask::Ended { status: TaskStatus::Completed, .. } => ("ok", "Succeeded"),
                                                    BackgroundTask::Ended { status: TaskStatus::Failed, .. } => ("error", "Failed"),
                                                    BackgroundTask::Ended { status: TaskStatus::Stopped, .. } => ("interrupted", "Stopped"),
                                                };
                                                return view! {
                                                    <span class=format!("tool-status {class}") role="img" aria-label=label title=label></span>
                                                }
                                                .into_any();
                                            }
                                            // Still running, in this turn: a
                                            // spinner. Done or interrupted: a
                                            // dot in the same spot.
                                            match done {
                                                None if waiting.get()
                                                    && turn_start
                                                        .get()
                                                        .is_none_or(|t| {
                                                            seq.is_some_and(|s| s > t)
                                                        }) =>
                                                {
                                                    view! { <span class="spinner"></span> }
                                                        .into_any()
                                                }
                                                None => view! {
                                                    <span class="tool-status interrupted" role="img" aria-label="Interrupted" title="Interrupted"></span>
                                                }
                                                .into_any(),
                                                Some(Some(true)) => view! {
                                                    <span class="tool-status error" role="img" aria-label="Failed" title="Failed"></span>
                                                }
                                                .into_any(),
                                                Some(_) => view! {
                                                    <span class="tool-status ok" role="img" aria-label="Succeeded" title="Succeeded"></span>
                                                }
                                                .into_any(),
                                            }
                                        }}
                                        " " <span class="tool-name">{name.clone()}</span>
                                        " " {summary_view}
                                        {move || {
                                            resolved.with(|r| r.get(&approval_id).copied()).map(|allow| {
                                                let (class, label, mark) = match allow {
                                                    Answer::Allowed => ("allowed", "Allowed", "✓"),
                                                    Answer::Denied => ("denied", "Denied", "✗"),
                                                    Answer::Expired => ("expired", "Expired", "–"),
                                                };
                                                view! {
                                                    " " <span class=format!("approval-mark {class}") role="img" aria-label=label title=label>{mark}</span>
                                                }
                                            })
                                        }}
                                        {move || {
                                            let done = result.with(|r| {
                                                r.as_ref().map(|e| {
                                                    (
                                                        tool_result(e)
                                                            .map(|(_, is_error, _, _)| is_error),
                                                        e.at,
                                                    )
                                                })
                                            });
                                            // A background task's time runs
                                            // from the task's start, not the
                                            // call's, to its end.
                                            if done.is_some() && let Some(task) = task.get() {
                                                let took = match task {
                                                    BackgroundTask::Running { since } if waiting.get() => {
                                                        since.map(|at| now.get() - at)
                                                    }
                                                    BackgroundTask::Ended { since, at: Some(end), .. } => {
                                                        since.map(|at| end - at)
                                                    }
                                                    _ => None,
                                                };
                                                return view! {
                                                    <span class="muted tool-background">
                                                        " · background"
                                                        {took.map(|d| format!(" · {}", elapsed(d)))}
                                                    </span>
                                                }
                                                .into_any();
                                            }
                                            match done {
                                                // For a running call, how long it
                                                // has taken when the call is timed.
                                                None if waiting.get()
                                                    && turn_start
                                                        .get()
                                                        .is_none_or(|t| {
                                                            seq.is_some_and(|s| s > t)
                                                        }) =>
                                                {
                                                    at.map(|at| view! {
                                                        <span class="muted">" "{elapsed(now.get() - at)}</span>
                                                    })
                                                    .into_any()
                                                }
                                                None => ().into_any(),
                                                Some((_, result_at)) => tool_duration(at, result_at)
                                                    .map(|d| view! {
                                                        <span class="muted">" · "{elapsed(d)}</span>
                                                    })
                                                    .into_any(),
                                            }
                                        }}
                                    </summary>
                                    {body}
                                    // A successful edit's result only repeats the diff.
                                    {move || result.with(|r| r.as_ref()
                                        .and_then(|e| tool_result(e))
                                        .filter(|(_, is_error, _, _)| *is_error || !is_edit)
                                        .map(|(content, is_error, _, _)| view! {
                                            <pre class="tool-result" class:error=is_error>{content.to_owned()}</pre>
                                        }))}
                                </details>
                                // Outside the details, so that screenshots show without
                                // opening the tool call.
                                {move || {
                                    let images = result.with(|r| {
                                        r.as_ref()
                                            .and_then(|e| tool_result(e))
                                            .map(|(_, _, _, i)| i.to_vec())
                                    });
                                    images.unwrap_or_default().into_iter().map(|image| view! {
                                        <TranscriptImage id=image caption=None />
                                    }).collect_view()
                                }}
                            }.into_any()
                        }
                        AgentEventKind::Image { id: image, caption } => view! {
                            <TranscriptImage id=image.clone() caption=caption.clone() />
                        }.into_any(),
                        AgentEventKind::ApprovalRequested { id: tool, tool_name, input, .. } if tool_name == "ExitPlanMode" => {
                            let value: serde_json::Value = serde_json::from_str(input).unwrap_or_default();
                            let plan = value["plan"].as_str().unwrap_or_default();
                            let open = {
                                let tool = tool.clone();
                                Signal::derive(move || open_plan.with(|p| p.as_ref() == Some(&tool)))
                            };
                            view! {
                                <PlanCard
                                    agent=id
                                    tool=tool.clone()
                                    plan=Signal::derive(linked_markdown(plan, &repo, known))
                                    backend=backend
                                    asked=at
                                    resolved=resolved
                                    resolved_at=resolved_at
                                    open=open
                                    waiting=waiting
                                    mode=mode
                                    model=model
                                />
                            }.into_any()
                        }
                        AgentEventKind::ApprovalRequested { id: tool, tool_name, input, .. } if tool_name == "AskUserQuestion" => {
                            let questions = serde_json::from_str::<Questions>(input)
                                .map(|q| q.questions)
                                .unwrap_or_default();
                            view! {
                                <QuestionCard
                                    agent=id
                                    tool=tool.clone()
                                    backend=backend
                                    repo=repo.clone()
                                    known=known
                                    questions=questions
                                    asked=at
                                    resolved=resolved
                                    resolved_at=resolved_at
                                    answers=given_answers
                                    waiting=waiting
                                />
                            }.into_any()
                        }
                        AgentEventKind::ApprovalRequested { id: tool, tool_name, input, .. } if tool_name == "handoff" => view! {
                            <HandoffCard
                                agent=id
                                tool=tool.clone()
                                input=input.clone()
                                resolved=resolved
                                waiting=waiting
                            />
                        }.into_any(),
                        AgentEventKind::HandoffRequested { id: request, instruction } => {
                            let request = request.clone();
                            let writing = Signal::derive(move || {
                                !handoffs_written.with(|w| w.contains(&request))
                            });
                            let instruction = instruction.clone();
                            view! {
                                <p class="turn-end handoff-requested" class:writing=writing>
                                    {move || if writing.get() { "Writing a handoff…" } else { "Asked for a handoff" }}
                                    {(!instruction.is_empty()).then(|| view! {
                                        ": " <span class="handoff-instruction">{instruction.clone()}</span>
                                    })}
                                </p>
                            }.into_any()
                        }
                        AgentEventKind::HandoffProposed { id: proposal, input } => view! {
                            <HandoffCard
                                agent=id
                                tool=proposal.clone()
                                input=input.clone()
                                resolved=resolved
                                waiting=waiting
                                by_user=true
                            />
                        }.into_any(),
                        AgentEventKind::HandoffFailed { error, .. } => view! {
                            <p class="turn-end error handoff-failed">
                                {format!("Writing the handoff failed: {error}")}
                            </p>
                        }.into_any(),
                        AgentEventKind::ModeChanged(m) => view! {
                            <p class="turn-end mode-changed">
                                {format!(
                                    "{} switched to {}.",
                                    backend.agent_name(),
                                    backend.mode_label(m.as_str()).unwrap_or(m.as_str()),
                                )}
                            </p>
                        }.into_any(),
                        AgentEventKind::HandedOff { id: child, title } => {
                            let name = listed_name(child.clone());
                            // A session that's gone keeps the title it had.
                            let title = title.clone();
                            view! {
                                <p class="turn-end handed-off">
                                    "Handed off to "
                                    <a href=agent_hash(child)>
                                        {move || name.get().unwrap_or_else(|| title.clone())}
                                    </a>
                                </p>
                            }.into_any()
                        }
                        AgentEventKind::ApprovalRequested { id: tool, tool_name, input, options } => {
                            let value = serde_json::from_str(input).unwrap_or_default();
                            let summary = tool_summary(tool_name, &value, Some(&worktree));
                            let title = summary_title(&value, &summary);
                            let diff = edit_fragments(tool_name, &value, &[]);
                            let note = diff.as_ref().and_then(|_| edit_note(&value));
                            let on_row = {
                                let tool = tool.clone();
                                Signal::derive(move || tool_rows.with(|t| t.contains(&tool)))
                            };
                            view! {
                                <ApprovalCard
                                    agent=id
                                    tool=tool.clone()
                                    backend=backend
                                    tool_name=tool_name.clone()
                                    summary=summary
                                    title=title
                                    input=input.clone()
                                    diff=diff
                                    note=note
                                    options=options.clone()
                                    resolved=resolved
                                    on_row=on_row
                                    waiting=waiting
                                />
                            }.into_any()
                        }
                        AgentEventKind::TurnEnded { error: Some(e), .. } => view! {
                            <p class="turn-end error">{format!("The turn ended: {e}")}</p>
                        }.into_any(),
                        AgentEventKind::TurnEnded { error: None, cost: c } => view! {
                            <p class="turn-end muted">{format!("Done · {}", cost(c.unwrap_or_default(), unit))}</p>
                        }.into_any(),
                        AgentEventKind::Error(e) => view! {
                            <pre class="turn-error">{e.clone()}</pre>
                        }.into_any(),
                        AgentEventKind::Landed(Landed::Checkout { sha }) => view! {
                            <p class="turn-end wrapped-up">
                                "Merged into the checkout at " <code>{sha.clone()}</code>
                            </p>
                        }.into_any(),
                        AgentEventKind::Landed(landed) => {
                            let links = landed
                                .prs()
                                .into_iter()
                                .enumerate()
                                .map(|(i, pr)| {
                                    // A session in no repository has no in-app page for its PR.
                                    let hash = (repo != GENERAL).then(|| {
                                        hash_for(&PrKey {
                                            repo: repo.clone(),
                                            number: pr.number,
                                        })
                                    });
                                    view! {
                                        {(i > 0).then_some(", ")}
                                        {match hash {
                                            Some(hash) => view! {
                                                <a href=hash>{format!("PR #{}", pr.number)}</a>
                                                <GithubLink url=pr.url.clone() />
                                            }
                                            .into_any(),
                                            None => view! {
                                                <a href=pr.url.clone() target="_blank" rel="noopener noreferrer">
                                                    {format!("PR #{}", pr.number)}
                                                </a>
                                            }
                                            .into_any(),
                                        }}
                                    }
                                })
                                .collect_view();
                            view! { <p class="turn-end wrapped-up">"Opened " {links}</p> }
                                .into_any()
                        }
                        AgentEventKind::WrapUpFailed(e) => view! {
                            <pre class="turn-error">{format!("Couldn't wrap up: {e}")}</pre>
                        }.into_any(),
                        AgentEventKind::TerminalOnly => {
                            let joined = move || events.with(|events| {
                                events.iter().any(|e| matches!(e.kind, AgentEventKind::Prompt(_)))
                            });
                            view! {
                                <p class="turn-end terminal-only">
                                    {move || if joined() {
                                        "Started without an agent."
                                    } else {
                                        "No agent yet. Send a message to start one in this worktree."
                                    }}
                                </p>
                            }.into_any()
                        }
                        AgentEventKind::Hint { .. } => {
                            hint_view(&id, &e, "Hint · waiting for the agent", at)
                        }
                        AgentEventKind::HintDelivered { id: hint }
                        | AgentEventKind::HintDropped { id: hint } => {
                            let label = if matches!(e.kind, AgentEventKind::HintDelivered { .. }) {
                                "Hint"
                            } else {
                                "Hint · not delivered"
                            };
                            match hints_by_id.with(|h| h.get(hint).cloned()) {
                                Some(sent) => hint_view(&id, &sent, label, at),
                                None => ().into_any(),
                            }
                        }
                        AgentEventKind::ToolResult { .. }
                        | AgentEventKind::TaskStarted { .. }
                        | AgentEventKind::TaskEnded { .. }
                        | AgentEventKind::ApprovalResolved { .. }
                        | AgentEventKind::TextDelta(_)
                        | AgentEventKind::ThinkingDelta(_)
                        | AgentEventKind::Usage { .. }
                        | AgentEventKind::Model(_)
                        | AgentEventKind::Asks { .. }
                        | AgentEventKind::FollowUps(_) => ().into_any(),
                    }
                }
            />
            {move || {
                let thinking = thinking_streaming.get();
                (show_thinking.get() && !thinking.is_empty()).then(|| view! {
                    <div class="turn-thinking streaming">
                        <span class="turn-thinking-label">"Thinking"</span>
                        {thinking}
                    </div>
                })
            }}
            {move || {
                let text = streaming.get();
                (!text.is_empty()).then(|| view! { <div class="turn-text streaming">{text}</div> })
            }}
            <div node_ref=end></div>
        </div>
    }
}

/// An image in the transcript, which opens at full size in a new tab.
#[component]
fn TranscriptImage(id: String, caption: Option<String>) -> impl IntoView {
    let src = format!("/api/images/{id}");
    view! {
        <figure class="turn-image">
            <a href=src.clone() target="_blank">
                <img src=src.clone() alt=caption.clone().unwrap_or_default() loading="lazy" />
            </a>
            {caption.map(|c| view! { <figcaption>{c}</figcaption> })}
        </figure>
    }
}

/// Sends the user's answer to a permission request.
fn send_approval(
    agent: String,
    approval: Approval,
    busy: RwSignal<bool>,
    error: RwSignal<Option<String>>,
) {
    busy.set(true);
    error.set(None);
    spawn_local(async move {
        if let Err(e) = api::approve(&agent, &approval).await {
            error.set(Some(e));
        }
        busy.set(false);
    });
}

/// How a permission request ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    Allowed,
    Denied,
    /// Nobody answered before the agent stopped waiting.
    Expired,
}

impl Answer {
    fn of(allow: bool, expired: bool) -> Answer {
        match (allow, expired) {
            (_, true) => Answer::Expired,
            (true, false) => Answer::Allowed,
            (false, false) => Answer::Denied,
        }
    }
}

/// `ExitPlanMode`: Claude's plan, to approve or to send back with
/// feedback.
#[component]
fn PlanCard(
    agent: String,
    tool: String,
    /// The plan as HTML.
    plan: Signal<String>,
    /// The session's backend, for the modes the turn can go on in.
    backend: AgentBackend,
    /// When the agent asked, in Unix milliseconds.
    asked: Option<i64>,
    resolved: Memo<HashMap<String, Answer>>,
    /// When each request was resolved, in Unix milliseconds.
    resolved_at: Memo<HashMap<String, i64>>,
    /// Whether this is the plan the last turn ended on, still unanswered.
    open: Signal<bool>,
    waiting: Signal<bool>,
    /// The composer's mode, which moves on from planning with an approval.
    mode: RwSignal<PermissionMode>,
    /// The composer's model, for the turn that answers a stranded plan.
    model: RwSignal<String>,
) -> impl IntoView {
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let feedback = RwSignal::new(String::new());
    let feedback_box = NodeRef::<leptos::html::Textarea>::new();
    let dictation = Dictation::new(feedback, feedback_box);
    // The mode the backend prefers the turn to go on in.
    let then = RwSignal::new(PermissionMode::new(backend.plan_default_mode()));
    let name = StoredValue::new(tool.clone());
    let state = {
        let tool = tool.clone();
        Signal::derive(move || resolved.with(|r| r.get(&tool).map(|a| *a == Answer::Allowed)))
    };
    let answer = move |allow: bool| {
        let message = Some(feedback.get_untracked()).filter(|f| !f.trim().is_empty());
        let next = if allow {
            then.get_untracked()
        } else {
            PermissionMode::plan()
        };
        if allow && mode.get_untracked() == PermissionMode::plan() {
            mode.set(next.clone());
        }
        if waiting.get_untracked() {
            // Without feedback the server tells Claude to keep planning.
            let approval = Approval {
                id: tool.clone(),
                allow,
                message,
                mode: allow.then_some(next),
                option: None,
                answers: None,
                handoff: None,
            };
            send_approval(agent.clone(), approval, busy, error);
            return;
        }
        // The turn that asked is gone, so the answer starts a new one.
        let prompt = grenadine_core::api::plan_answer(allow, message.as_deref());
        let (agent, model) = (agent.clone(), model_arg(model));
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            if let Err(e) =
                api::send_agent_message(&agent, prompt, Vec::new(), Vec::new(), next, model, true)
                    .await
            {
                error.set(Some(e));
            }
            busy.set(false);
        });
    };
    let answer = StoredValue::new(answer);
    let ended =
        Signal::derive(move || resolved_at.with(|r| name.with_value(|n| r.get(n).copied())));
    // An expired request's time can be the server's restart, long after
    // the agent stopped waiting.
    let outcome = Signal::derive(move || {
        match resolved.with(|r| name.with_value(|n| r.get(n).copied()))? {
            Answer::Allowed => Some("Approved"),
            Answer::Denied => Some("Sent back"),
            Answer::Expired => None,
        }
    });
    let pending = Memo::new(move |_| state.get().is_none() && open.get());
    let pending = move || pending.get();
    view! {
        <div class="approval plan" class:pending=pending>
            <p>
                {move || match state.get() {
                    Some(true) => "Plan approved".to_owned(),
                    Some(false) => "Plan sent back".to_owned(),
                    None if !open.get() => "Unanswered plan".to_owned(),
                    None if waiting.get() => format!("{}'s plan is waiting for your approval", backend.agent_name()),
                    None => "The turn ended before the plan was answered. Answering it continues the session.".to_owned(),
                }}
            </p>
            <div class="plan-text markdown" inner_html=move || plan.get()></div>
            {move || pending().then(|| {
                // The recording goes with the box, or it would go on with
                // no Stop when the plan is answered elsewhere.
                dictation.end_with_box();
                view! {
                <textarea
                    node_ref=feedback_box
                    class="plan-feedback"
                    class:dictating=move || dictation.busy()
                    prop:readOnly=move || dictation.busy()
                    rows="2"
                    aria-label="Feedback"
                    placeholder=format!("Anything to add? {} gets this with your approval, or when it keeps planning.", backend.agent_name())
                    prop:value=move || feedback.get()
                    on:input=move |ev| feedback.set(event_target_value(&ev))
                ></textarea>
                <DictationLine dictation=dictation />
                <div class="form-buttons">
                    <label>"Then " <ModeSelect mode=then backend=Signal::stored(backend) after_plan=true label="After the plan" /></label>
                    <button class="primary" disabled=move || busy.get() || dictation.busy() on:click=move |_| answer.with_value(|a| a(true))>"Approve plan"</button>
                    <button disabled=move || busy.get() || dictation.busy() on:click=move |_| answer.with_value(|a| a(false))>"Keep planning"</button>
                    <RecordButton dictation=dictation />
                </div>
                }
            })}
            {move || error.get().map(|e| view! { <p class="error">{e}</p> })}
            <AskTimes asked=asked ended=ended outcome=outcome />
        </div>
    }
}

/// `AskUserQuestion`'s input.
#[derive(Deserialize)]
struct Questions {
    questions: Vec<Question>,
}

#[derive(Clone, Deserialize)]
struct Question {
    question: String,
    /// A short label for the question.
    #[serde(default)]
    header: String,
    #[serde(default)]
    options: Vec<QuestionOption>,
    #[serde(default, rename = "multiSelect", alias = "multi_select")]
    multi_select: bool,
}

#[derive(Clone, Deserialize)]
struct QuestionOption {
    label: String,
    #[serde(default)]
    description: String,
}

/// A question's title, its first line, and the Markdown after it, if any.
fn question_parts(question: &str) -> (&str, Option<&str>) {
    let (title, body) = question.split_once('\n').unwrap_or((question, ""));
    let body = body.trim();
    (title.trim(), (!body.is_empty()).then_some(body))
}

/// The answer to a question: the picked options in their order, then
/// whatever the user wrote.
fn answer_values(q: &Question, picked: &[String], other: &str) -> Vec<String> {
    q.options
        .iter()
        .map(|o| o.label.as_str())
        .filter(|l| picked.iter().any(|p| p == l))
        .chain(Some(other.trim()).filter(|o| !o.is_empty()))
        .map(str::to_owned)
        .collect()
}

/// `AskUserQuestion`: Claude's questions with their options and room for
/// another answer.
#[component]
fn QuestionCard(
    agent: String,
    tool: String,
    /// The session's backend, for what the card calls the agent.
    backend: AgentBackend,
    /// The session's repository, for links in a question's Markdown.
    repo: String,
    /// The sessions a question may refer to.
    known: Memo<Vec<SessionRef>>,
    questions: Vec<Question>,
    /// When the agent asked, in Unix milliseconds.
    asked: Option<i64>,
    resolved: Memo<HashMap<String, Answer>>,
    /// When each request was resolved, in Unix milliseconds.
    resolved_at: Memo<HashMap<String, i64>>,
    /// The answers the user gave, by tool use id.
    answers: Memo<HashMap<String, BTreeMap<String, Vec<String>>>>,
    waiting: Signal<bool>,
) -> impl IntoView {
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    // The options picked and the text written for each question, kept in
    // local storage until the question is resolved.
    let key = StoredValue::new(question_draft_key(&agent, &tool));
    let picks: Vec<(RwSignal<Vec<String>>, RwSignal<String>)> =
        load_question_draft(&key.get_value(), &questions)
            .into_iter()
            .map(|d| (RwSignal::new(d.picked), RwSignal::new(d.other)))
            .collect();
    let questions = StoredValue::new(questions);
    let picks = StoredValue::new(picks);
    let collect_answers = move || {
        questions.with_value(|qs| {
            picks.with_value(|ps| {
                qs.iter()
                    .zip(ps)
                    .map(|(q, (picked, other))| {
                        let answer = picked.with(|p| other.with(|o| answer_values(q, p, o)));
                        (q.question.clone(), answer)
                    })
                    .collect::<BTreeMap<_, _>>()
            })
        })
    };
    let complete = move || collect_answers().values().all(|a| !a.is_empty());
    let answer = {
        let tool = tool.clone();
        move |allow: bool| {
            let approval = Approval {
                id: tool.clone(),
                allow,
                message: None,
                mode: None,
                option: None,
                answers: allow.then(collect_answers),
                handoff: None,
            };
            send_approval(agent.clone(), approval, busy, error);
        }
    };
    let skip = answer.clone();
    let name = StoredValue::new(tool.clone());
    let state =
        Signal::derive(move || resolved.with(|r| r.get(&tool).map(|a| *a == Answer::Allowed)));
    let ended =
        Signal::derive(move || resolved_at.with(|r| name.with_value(|n| r.get(n).copied())));
    // An expired request's time can be the server's restart, long after
    // the agent stopped waiting.
    let outcome = Signal::derive(move || {
        match resolved.with(|r| name.with_value(|n| r.get(n).copied()))? {
            Answer::Allowed => Some("Answered"),
            Answer::Denied => Some("Closed"),
            Answer::Expired => None,
        }
    });
    let pending = move || state.get().is_none() && waiting.get();
    // Keeps what's picked and written while the form is shown, and drops
    // it otherwise: once the question is answered or skipped, here or
    // elsewhere, or once nobody waits for an answer any more, e.g. after
    // the session stopped (the server then expires the question). The
    // picks stay in memory, so a status that's only late to say the
    // session waits stores them again once it does.
    Effect::new(move |_| {
        let draft: Vec<QuestionDraft> = picks.with_value(|ps| {
            ps.iter()
                .map(|(picked, other)| QuestionDraft {
                    picked: picked.get(),
                    other: other.get(),
                })
                .collect()
        });
        let Some(s) = storage() else { return };
        let key = key.get_value();
        let _ = if !pending() || draft.iter().all(QuestionDraft::is_empty) {
            s.remove_item(&key)
        } else {
            match serde_json::to_string(&draft) {
                Ok(v) => s.set_item(&key, &v),
                Err(_) => Ok(()),
            }
        };
    });
    view! {
        <div class="approval questions" class:pending=pending>
            <p>
                {move || match state.get() {
                    Some(true) => "Answered".to_owned(),
                    Some(false) => "Not answered".to_owned(),
                    None if waiting.get() => format!("{} asks", backend.agent_name()),
                    None => "Unanswered".to_owned(),
                }}
            </p>
            {move || if pending() {
                let (answer, skip) = (answer.clone(), skip.clone());
                let fields = questions.get_value().into_iter().zip(picks.get_value()).enumerate().map(|(i, (q, (picked, other)))| {
                    let group = format!("{}-{i}", name.get_value());
                    let multi = q.multi_select;
                    let options = q.options.into_iter().map(|o| {
                        let label = StoredValue::new(o.label.clone());
                        let checked = move || picked.with(|p| label.with_value(|l| p.contains(l)));
                        let toggle = move |_| {
                            let label = label.get_value();
                            if multi {
                                picked.update(|p| match p.iter().position(|l| *l == label) {
                                    Some(i) => {
                                        p.remove(i);
                                    }
                                    None => p.push(label),
                                });
                            } else {
                                picked.set(vec![label]);
                                other.set(String::new());
                            }
                        };
                        view! {
                            <label class="question-option">
                                <input
                                    type=if multi { "checkbox" } else { "radio" }
                                    name=group.clone()
                                    prop:checked=checked
                                    on:change=toggle
                                />
                                " " <span inner_html=linked_text(&o.label, known)></span>
                                {(!o.description.is_empty()).then(|| view! {
                                    <span class="muted" inner_html=linked_text(&format!(" – {}", o.description), known)></span>
                                })}
                            </label>
                        }
                    }).collect_view();
                    let (title, body) = question_parts(&q.question);
                    let body = body.map(|b| linked_markdown(b, &repo, known));
                    view! {
                        <fieldset class="question">
                            <legend>
                                {(!q.header.is_empty()).then(|| view! { <span class="badge">{q.header}</span> " " })}
                                <span inner_html=linked_text(title, known)></span>
                            </legend>
                            {body.map(|html| view! {
                                <div class="question-body markdown" inner_html=html></div>
                            })}
                            {options}
                            <input
                                type="text"
                                class="question-other"
                                placeholder="Something else…"
                                aria-label="Something else"
                                prop:value=move || other.get()
                                on:input=move |ev| {
                                    let text = event_target_value(&ev);
                                    // A single answer is either an option or the text.
                                    if !multi && !text.trim().is_empty() {
                                        picked.set(Vec::new());
                                    }
                                    other.set(text);
                                }
                            />
                        </fieldset>
                    }
                }).collect_view();
                view! {
                    <form on:submit=move |ev| {
                        ev.prevent_default();
                        answer(true);
                    }>
                        {fields}
                        <div class="form-buttons">
                            <button type="submit" class="primary" disabled=move || busy.get() || !complete()>"Answer"</button>
                            <button type="button" disabled=move || busy.get() on:click=move |_| skip(false)>"Skip"</button>
                        </div>
                    </form>
                }.into_any()
            } else {
                questions.with_value(|qs| qs.iter().map(|q| {
                    let (title, body) = question_parts(&q.question);
                    let body = body.map(|b| linked_markdown(b, &repo, known));
                    let given = answers.with(|a| {
                        a.get(&name.get_value())
                            .and_then(|m| m.get(&q.question))
                            .cloned()
                    });
                    view! {
                        <p class="muted" inner_html=linked_text(title, known)></p>
                        {body.map(|html| view! {
                            <div class="question-body markdown" inner_html=html></div>
                        })}
                        {given.filter(|v| !v.is_empty()).map(|v| view! {
                            <p class="question-answer"><strong inner_html=linked_text(&v.join(", "), known)></strong></p>
                        })}
                    }
                }).collect_view()).into_any()
            }}
            {move || error.get().map(|e| view! { <p class="error">{e}</p> })}
            <AskTimes asked=asked ended=ended outcome=outcome />
        </div>
    }
}

/// A handoff proposal, the agent's `handoff` request or one written for
/// the user: the session it proposes to start, in a `NewSession` form
/// the user can change it in before starting it, or decline it.
#[component]
fn HandoffCard(
    agent: String,
    tool: String,
    /// The proposal, a `NewAgent` as JSON.
    input: String,
    resolved: Memo<HashMap<String, Answer>>,
    /// Whether the backend is running and so may wait for an answer;
    /// an agent's requests from before a restart stay unanswered.
    waiting: Signal<bool>,
    /// Whether the user asked for the handoff: no agent waits for the
    /// answer, so the proposal stays open until it's answered.
    #[prop(optional)]
    by_user: bool,
) -> impl IntoView {
    let drafts = expect_context::<Drafts>();
    let draft = drafts::handoff_id(&tool);
    let proposal = serde_json::from_str::<NewAgent>(&input).ok();
    let state = {
        let tool = tool.clone();
        Signal::derive(move || resolved.with(|r| r.get(&tool).copied()))
    };
    // Only whether the form shows, so that it isn't rebuilt, losing what
    // the user typed, whenever something else changes.
    let open = Memo::new(move |_| state.get().is_none() && (by_user || waiting.get()));
    // A proposal that didn't start leaves nothing to keep. An allowed
    // one's draft goes once the sidebar moved its start mode onto the
    // new session.
    {
        let draft = draft.clone();
        Effect::new(move |_| {
            if matches!(state.get(), Some(Answer::Denied | Answer::Expired)) {
                drafts.remove(&draft);
                forget_start(&draft);
            }
        });
    }
    let summary = proposal
        .as_ref()
        .and_then(|p| p.prompt.trim().lines().next().map(str::to_owned))
        .unwrap_or_default();
    view! {
        {move || {
            if open.get() {
                let Some(proposal) = &proposal else {
                    return view! { <p class="error">"Can't read the proposed session."</p> }.into_any();
                };
                drafts.seed(&draft, proposal);
                let request = HandoffRequest {
                    agent: agent.clone(),
                    tool: tool.clone(),
                    by_user,
                };
                return view! {
                    <div class="approval pending">
                        <NewSession draft=draft.clone() handoff=request />
                    </div>
                }.into_any();
            }
            let label = match state.get() {
                Some(Answer::Allowed) => "Handed off: ",
                Some(Answer::Denied) => "Declined handoff: ",
                Some(Answer::Expired) => "Expired handoff: ",
                None => "Unanswered handoff: ",
            };
            view! {
                <div class="approval">
                    <p>{label} <code>{summary.clone()}</code></p>
                </div>
            }.into_any()
        }}
    }
}

#[component]
fn ApprovalCard(
    agent: String,
    tool: String,
    /// The session's backend, for what the card calls the agent.
    backend: AgentBackend,
    tool_name: String,
    summary: String,
    /// The full path a shortened `summary` stands for, shown as a tooltip.
    title: Option<String>,
    input: String,
    /// What a file tool would change, shown instead of `input`.
    diff: Option<(String, Vec<Fragment>)>,
    /// What the request says besides the `diff`, e.g. where the file moves.
    note: Option<String>,
    /// The answers the backend offers beyond allow/deny.
    options: Vec<ApprovalOption>,
    resolved: Memo<HashMap<String, Answer>>,
    /// Whether the call's own row shows the answer, making a resolved
    /// card redundant.
    on_row: Signal<bool>,
    /// Whether the backend is running and so may wait for an answer;
    /// requests from before a restart stay unanswered.
    waiting: Signal<bool>,
) -> impl IntoView {
    let error = RwSignal::new(None::<String>);
    let busy = RwSignal::new(false);
    let answer = {
        let tool = tool.clone();
        move |allow: bool, option: Option<String>| {
            let approval = Approval {
                id: tool.clone(),
                allow,
                message: None,
                mode: None,
                option,
                answers: None,
                handoff: None,
            };
            send_approval(agent.clone(), approval, busy, error);
        }
    };
    let deny = answer.clone();
    let options = StoredValue::new(options);
    let state = Signal::derive(move || resolved.with(|r| r.get(&tool).copied()));
    view! {
        {move || {
            // An answered request's mark is on the call's own row.
            if on_row.get() && state.get().is_some() {
                return ().into_any();
            }
            let (summary, title) = (summary.clone(), title.clone());
            let (answer, deny) = (answer.clone(), deny.clone());
            let (diff, note) = (diff.clone(), note.clone());
            let (tool_name, input) = (tool_name.clone(), input.clone());
            view! {
                <div class="approval" class:pending=move || state.get().is_none() && waiting.get()>
                    <p>
                        {move || match state.get() {
                            Some(Answer::Allowed) => "Allowed ".to_owned(),
                            Some(Answer::Denied) => "Denied ".to_owned(),
                            Some(Answer::Expired) => "Expired: ".to_owned(),
                            None if waiting.get() => format!("{} wants to use ", backend.agent_name()),
                            None => "Unanswered: ".to_owned(),
                        }}
                        <span class="tool-name">{tool_name.clone()}</span> " " <code title=title>{summary}</code>
                    </p>
                    {move || (state.get().is_none() && waiting.get()).then(|| {
                        let (answer, deny) = (answer.clone(), deny.clone());
                        view! {
                            {note.clone().map(|n| view! { <p class="approval-note">{n}</p> })}
                            {match diff.clone() {
                                // A file that only moves has no changes to show.
                                Some((_, fragments)) if fragments.is_empty() => ().into_any(),
                                Some((path, fragments)) => view! { <EditDiff path=path fragments=fragments /> }.into_any(),
                                None => view! { <ToolInput name=tool_name.clone() input=input.clone() /> }.into_any(),
                            }}
                            {move || {
                                let options = options.get_value();
                                if options.is_empty() {
                                    let (allow, deny) = (answer.clone(), deny.clone());
                                    view! {
                                        <div class="form-buttons">
                                            <button class="primary" disabled=move || busy.get() on:click=move |_| allow(true, None)>"Allow"</button>
                                            <button disabled=move || busy.get() on:click=move |_| deny(false, None)>"Deny"</button>
                                        </div>
                                    }.into_any()
                                } else {
                                    let mut primary = true;
                                    view! {
                                        <div class="form-buttons">
                                            {options.into_iter().map(|o| {
                                                let class = if primary && o.kind == ApprovalKind::AllowOnce {
                                                    primary = false;
                                                    "primary"
                                                } else {
                                                    ""
                                                };
                                                // The server goes by the option's kind
                                                // either way.
                                                let (id, allow) = (o.id.clone(), o.kind.is_allow());
                                                let answer = answer.clone();
                                                view! {
                                                    <button class=class disabled=move || busy.get() on:click=move |_| answer(allow, Some(id.clone()))>{o.label}</button>
                                                }
                                            }).collect_view()}
                                        </div>
                                    }.into_any()
                                }
                            }}
                        }
                    })}
                    {move || error.get().map(|e| view! { <p class="error">{e}</p> })}
                </div>
            }.into_any()
        }}
    }
}

/// Whether the transcript `events` has a handoff the user asked for
/// that's still being written: a turn would change the transcript the
/// job reads.
fn writes_handoff(events: &[Arc<AgentEvent>]) -> bool {
    let mut writing = HashSet::new();
    for e in events {
        match &e.kind {
            AgentEventKind::HandoffRequested { id, .. } => {
                writing.insert(id.as_str());
            }
            AgentEventKind::HandoffProposed { id, .. }
            | AgentEventKind::HandoffFailed { id, .. } => {
                writing.remove(id.as_str());
            }
            _ => {}
        }
    }
    !writing.is_empty()
}

thread_local! {
    /// The follow-up box on the page for each session that has one, so
    /// that a send that outlives its box can empty the one that took its
    /// place; see `Composer`'s `send`.
    static COMPOSERS: RefCell<HashMap<String, (RwSignal<String>, Attached)>> =
        RefCell::default();
}

/// The user's prompts that wait for the running turn to end.
#[component]
fn QueuedPrompts(id: String, follow_ups: Signal<FollowUps>) -> impl IntoView {
    // The list only changes with the queue, not whenever hints open.
    let queued = Memo::new(move |_| follow_ups.with(|f| f.queued.clone()));
    move || {
        let queued = queued.get();
        (!queued.is_empty()).then(|| {
            view! {
                <div class="queued-prompts" role="group" aria-label="Queued messages">
                    {queued
                        .iter()
                        .map(|q| sent_view(&id, "Queued", &q.prompt, &q.images, &q.attachments, None))
                        .collect_view()}
                </div>
            }
        })
    }
}

#[component]
fn Composer(
    session: Signal<AgentSession>,
    usage: Signal<(Option<u64>, Option<u64>)>,
    active_model: Signal<Option<String>>,
    mode: RwSignal<PermissionMode>,
    model: RwSignal<String>,
    /// Whether a handoff the user asked for is being written; follow-ups
    /// wait until it is.
    writing_handoff: Signal<bool>,
    /// What becomes of a prompt sent now.
    follow_ups: Signal<FollowUps>,
) -> impl IntoView {
    let id = StoredValue::new(session.with_untracked(|s| s.id.clone()));
    let backend = Signal::derive(move || session.with(|s| s.backend));
    // The follow-up being written in this session.
    let prompt = id.with_value(|id| draft_signal(draft_key(id)));
    // The sidebar may name the session after it.
    Effect::new(move |_| prompt.with(|p| id.with_value(|id| set_unsent(id, p))));
    let textarea = NodeRef::<leptos::html::Textarea>::new();
    let suggest = Suggest::new(
        textarea,
        prompt,
        Signal::derive(move || slash::Source::Session(id.get_value())),
    );
    // The images pasted so far, kept with the draft in IndexedDB, and the
    // other files, kept in localStorage.
    let images = id.with_value(|id| image_drafts::draft_images(image_drafts::agent_key(id)));
    let files = id.with_value(|id| Files::draft(image_drafts::agent_key(id)));
    let attached = Attached { images, files };
    let session_id = id.get_value();
    COMPOSERS.with(|c| {
        c.borrow_mut()
            .insert(session_id.clone(), (prompt, attached))
    });
    on_cleanup(move || {
        COMPOSERS.with(|c| {
            let mut composers = c.borrow_mut();
            // Unless the session's next box is on the page already.
            if composers
                .get(&session_id)
                .is_some_and(|(p, _)| *p == prompt)
            {
                composers.remove(&session_id);
            }
        });
    });
    let error = RwSignal::new(None::<String>);
    let dictation = Dictation::new(prompt, textarea);
    let blank = move || prompt.with(|p| p.trim().is_empty()) && attached.is_empty();
    let working = move || {
        session.with(|s| {
            matches!(
                s.status,
                AgentStatus::Creating
                    | AgentStatus::Running
                    | AgentStatus::AwaitingApproval
                    | AgentStatus::Background
            )
        })
    };

    // Whether a prompt sent now goes into the running turn as a hint;
    // the server queues it if the turn has ended by then. One starting
    // with a command is queued, to run as a command.
    let steers =
        move || follow_ups.with(|f| f.takes_hints) && prompt.with(|p| leading_command(p).is_none());

    // `queue` sends the prompt as a turn of its own, even while a turn
    // runs.
    let send = move |queue: bool| {
        if blank()
            || dictation.busy()
            || files.pending_untracked()
            || writing_handoff.get_untracked()
        {
            return;
        }
        let text = prompt.get_untracked();
        let sent_images = images.get_untracked();
        let ids = files.ids();
        let mode = mode.get_untracked();
        let model = model_arg(model);
        // Read here because the task outlives the composer, which owns it.
        let id = id.get_value();
        // The session as it was when sent, if no prompt has named it yet.
        let naming = session.with_untracked(|s| s.unnamed_terminal().then(|| s.clone()));
        spawn_local(async move {
            let sent = text.clone();
            match api::send_agent_message(&id, text, sent_images, ids.clone(), mode, model, queue)
                .await
            {
                Ok(()) => {
                    // The sidebar names the session after it until the
                    // server does.
                    if let Some(session) = &naming {
                        set_sent(session, &sent);
                    }
                    // The session may have been left by now. This box's
                    // signals are gone then, and with them what keeps the
                    // draft in step, so the kept draft is emptied here as
                    // well. If the session was come back to meanwhile,
                    // its new box read the draft before it was emptied
                    // and would go on offering it: that box is the one to
                    // empty. Like this one, it doesn't know of the send
                    // until then, so Enter in it before the answer sends
                    // the follow-up twice.
                    let (prompt, attached) = COMPOSERS
                        .with(|c| c.borrow().get(&id).copied())
                        .unwrap_or((prompt, attached));
                    // Only the sent text goes: what the box holds
                    // instead by now was typed since and is the next
                    // draft. A box that is gone answers `None`, and the
                    // kept draft is then all there is to look at.
                    match prompt.try_with_untracked(|p| *p == sent) {
                        Some(true) => {
                            prompt.set(String::new());
                            if let Some(s) = storage() {
                                let _ = s.remove_item(&draft_key(&id));
                            }
                        }
                        Some(false) => {}
                        None => {
                            let key = draft_key(&id);
                            if let Some(s) = storage()
                                && s.get_item(&key).ok().flatten().as_deref() == Some(&*sent)
                            {
                                let _ = s.remove_item(&key);
                                forget_unsent(&id);
                            }
                        }
                    }
                    attached.images.set(Vec::new());
                    let key = image_drafts::agent_key(&id);
                    image_drafts::forget(&key);
                    attached.files.sent(&key, &ids);
                    error.set(None);
                }
                Err(e) => error.set(Some(e)),
            }
        });
    };
    let stop = move |_| {
        spawn_local(async move {
            if let Err(e) = api::interrupt_agent(&id.get_value()).await {
                error.set(Some(e));
            }
        });
    };

    view! {
        <form
            class="composer"
            on:submit=move |ev| {
                ev.prevent_default();
                send(false);
            }
            on:dragover=images::drag_over
            on:drop=move |ev| images::drop(ev, attached)
        >
            <div class="slash-anchor">
            <textarea
                node_ref=textarea
                rows="3"
                aria-label="Follow-up"
                prop:readOnly=move || dictation.busy()
                class:dictating=move || dictation.busy()
                placeholder=move || if writing_handoff.get() { "Writing a handoff… You can reply once it's written.".to_owned() } else if steers() { format!("Steer {}… (Enter sends a hint into this turn, Alt+Enter queues a follow-up, Shift+Enter for a new line)", backend.get().agent_name()) } else if session.with(|s| s.status == AgentStatus::Background) { "Queue a follow-up for when the background task finishes… (Enter sends, Shift+Enter for a new line)".to_owned() } else if working() { "Queue a follow-up… (Enter sends, Shift+Enter for a new line)".to_owned() } else { format!("Reply to {}… (Enter sends, Shift+Enter for a new line)", backend.get().agent_name()) }
                prop:value=move || prompt.get()
                on:input=move |ev| {
                    prompt.set(event_target_value(&ev));
                    suggest.input();
                }
                on:paste=move |ev| images::paste(ev, attached)
                on:keydown=move |ev| {
                    if suggest.keydown(&ev) {
                        return;
                    }
                    if submits(&ev) {
                        ev.prevent_default();
                        send(ev.alt_key());
                    }
                }
                on:keyup=move |ev| suggest.keyup(&ev)
                on:click=move |_| suggest.clicked()
                on:blur=move |_| suggest.blur()
            ></textarea>
            <SlashList suggest=suggest above=true />
            </div>
            <DictationLine dictation=dictation />
            <Attachments images=images />
            <FileChips files=files />
            {move || error.get().map(|e| view! { <p class="error">{e}</p> })}
            <div class="form-buttons">
                <ModeSelect mode=mode backend=backend />
                <ModelSelect model=model backend=backend session=SessionPick { id, reported: active_model } />
                <button
                    type="submit"
                    class="primary"
                    title=move || steers().then_some("Send a hint into the running turn (Alt+Enter queues a follow-up instead)")
                    disabled=move || blank() || dictation.busy() || files.pending() || writing_handoff.get()
                >
                    "Send"
                </button>
                <RecordButton dictation=dictation />
                <AttachButton attached=attached />
                {move || working().then(|| view! { <button type="button" on:click=stop>"Stop"</button> })}
                <div class="composer-status">
                    {move || active_model.get().map(|m| view! { <span class="agent-model" title="Model">{m}</span> })}
                    <ContextMeter usage=usage />
                </div>
            </div>
        </form>
    }
}

/// How full the context window is, at the right of the composer's buttons
/// after the model.
#[component]
fn ContextMeter(usage: Signal<(Option<u64>, Option<u64>)>) -> impl IntoView {
    move || {
        let (Some(tokens), window) = usage.get() else {
            return ().into_any();
        };
        let Some(window) = window.filter(|w| *w > 0) else {
            return view! {
                <div class="context-usage" title="Tokens in the context window">
                    <span class="context-text">{format_tokens(tokens)}</span>
                </div>
            }
            .into_any();
        };
        let percent = tokens as f64 * 100.0 / window as f64;
        view! {
            <div
                class="context-usage"
                role="meter"
                aria-label="Context"
                aria-valuemin="0"
                aria-valuemax="100"
                aria-valuenow=format!("{percent:.0}")
                title=format!("{percent:.0}% of the context window")
            >
                <span class="context-bar">
                    <span
                        class=format!("context-fill {}", usage_level(percent))
                        style=format!("width: {:.1}%", percent.min(100.0))
                    ></span>
                </span>
                <span class="context-text">
                    {format!("{} / {}", format_tokens(tokens), format_tokens(window))}
                </span>
            </div>
        }
        .into_any()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_that_wait_on_the_user_have_the_attention_class() {
        assert_eq!(
            status_class(AgentStatus::AwaitingApproval),
            "agent-status attention"
        );
        assert_eq!(
            status_class_with(AgentStatus::Idle, true),
            "agent-status attention"
        );
        // A background task keeps the session busy; it doesn't wait on the
        // user.
        assert_eq!(
            status_class(AgentStatus::Background),
            "agent-status waiting"
        );
        assert_eq!(status_class_with(AgentStatus::Idle, false), "agent-status");
    }

    #[test]
    fn a_sent_prompt_is_dropped_once_the_session_is_interrupted_again() {
        // Sent while idle: a stop or restart drops it.
        let sent = Sent::new("fix the bug", AgentStatus::Idle);
        assert!(!sent.dropped(AgentStatus::Idle));
        assert!(!sent.dropped(AgentStatus::Creating));
        assert!(sent.dropped(AgentStatus::Interrupted));

        // Sent while interrupted: not dropped until the session has been
        // seen started again by the prompt's turn.
        let mut sent = Sent::new("fix the bug", AgentStatus::Interrupted);
        assert!(!sent.dropped(AgentStatus::Interrupted));
        assert!(!sent.waking(AgentStatus::Interrupted));
        sent.saw(AgentStatus::Interrupted);
        assert!(!sent.dropped(AgentStatus::Interrupted));
        assert!(sent.waking(AgentStatus::Creating));
        sent.saw(AgentStatus::Creating);
        assert!(!sent.waking(AgentStatus::Running));
        assert!(sent.dropped(AgentStatus::Interrupted));
    }

    #[test]
    fn bash_view_splits_command_from_other_fields() {
        let input = serde_json::json!({
            "command": "make test",
            "description": "run the tests",
            "timeout": 5000,
        });
        assert_eq!(
            bash_view(&input),
            Some((
                "make test".to_owned(),
                Some("description: run the tests · timeout: 5000".to_owned()),
            )),
        );
    }

    #[test]
    fn bash_view_has_no_fields_with_only_a_command() {
        let input = serde_json::json!({"command": "ls"});
        assert_eq!(bash_view(&input), Some(("ls".to_owned(), None)));
    }

    #[test]
    fn bash_view_rejects_a_missing_or_non_string_command() {
        assert_eq!(bash_view(&serde_json::json!({"timeout": 5000})), None);
        assert_eq!(bash_view(&serde_json::json!({"command": 42})), None);
        assert_eq!(bash_view(&serde_json::json!("ls")), None);
    }

    #[test]
    fn shows_a_turn_end_once() {
        let event = |seq, kind| AgentEvent {
            seq: Some(seq),
            at: None,
            kind,
        };
        let ended = |error: Option<&str>| AgentEventKind::TurnEnded {
            error: error.map(Into::into),
            cost: Some(1.0),
        };
        let events = [
            event(1, AgentEventKind::Text("a".into())),
            event(2, ended(None)),
            event(3, ended(None)),
            event(4, ended(Some("failed"))),
            event(5, ended(None)),
            event(6, AgentEventKind::Text("b".into())),
            event(7, ended(None)),
        ]
        .map(Arc::new);
        let seqs: Vec<_> = shown(&events).iter().filter_map(|e| e.seq).collect();
        assert_eq!(seqs, [1, 2, 4, 6, 7]);
    }

    /// A delivered or dropped hint shows where that happened; one on its
    /// way to the agent goes last.
    #[test]
    fn shows_hints_where_they_landed() {
        let event = |seq, kind| AgentEvent {
            seq: Some(seq),
            at: None,
            kind,
        };
        let hint = |id: &str| AgentEventKind::Hint {
            id: id.into(),
            prompt: id.into(),
            images: Vec::new(),
            attachments: Vec::new(),
        };
        let events = [
            event(1, AgentEventKind::Prompt("go".into())),
            event(2, hint("a")),
            event(3, hint("b")),
            event(4, hint("c")),
            event(5, AgentEventKind::Text("working".into())),
            event(6, AgentEventKind::HintDelivered { id: "a".into() }),
            event(7, AgentEventKind::HintDropped { id: "c".into() }),
            event(8, AgentEventKind::Text("more".into())),
        ]
        .map(Arc::new);
        let seqs: Vec<_> = shown(&events).iter().filter_map(|e| e.seq).collect();
        assert_eq!(seqs, [1, 5, 6, 7, 8, 3]);
        assert_eq!(hints(&events).len(), 3);
    }

    /// A message's question is open until something settles it.
    #[test]
    fn the_last_question_is_open_until_settled() {
        let asks = |text, quote: &str| AgentEventKind::Asks {
            text,
            quotes: vec![quote.into()],
        };
        let ended = AgentEventKind::TurnEnded {
            error: None,
            cost: None,
        };
        let mut events = Vec::new();
        let mut open_after = |kind| {
            events.push(Arc::new(AgentEvent {
                seq: Some(events.len() as u64 + 1),
                at: None,
                kind,
            }));
            last_asking(&events)
        };
        assert_eq!(open_after(AgentEventKind::Text("Which?".into())), None);
        assert_eq!(open_after(ended.clone()), None);
        assert_eq!(open_after(asks(1, "Which?")), Some(1));
        assert_eq!(open_after(AgentEventKind::Prompt("a".into())), None);
        assert_eq!(open_after(AgentEventKind::Text("Why?".into())), None);
        assert_eq!(open_after(ended), None);
        assert_eq!(open_after(asks(5, "Why?")), Some(5));
        // What failed is what the session needs input for now.
        assert_eq!(open_after(AgentEventKind::WrapUpFailed("x".into())), None);
        assert_eq!(
            asked_quotes(&events),
            HashMap::from([(1, vec!["Which?".into()]), (5, vec!["Why?".into()])])
        );
    }

    #[test]
    fn pieces_followed_by_more_marks_all_but_the_last() {
        let event = |seq, kind| {
            Arc::new(AgentEvent {
                seq: Some(seq),
                at: None,
                kind,
            })
        };
        let events = [
            event(1, AgentEventKind::Prompt("hi".into())),
            event(2, AgentEventKind::Images(vec!["a.png".into()])),
            event(3, AgentEventKind::Prompt("bye".into())),
            event(4, AgentEventKind::Text("on it".into())),
            event(5, AgentEventKind::Images(vec!["b.png".into()])),
            event(6, AgentEventKind::Prompt("later".into())),
            event(7, AgentEventKind::Prompt("read it".into())),
            event(8, AgentEventKind::Images(vec!["c.png".into()])),
            event(9, AgentEventKind::Attachments(Vec::new())),
            event(10, AgentEventKind::Prompt("and this".into())),
            event(11, AgentEventKind::Attachments(Vec::new())),
        ];
        assert_eq!(
            pieces_followed_by_more(&events),
            HashSet::from([1, 7, 8, 10])
        );
    }

    fn event(seq: Option<u64>, kind: AgentEventKind) -> Incoming {
        Incoming::Event(AgentEvent {
            seq,
            at: None,
            kind,
        })
    }

    fn seqs(batch: &Batch) -> Vec<u64> {
        batch.events.iter().filter_map(|e| e.seq).collect()
    }

    #[test]
    fn the_agents_mode_change_counts_until_the_next_prompt() {
        let stored = |seq: u64, kind: AgentEventKind| {
            Arc::new(AgentEvent {
                seq: Some(seq),
                at: None,
                kind,
            })
        };
        let changed = |m: &str| AgentEventKind::ModeChanged(PermissionMode::from(m));
        let mut events = vec![
            stored(1, AgentEventKind::Prompt("hi".into())),
            stored(2, changed("default")),
            stored(3, AgentEventKind::Text("a".into())),
            stored(4, changed("accept-edits")),
            stored(5, AgentEventKind::Text("b".into())),
        ];
        assert_eq!(
            agent_mode_change(AgentBackend::Devin, &events),
            Some((4, PermissionMode::from("accept-edits")))
        );
        // A prompt after it went with the user's mode.
        events.push(stored(6, AgentEventKind::Prompt("again".into())));
        assert_eq!(agent_mode_change(AgentBackend::Devin, &events), None);
        assert_eq!(agent_mode_change(AgentBackend::Devin, &[]), None);
    }

    /// Only the user picks a mode in which Grenadine asks less, so the
    /// picker stays on the mode from before the agent's switch to it.
    #[test]
    fn the_picker_skips_modes_only_the_user_picks() {
        let changed = |seq: u64, m: &str| {
            Arc::new(AgentEvent {
                seq: Some(seq),
                at: None,
                kind: AgentEventKind::ModeChanged(PermissionMode::from(m)),
            })
        };
        let devin = AgentBackend::Devin;
        let agy = AgentBackend::Antigravity;
        assert_eq!(agent_mode_change(devin, &[changed(1, "bypass")]), None);
        assert_eq!(agent_mode_change(agy, &[changed(1, "plan")]), None);
        // Devin's plan mode doesn't loosen anything.
        let plan = Some((1, PermissionMode::plan()));
        assert_eq!(agent_mode_change(devin, &[changed(1, "plan")]), plan);
        // The change before it still counts.
        assert_eq!(
            agent_mode_change(agy, &[changed(1, "accept-edits"), changed(2, "plan")]),
            Some((1, PermissionMode::from("accept-edits")))
        );
    }

    #[test]
    fn an_approved_plan_hides_the_agents_mode_change() {
        let stored = |seq: u64, kind: AgentEventKind| {
            Arc::new(AgentEvent {
                seq: Some(seq),
                at: None,
                kind,
            })
        };
        let changed = |m: &str| AgentEventKind::ModeChanged(PermissionMode::from(m));
        let requested = |id: &str, tool: &str| AgentEventKind::ApprovalRequested {
            id: id.into(),
            tool_name: tool.into(),
            input: "{}".into(),
            options: Vec::new(),
        };
        let resolved = |id: &str, allow: bool| AgentEventKind::ApprovalResolved {
            id: id.into(),
            allow,
            message: None,
            answers: None,
            expired: false,
        };
        let plan = Some((2, PermissionMode::from("plan")));
        // Neither another approved request nor a plan sent back changes
        // the agent's mode.
        let mut events = vec![
            stored(1, AgentEventKind::Prompt("hi".into())),
            stored(2, changed("plan")),
            stored(3, requested("a", "Bash")),
            stored(4, resolved("a", true)),
            stored(5, requested("b", "ExitPlanMode")),
            stored(6, resolved("b", false)),
            stored(7, requested("c", "ExitPlanMode")),
        ];
        assert_eq!(agent_mode_change(AgentBackend::Devin, &events), plan);
        events.push(stored(8, resolved("c", true)));
        assert_eq!(agent_mode_change(AgentBackend::Devin, &events), None);
        // A change after the approval is the agent's own again.
        events.push(stored(9, changed("default")));
        assert_eq!(
            agent_mode_change(AgentBackend::Devin, &events),
            Some((9, PermissionMode::from("default")))
        );
    }

    #[test]
    fn drain_dedups_stored_events() {
        // Across the boundary, against the transcript's last seq.
        let batch = drain(
            vec![
                event(Some(4), AgentEventKind::Text("a".into())),
                event(Some(5), AgentEventKind::Text("b".into())),
                event(Some(6), AgentEventKind::Text("c".into())),
            ],
            Some(5),
        );
        assert_eq!(seqs(&batch), [6]);
        // And inside the batch itself.
        let batch = drain(
            vec![
                event(Some(6), AgentEventKind::Text("a".into())),
                event(Some(7), AgentEventKind::Text("b".into())),
                event(Some(6), AgentEventKind::Text("c".into())),
                event(Some(7), AgentEventKind::Text("d".into())),
            ],
            None,
        );
        assert_eq!(seqs(&batch), [6, 7]);
    }

    #[test]
    fn drain_clears_deltas_on_stored_events() {
        // A delta before a stored event is discarded; one after accrues.
        let batch = drain(
            vec![
                event(None, AgentEventKind::TextDelta("a".into())),
                event(Some(1), AgentEventKind::Text("b".into())),
                event(None, AgentEventKind::TextDelta("c".into())),
                event(None, AgentEventKind::TextDelta("d".into())),
            ],
            None,
        );
        assert!(matches!(batch.streaming, Streaming::Replace(s) if s == "cd"));
        // With nothing after, the streamed text just clears.
        let batch = drain(
            vec![
                event(None, AgentEventKind::TextDelta("a".into())),
                event(Some(1), AgentEventKind::Text("b".into())),
            ],
            None,
        );
        assert!(matches!(batch.streaming, Streaming::Replace(s) if s.is_empty()));
        // Deltas alone append.
        let batch = drain(
            vec![
                event(None, AgentEventKind::TextDelta("a".into())),
                event(None, AgentEventKind::TextDelta("b".into())),
            ],
            None,
        );
        assert!(matches!(batch.streaming, Streaming::Append(s) if s == "ab"));
        assert!(matches!(drain(vec![], None).streaming, Streaming::Keep));
    }

    #[test]
    fn drain_collects_thinking_deltas() {
        // Thinking deltas get their own buffer; a stored event clears it
        // like the text's.
        let batch = drain(
            vec![
                event(None, AgentEventKind::ThinkingDelta("a".into())),
                event(None, AgentEventKind::ThinkingDelta("b".into())),
            ],
            None,
        );
        assert!(matches!(batch.thinking, Streaming::Append(s) if s == "ab"));
        assert!(matches!(batch.streaming, Streaming::Keep));
        let batch = drain(
            vec![
                event(None, AgentEventKind::ThinkingDelta("a".into())),
                event(Some(1), AgentEventKind::Thinking("ab".into())),
                event(None, AgentEventKind::ThinkingDelta("c".into())),
            ],
            None,
        );
        assert!(matches!(batch.thinking, Streaming::Replace(s) if s == "c"));
    }

    #[test]
    fn drain_clears_deltas_on_open() {
        let batch = drain(
            vec![
                event(None, AgentEventKind::TextDelta("a".into())),
                Incoming::Opened,
                event(None, AgentEventKind::TextDelta("b".into())),
            ],
            None,
        );
        assert!(matches!(batch.streaming, Streaming::Replace(s) if s == "b"));
        let batch = drain(
            vec![
                event(None, AgentEventKind::TextDelta("a".into())),
                Incoming::Opened,
            ],
            None,
        );
        assert!(matches!(batch.streaming, Streaming::Replace(s) if s.is_empty()));
    }

    #[test]
    fn drain_merges_usage() {
        let batch = drain(
            vec![
                event(
                    None,
                    AgentEventKind::Usage {
                        tokens: Some(1),
                        window: None,
                    },
                ),
                event(
                    None,
                    AgentEventKind::Usage {
                        tokens: Some(2),
                        window: None,
                    },
                ),
                event(
                    None,
                    AgentEventKind::Usage {
                        tokens: None,
                        window: Some(3),
                    },
                ),
            ],
            None,
        );
        assert_eq!(batch.usage, Some((Some(2), Some(3))));
    }

    #[test]
    fn drain_keeps_the_latest_model() {
        let batch = drain(
            vec![
                event(None, AgentEventKind::Model("a".into())),
                event(None, AgentEventKind::Model("b".into())),
            ],
            None,
        );
        assert_eq!(batch.model.as_deref(), Some("b"));
    }

    #[test]
    fn drain_keeps_the_latest_follow_ups() {
        let follow_ups = |takes_hints| {
            event(
                None,
                AgentEventKind::FollowUps(FollowUps {
                    takes_hints,
                    queued: Vec::new(),
                }),
            )
        };
        let batch = drain(vec![follow_ups(false), follow_ups(true)], None);
        assert!(batch.follow_ups.is_some_and(|f| f.takes_hints));
        assert!(batch.events.is_empty());
    }

    #[test]
    fn drain_reports_the_newest_event_time() {
        let timed = |seq, at, kind| Incoming::Event(AgentEvent { seq, at, kind });
        // Stored and ephemeral events both count, skipped repeats too;
        // the newest `at` wins.
        let batch = drain(
            vec![
                timed(Some(1), Some(1_000), AgentEventKind::Text("a".into())),
                timed(Some(2), Some(2_000), AgentEventKind::Text("b".into())),
                timed(None, Some(3_000), AgentEventKind::TextDelta("c".into())),
                timed(None, None, AgentEventKind::TextDelta("d".into())),
            ],
            Some(1),
        );
        assert_eq!(batch.last_event, Some(3_000));
        // No times at all leaves it unset.
        let batch = drain(
            vec![event(None, AgentEventKind::TextDelta("a".into()))],
            None,
        );
        assert_eq!(batch.last_event, None);
    }

    #[test]
    fn edit_fragments_by_tool() {
        let path = || "/w/a.rs".to_owned();
        let input =
            serde_json::json!({"file_path": "/w/a.rs", "old_string": "a", "new_string": "b"});
        assert_eq!(
            edit_fragments("Edit", &input, &[]),
            Some((path(), vec![edit::from_strings("a", "b")]))
        );
        let input = serde_json::json!({"file_path": "/w/a.rs", "edits": [
            {"old_string": "a", "new_string": "b"},
            {"old_string": "c", "new_string": "d"},
        ]});
        assert_eq!(
            edit_fragments("MultiEdit", &input, &[]),
            Some((
                path(),
                vec![edit::from_strings("a", "b"), edit::from_strings("c", "d")]
            ))
        );
        let input = serde_json::json!({"file_path": "/w/a.rs", "content": "x\n"});
        assert_eq!(
            edit_fragments("Write", &input, &[]),
            Some((path(), vec![edit::from_strings("", "x\n")]))
        );
        let patch = [PatchHunk {
            old_start: 7,
            new_start: 7,
            lines: vec!["-a".into(), "+b".into()],
        }];
        assert_eq!(
            edit_fragments("Edit", &input, &patch),
            Some((path(), edit::from_patch(&patch)))
        );
        assert_eq!(edit_fragments("Read", &input, &patch), None);
    }

    #[test]
    fn strips_the_cd_into_the_worktree() {
        for command in [
            "cd /w/t && x",
            r#"cd "/w/t" && x"#,
            "cd '/w/t'; x",
            "cd /w/t/ && x",
            "  cd /w/t   &&   x",
            "cd /w/t; x",
            "cd /w/t;x",
            "cd /w/t&& x",
            "cd /w/t/; x",
        ] {
            assert_eq!(shorten_cd(command, "/w/t"), "x", "{command}");
        }
        for (command, shortened) in [
            ("cd /w/t/sub && x", "cd sub && x"),
            ("cd /w/t/a/b && x", "cd a/b && x"),
            ("cd /w/t/sub/ && x", "cd sub && x"),
            ("  cd /w/t/sub   &&   x", "cd sub && x"),
            ("cd /w/t/sub&& x", "cd sub && x"),
            ("cd /w/t/sub; x", "cd sub; x"),
            ("cd /w/t/sub;x", "cd sub; x"),
            (r#"cd "/w/t/a b" && x"#, r#"cd "a b" && x"#),
            ("cd '/w/t/a b'; x", "cd 'a b'; x"),
            ("cd /w/t/sub", "cd sub"),
            ("cd /w/t/sub/", "cd sub"),
        ] {
            assert_eq!(shorten_cd(command, "/w/t"), shortened, "{command}");
            assert_eq!(shorten_cd(command, "/w/t/"), shortened, "{command}");
        }
        for command in [
            "cd sub && x",
            "cd /w/t/sub && ",
            "cd /w/t/sub& x",
            "cd /w/t-other/x && y",
            "cd /other && x",
            "cd /w/t",
            "cd /w/t && ",
            "x && cd /w/t",
            "cd /w/tt && x",
            "cd /w/t& x",
            "cd /w/t;",
        ] {
            assert_eq!(shorten_cd(command, "/w/t"), command, "{command}");
        }
        assert_eq!(shorten_cd("cd /w/t && x", ""), "cd /w/t && x");
        assert_eq!(shorten_cd("cd /w/t/sub && x", ""), "cd /w/t/sub && x");
    }

    #[test]
    fn splits_a_questions_title_and_body() {
        assert_eq!(question_parts("Tea?"), ("Tea?", None));
        assert_eq!(
            question_parts("Implement this plan?\n\n- one\n- two\n"),
            ("Implement this plan?", Some("- one\n- two"))
        );
        assert_eq!(question_parts("Tea?   \n\nMilk?"), ("Tea?", Some("Milk?")));
        assert_eq!(question_parts("Title\n   \n"), ("Title", None));
    }

    #[test]
    fn costs_are_shown_in_their_units() {
        assert_eq!(cost(0.126, CostUnit::Usd), "$0.13");
        assert_eq!(cost(0.0037, CostUnit::Acu), "0.004 ACU");
        assert_eq!(cost(0.0, CostUnit::Tokens), "0 tokens");
        assert_eq!(cost(950.0, CostUnit::Tokens), "950 tokens");
        assert_eq!(cost(42_283.0, CostUnit::Tokens), "42.3k tokens");
        assert_eq!(cost(1_250_000.0, CostUnit::Tokens), "1.2M tokens");
        assert_eq!(cost(999.6, CostUnit::Tokens), "1.0k tokens");
        assert_eq!(cost(999_960.0, CostUnit::Tokens), "1.0M tokens");
    }

    #[test]
    fn tool_summaries() {
        let input = serde_json::json!({"command": "ls -la\nmore", "description": "List"});
        assert_eq!(tool_summary("Bash", &input, None), "ls -la");
        let input = serde_json::json!({"command": "cd /w/t && ls\nmore"});
        assert_eq!(tool_summary("Bash", &input, Some("/w/t")), "ls");
        assert_eq!(tool_summary("Bash", &input, None), "cd /w/t && ls");
        let input = serde_json::json!({"command": "cd /w/t/sub && ls\nmore"});
        assert_eq!(tool_summary("Bash", &input, Some("/w/t")), "cd sub && ls");
        let input = serde_json::json!({"command": "python3 -i", "stdin": "print(1)\n"});
        assert_eq!(tool_summary("Write to command", &input, None), "print(1)");
        let input = serde_json::json!({"file_path": "/w/a.rs"});
        assert_eq!(tool_summary("Edit", &input, None), "/w/a.rs");
        assert_eq!(tool_summary("mcp__x__y", &input, None), "");
        let input = serde_json::json!({"plan": "# Plan\n\nSteps"});
        assert_eq!(tool_summary("ExitPlanMode", &input, None), "# Plan");
        let input = serde_json::json!({"questions": [{"question": "Tea?"}]});
        assert_eq!(tool_summary("AskUserQuestion", &input, None), "Tea?");
        let input = serde_json::json!({"questions": [{"question": "Implement this plan?\n\n- one\n- two"}]});
        assert_eq!(
            tool_summary("AskUserQuestion", &input, None),
            "Implement this plan?"
        );
        let input = serde_json::json!({"skill": "pr-title"});
        assert_eq!(tool_summary("Skill", &input, None), "pr-title");
        assert_eq!(tool_summary("skill", &input, None), "pr-title");
        assert_eq!(tool_summary("skill", &serde_json::json!({}), None), "");
        let input = serde_json::json!({"query": "rust leptos"});
        assert_eq!(tool_summary("web_search", &input, None), "rust leptos");
        let input = serde_json::json!({"url": "https://example.com"});
        assert_eq!(
            tool_summary("webfetch", &input, None),
            "https://example.com"
        );
        let input = serde_json::json!({"pattern": "**/*.rs"});
        assert_eq!(tool_summary("find_file_by_name", &input, None), "**/*.rs");
        let input = serde_json::json!({"query": "a|b", "path": "/w/t/src"});
        assert_eq!(tool_summary("Grep", &input, Some("/w/t")), "a|b in src");
        let input = serde_json::json!({"query": "a|b", "path": "/w/t/src", "file_pattern": "*.rs"});
        assert_eq!(
            tool_summary("Grep", &input, Some("/w/t")),
            "a|b in src (*.rs)"
        );
        let input = serde_json::json!({"query": "a|b", "path": "/w/t"});
        assert_eq!(tool_summary("Grep", &input, Some("/w/t")), "a|b");
        let input = serde_json::json!({"query": "a|b", "path": "/etc"});
        assert_eq!(tool_summary("Grep", &input, Some("/w/t")), "a|b in /etc");
        let input = serde_json::json!({"query": "a|b"});
        assert_eq!(tool_summary("Grep", &input, Some("/w/t")), "a|b");
        let input = serde_json::json!({"pattern": "fn main", "path": "/w/t/x", "glob": "*.rs"});
        assert_eq!(
            tool_summary("Grep", &input, Some("/w/t")),
            "fn main in x (*.rs)"
        );
        let input = serde_json::json!({"query": "a\nb"});
        assert_eq!(tool_summary("Grep", &input, None), "a");
        let input = serde_json::json!({"query": "**/*.rs"});
        assert_eq!(tool_summary("find_file_by_name", &input, None), "**/*.rs");
        assert_eq!(tool_summary("Grep", &serde_json::json!({}), None), "");
        let input = serde_json::json!({"title": "Explore auth", "task": "Find it"});
        assert_eq!(tool_summary("run_subagent", &input, None), "Explore auth");
    }

    #[test]
    fn paths_relative_to_the_worktree() {
        assert_eq!(relative_to("/w/t/a/b.rs", "/w/t"), "a/b.rs");
        assert_eq!(relative_to("/w/t/a.rs", "/w/t/"), "a.rs");
        assert_eq!(relative_to("/w/t", "/w/t"), ".");
        assert_eq!(relative_to("/w/t/", "/w/t"), ".");
        assert_eq!(relative_to("/etc/hosts", "/w/t"), "/etc/hosts");
        assert_eq!(relative_to("/w/t-other/x", "/w/t"), "/w/t-other/x");
        assert_eq!(relative_to("/w/t/a.rs", ""), "/w/t/a.rs");
    }

    #[test]
    fn tool_summaries_make_paths_relative() {
        for name in ["Read", "Edit"] {
            let input = serde_json::json!({"file_path": "/w/t/a.rs"});
            assert_eq!(tool_summary(name, &input, Some("/w/t")), "a.rs", "{name}");
            assert_eq!(tool_summary(name, &input, None), "/w/t/a.rs", "{name}");
        }
        let input = serde_json::json!({"file_path": "/etc/hosts"});
        assert_eq!(tool_summary("Read", &input, Some("/w/t")), "/etc/hosts");
    }

    #[test]
    fn summary_titles() {
        let input = serde_json::json!({"file_path": "/w/t/a.rs"});
        assert_eq!(summary_title(&input, "a.rs"), Some("/w/t/a.rs".to_owned()));
        assert_eq!(summary_title(&input, "/w/t/a.rs"), None);
        let input = serde_json::json!({"command": "ls"});
        assert_eq!(summary_title(&input, "ls"), None);
        let input = serde_json::json!({"query": "a", "path": "/w/t/src"});
        assert_eq!(
            summary_title(&input, "a in src"),
            Some("/w/t/src".to_owned())
        );
        let input = serde_json::json!({"query": "a", "path": "/etc"});
        assert_eq!(summary_title(&input, "a in /etc"), None);
    }

    #[test]
    fn answers() {
        let question = |flag: &str| {
            serde_json::from_value::<Question>(serde_json::json!({
                "question": "Drinks?",
                "options": [{"label": "Tea"}, {"label": "Coffee"}],
                flag: true,
            }))
            .unwrap()
        };
        for flag in ["multiSelect", "multi_select"] {
            assert!(question(flag).multi_select, "{flag}");
        }
        let q = question("multiSelect");
        let picked = ["Coffee".to_owned(), "Tea".to_owned()];
        assert_eq!(answer_values(&q, &picked, ""), ["Tea", "Coffee"]);
        assert_eq!(
            answer_values(&q, &picked[..1], " Water "),
            ["Coffee", "Water"]
        );
        assert_eq!(answer_values(&q, &[], "  "), Vec::<String>::new());
    }

    #[test]
    fn groups_sessions_by_repo() {
        let groups = by_repo(
            vec!["o/a".into(), "o/b".into()],
            vec![
                AgentSession::fixture("1", "o/b"),
                AgentSession::fixture("2", "o/gone"),
                AgentSession::fixture("3", "o/b"),
            ],
            vec![
                ("o/b".into(), "d1".into()),
                ("o/new".into(), "d2".into()),
                ("o/b".into(), "d3".into()),
            ],
        );
        let ids: Vec<(&str, Vec<&str>, Vec<&str>)> = groups
            .iter()
            .map(|g| {
                (
                    g.repo.as_str(),
                    g.drafts.iter().map(String::as_str).collect(),
                    g.sessions.iter().map(|s| s.id.as_str()).collect(),
                )
            })
            .collect();
        assert_eq!(
            ids,
            [
                ("o/a", vec![], vec![]),
                ("o/b", vec!["d1", "d3"], vec!["1", "3"]),
                ("o/gone", vec![], vec!["2"]),
                ("o/new", vec!["d2"], vec![]),
            ]
        );
    }

    #[test]
    fn formats_tokens() {
        assert_eq!(format_tokens(950), "950");
        assert_eq!(format_tokens(1_000), "1k");
        assert_eq!(format_tokens(41_503), "41.5k");
        assert_eq!(format_tokens(200_000), "200k");
        assert_eq!(format_tokens(999_990), "1M");
        assert_eq!(format_tokens(1_000_000), "1M");
        assert_eq!(format_tokens(1_260_000), "1.3M");
    }

    #[test]
    fn usage_levels() {
        assert_eq!(usage_level(0.0), "green");
        assert_eq!(usage_level(24.9), "green");
        assert_eq!(usage_level(25.0), "yellow");
        assert_eq!(usage_level(50.0), "orange");
        assert_eq!(usage_level(75.0), "orange");
        assert_eq!(usage_level(75.1), "red");
        assert_eq!(usage_level(120.0), "red");
    }

    #[test]
    fn repo_default_modes() {
        let settings = RepoSettings {
            session_modes: [
                (AgentBackend::Claude, PermissionMode::from("auto")),
                (AgentBackend::Devin, PermissionMode::from("accept-edits")),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        assert_eq!(
            repo_default_mode(Some(&settings), AgentBackend::Claude).as_str(),
            "auto"
        );
        assert_eq!(
            repo_default_mode(Some(&settings), AgentBackend::Devin).as_str(),
            "accept-edits"
        );
        // A mode the backend doesn't have, or none at all, falls back to
        // plan.
        let other = RepoSettings {
            session_modes: [(AgentBackend::Devin, PermissionMode::from("auto"))]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        assert_eq!(
            repo_default_mode(Some(&other), AgentBackend::Devin).as_str(),
            "plan"
        );
        assert_eq!(
            repo_default_mode(None, AgentBackend::Claude).as_str(),
            "plan"
        );
    }

    #[test]
    fn pretty_prints_json() {
        assert_eq!(pretty(r#"{"a":1}"#), "{\n  \"a\": 1\n}");
        assert_eq!(pretty("not json"), "not json");
    }

    #[test]
    fn formats_durations() {
        assert_eq!(elapsed(0), "0s");
        assert_eq!(elapsed(59_999), "59s");
        assert_eq!(elapsed(60_000), "1m 00s");
        assert_eq!(elapsed(102_000), "1m 42s");
        assert_eq!(elapsed(3_599_999), "59m 59s");
        assert_eq!(elapsed(3_600_000), "1h 00m");
        assert_eq!(elapsed(3_900_000), "1h 05m");
    }

    #[test]
    fn tool_durations_worth_showing() {
        assert_eq!(tool_duration(None, Some(20_000)), None);
        assert_eq!(tool_duration(Some(1_000), None), None);
        assert_eq!(tool_duration(Some(1_000), Some(10_999)), None);
        assert_eq!(tool_duration(Some(1_000), Some(11_000)), Some(10_000));
        assert_eq!(tool_duration(Some(0), Some(125_000)), Some(125_000));
    }

    #[test]
    fn a_handoff_is_written_until_proposed_or_failed() {
        let event = |kind| {
            Arc::new(AgentEvent {
                seq: None,
                at: None,
                kind,
            })
        };
        let requested = |id: &str| {
            event(AgentEventKind::HandoffRequested {
                id: id.into(),
                instruction: String::new(),
            })
        };
        let mut events = vec![requested("handoff-1")];
        assert!(writes_handoff(&events));
        events.push(event(AgentEventKind::HandoffProposed {
            id: "handoff-1".into(),
            input: "{}".into(),
        }));
        assert!(!writes_handoff(&events));
        events.push(requested("handoff-2"));
        assert!(writes_handoff(&events));
        events.push(event(AgentEventKind::HandoffFailed {
            id: "handoff-2".into(),
            error: "no".into(),
        }));
        assert!(!writes_handoff(&events));
    }

    #[test]
    fn finds_the_tasks_in_the_background() {
        let event = |seq: u64, kind| {
            Arc::new(AgentEvent {
                seq: Some(seq),
                at: Some(seq as i64 * 1_000),
                kind,
            })
        };
        let prompt = |seq| event(seq, AgentEventKind::Prompt("go".into()));
        let call = |seq, id: &str| {
            event(
                seq,
                AgentEventKind::ToolUse {
                    id: id.into(),
                    name: "Bash".into(),
                    input: "{}".into(),
                    parent: None,
                },
            )
        };
        let started = |seq, id: &str| {
            event(
                seq,
                AgentEventKind::TaskStarted {
                    id: id.into(),
                    task: format!("task-{id}"),
                },
            )
        };
        let result = |seq, id: &str| {
            event(
                seq,
                AgentEventKind::ToolResult {
                    id: id.into(),
                    content: "ok".into(),
                    is_error: false,
                    patch: Vec::new(),
                    images: Vec::new(),
                },
            )
        };
        let ended = |seq, id: &str, status| {
            event(
                seq,
                AgentEventKind::TaskEnded {
                    id: id.into(),
                    task: format!("task-{id}"),
                    status,
                },
            )
        };
        let running = |events: &[Arc<AgentEvent>]| -> Vec<u64> {
            running_in_background(events)
                .iter()
                .filter_map(|(e, _)| e.seq)
                .collect()
        };

        // A call without a task, and one whose task is over before its
        // result, such as a subagent the agent waits for: neither is in
        // the background.
        let mut events = vec![
            prompt(1),
            call(2, "plain"),
            result(3, "plain"),
            call(4, "sub"),
            started(5, "sub"),
            ended(6, "sub", TaskStatus::Completed),
            result(7, "sub"),
        ];
        assert_eq!(background_tasks(&events), HashMap::new());

        // A task that's still going when its call returns is. A task
        // that hasn't returned yet isn't, whatever order they came in.
        events.extend([
            call(8, "a"),
            call(9, "b"),
            call(10, "c"),
            started(11, "a"),
            result(12, "a"),
            started(13, "b"),
            result(14, "b"),
            started(15, "c"),
        ]);
        assert_eq!(running(&events), [8, 9]);
        // Each runs since its task started, not since its call.
        assert_eq!(
            running_in_background(&events)
                .iter()
                .map(|(_, since)| *since)
                .collect::<Vec<_>>(),
            [Some(11_000), Some(13_000)]
        );

        events.push(ended(16, "a", TaskStatus::Failed));
        assert_eq!(running(&events), [9]);
        assert_eq!(
            background_tasks(&events)["a"],
            BackgroundTask::Ended {
                status: TaskStatus::Failed,
                since: Some(11_000),
                at: Some(16_000),
            }
        );

        // The next prompt starts a new process, so what was running is
        // lost, and what had ended stays as it was.
        events.push(prompt(17));
        assert!(running(&events).is_empty());
        let tasks = background_tasks(&events);
        assert_eq!(tasks["b"], BackgroundTask::Lost);
        assert!(matches!(tasks["a"], BackgroundTask::Ended { .. }));
        assert!(!tasks.contains_key("c"));
    }

    #[test]
    fn picks_the_current_activity() {
        let prompt = || AgentEvent {
            seq: Some(1),
            at: Some(1_000),
            kind: AgentEventKind::Prompt("do it".into()),
        };
        let call_with = |seq, id: &str, parent, command: &str| AgentEvent {
            seq: Some(seq),
            at: Some(seq as i64 * 1_000),
            kind: AgentEventKind::ToolUse {
                id: id.into(),
                name: "Bash".into(),
                input: format!(r#"{{"command":"{command}"}}"#),
                parent,
            },
        };
        let call = |seq, id: &str, parent| call_with(seq, id, parent, &format!("cmd {id}"));
        let result = |seq, id: &str| AgentEvent {
            seq: Some(seq),
            at: Some(seq as i64 * 1_000),
            kind: AgentEventKind::ToolResult {
                id: id.into(),
                content: "done".into(),
                is_error: false,
                patch: Vec::new(),
                images: Vec::new(),
            },
        };

        // A single unfinished call.
        let events = [prompt(), call(2, "a", None)];
        assert_eq!(
            current_activity(&events.map(Arc::new), false, Some(2_000), ""),
            Activity::Tool {
                name: "Bash".into(),
                summary: "cmd a".into(),
                since: Some(2_000),
                more: 0,
            }
        );

        // A `cd` into the worktree prefixing the command isn't shown.
        let events = [prompt(), call_with(2, "a", None, "cd /w/t && cmd a")];
        assert_eq!(
            current_activity(&events.map(Arc::new), false, Some(2_000), "/w/t"),
            Activity::Tool {
                name: "Bash".into(),
                summary: "cmd a".into(),
                since: Some(2_000),
                more: 0,
            }
        );

        // Two parallel calls: the newest shows, the other is counted.
        let events = [prompt(), call(2, "a", None), call(3, "b", None)];
        assert_eq!(
            current_activity(&events.map(Arc::new), false, Some(3_000), ""),
            Activity::Tool {
                name: "Bash".into(),
                summary: "cmd b".into(),
                since: Some(3_000),
                more: 1,
            }
        );

        // A finished call leaves streaming text: writing.
        let events = [prompt(), call(2, "a", None), result(3, "a")];
        assert_eq!(
            current_activity(&events.map(Arc::new), true, Some(3_000), ""),
            Activity::Writing { since: Some(3_000) }
        );

        // A subagent's newest call shows as such, never as an unfinished
        // tool call.
        let events = [
            prompt(),
            call(2, "a", None),
            result(3, "a"),
            call(4, "sub", Some("task".into())),
        ];
        assert_eq!(
            current_activity(&events.map(Arc::new), false, Some(4_000), ""),
            Activity::Subagent {
                name: "Bash".into(),
                summary: "cmd sub".into(),
                since: Some(4_000),
            }
        );
        // An older subagent call isn't an unfinished tool either; only
        // top-level calls are.
        let events = [prompt(), call(2, "sub", Some("task".into()))];
        assert_eq!(
            current_activity(&events.map(Arc::new), false, Some(2_000), ""),
            Activity::Subagent {
                name: "Bash".into(),
                summary: "cmd sub".into(),
                since: Some(2_000),
            }
        );

        // Nothing going on: thinking since the newest timed event.
        let events = [prompt(), result(3, "a")];
        assert_eq!(
            current_activity(&events.map(Arc::new), false, Some(3_000), ""),
            Activity::Thinking { since: Some(3_000) }
        );

        // A task's start or end isn't the agent's doing: it neither
        // restarts the time spent thinking nor hides a subagent's call.
        let task = |seq| AgentEvent {
            seq: Some(seq),
            at: Some(seq as i64 * 1_000),
            kind: AgentEventKind::TaskStarted {
                id: "a".into(),
                task: "task-a".into(),
            },
        };
        let events = [prompt(), result(3, "a"), task(4)];
        assert_eq!(
            current_activity(&events.map(Arc::new), false, Some(3_000), ""),
            Activity::Thinking { since: Some(3_000) }
        );
        let events = [prompt(), call(2, "sub", Some("task".into())), task(3)];
        assert_eq!(
            current_activity(&events.map(Arc::new), false, Some(2_000), ""),
            Activity::Subagent {
                name: "Bash".into(),
                summary: "cmd sub".into(),
                since: Some(2_000),
            }
        );

        // Calls from before the latest prompt are finished business.
        let events = [
            call(1, "a", None),
            AgentEvent {
                seq: Some(2),
                at: Some(2_000),
                kind: AgentEventKind::Prompt("again".into()),
            },
        ];
        assert_eq!(
            current_activity(&events.map(Arc::new), false, Some(2_000), ""),
            Activity::Thinking { since: Some(2_000) }
        );
    }

    #[test]
    fn queued_outranks_a_conflict_and_the_checks() {
        let pr = |queued| AgentPr {
            key: PrKey {
                repo: "o/n".into(),
                number: 7,
            },
            title: None,
            state: "OPEN".into(),
            ci: Some(CiStatus::Failing),
            conflicting: true,
            queued,
        };
        assert_eq!(pr_state(&pr(true)), ("queued", "In the merge queue"));
        assert_eq!(
            pr_state(&pr(false)),
            ("conflict", "Conflicts with its base")
        );
        // Closed and merged PRs don't show the queue flag.
        let mut merged = pr(true);
        merged.state = "MERGED".into();
        assert_eq!(pr_state(&merged), ("merged", "Merged"));
    }
}
