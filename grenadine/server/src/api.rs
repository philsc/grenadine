//! The HTTP API used by the web UI, and the UI's static files.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{DefaultBodyLimit, Path, Query, State as AxState};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use futures::Stream;
use grenadine_core::api::{
    AgentBackendInfo, AgentEvent, AgentEventKind, AgentMessage, AgentSession, AgentStatus,
    AnswerHandoff, Approval, AutoMerge, AutoReviewDetail, AutoReviewEntry, BlobsRequest,
    BlobsResponse, Changes, CleanupState, CloneInfo, DictationInfo, EditPr, Enqueue, GENERAL,
    GlobalSettings, InboxEdit, InboxWithPrs, MERGE_POLL_LIMIT, MergeMethod, MergeProgress,
    MergeRequest, MergeStatus, Merged, NewAgent, NewCleanupSession, NewClone, NewComment, NewReply,
    NewThread, PING, PermissionMode, PrAgentDots, PrDetail, PrKey, PrMissing, RepoSettings,
    ReviewerCandidates, ReviewerChange, ServerEvent, Side, SubmitReview, WorktreeChanges, WrapUp,
    WriteHandoff, submit_blocker,
};
use serde::Deserialize;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::{BroadcastStream, IntervalStream};

use crate::agent::{self, Decision};
use crate::attachments;
use crate::github::{MergeAsync, ReviewItem};
use crate::reflow::{COMMIT_WIDTH, reflow};
use crate::repos::Removed;
use crate::sync::State;
use crate::{assets, auto_review, cleanup, handoff, mcp, terminal};

type St = AxState<Arc<State>>;

/// How big a prompt's request may be: room for its images, which base64
/// makes a third bigger, and its text.
const PROMPT_BODY_LIMIT: usize = agent::MAX_IMAGES * agent::MAX_IMAGE_BYTES / 3 * 4 + (1 << 20);

/// An error that becomes a response with its status, 500 unless the
/// request was at fault.
struct ApiError(StatusCode, anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, e.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, format!("{:#}", self.1)).into_response()
    }
}

/// An error the request is at fault for.
fn refuse(status: StatusCode, msg: String) -> ApiError {
    ApiError(status, anyhow::anyhow!(msg))
}

type ApiResult<T> = Result<T, ApiError>;

pub fn router(state: Arc<State>) -> Router {
    api_routes()
        .layer(axum::middleware::from_fn(same_origin_writes))
        .route("/mcp/{id}/{secret}", post(mcp::handle))
        .fallback(get(assets::serve))
        .with_state(state)
}

/// The routes of the UI's API. Their writes are only taken from the
/// server's own pages, see `same_origin_writes`.
fn api_routes() -> Router<Arc<State>> {
    Router::new()
        .route("/api/inboxes", get(inboxes).post(create_inbox))
        .route("/api/inboxes/{id}", put(update_inbox).delete(delete_inbox))
        .route("/api/inboxes/refresh", post(refresh_inboxes))
        .route("/api/pr/{owner}/{name}/{number}", get(pr).patch(edit_pr))
        .route(
            "/api/pr/{owner}/{name}/{number}/comments",
            post(add_comment),
        )
        .route(
            "/api/pr/{owner}/{name}/{number}/threads/{thread}/replies",
            post(reply_to_thread),
        )
        .route(
            "/api/pr/{owner}/{name}/{number}/threads/{thread}/resolve",
            post(resolve_thread).delete(unresolve_thread),
        )
        .route(
            "/api/pr/{owner}/{name}/{number}/review",
            post(submit_review).delete(discard_review),
        )
        .route(
            "/api/pr/{owner}/{name}/{number}/reviewers",
            post(change_reviewers),
        )
        .route(
            "/api/pr/{owner}/{name}/{number}/reviewers/candidates",
            get(reviewer_candidates),
        )
        .route("/api/pr/{owner}/{name}/{number}/merge", post(merge))
        .route(
            "/api/pr/{owner}/{name}/{number}/rerun-checks",
            post(rerun_checks),
        )
        .route(
            "/api/pr/{owner}/{name}/{number}/merge/{uuid}",
            get(merge_progress),
        )
        .route("/api/pr/{owner}/{name}/{number}/agents", get(pr_agents))
        .route("/api/inbox-agents", get(inbox_agents))
        .route(
            "/api/pr/{owner}/{name}/{number}/auto-reviews",
            get(pr_auto_reviews).post(ask_auto_review),
        )
        .route(
            "/api/pr/{owner}/{name}/{number}/queue",
            post(enqueue).delete(dequeue),
        )
        .route(
            "/api/pr/{owner}/{name}/{number}/auto-merge",
            post(enable_auto_merge).delete(disable_auto_merge),
        )
        .route(
            "/api/pr/{owner}/{name}/{number}/review/comments",
            post(add_review_thread),
        )
        .route(
            "/api/pr/{owner}/{name}/{number}/review/comments/{comment}",
            axum::routing::patch(edit_review_comment).delete(delete_review_comment),
        )
        .route("/api/changes", get(changes))
        .route("/api/blobs", post(blobs))
        .route("/api/sync", get(sync_status))
        .route("/api/debug/github", get(github_usage))
        .route("/api/debug/system", get(system_stats))
        .route("/api/events", get(events))
        .route(
            "/api/settings",
            get(global_settings).put(set_global_settings),
        )
        .route("/api/update", get(update_status).post(start_update))
        .route("/api/update/check", get(check_update))
        .route("/api/update/force", post(force_update))
        .route("/api/update/cancel", post(cancel_update))
        .route("/api/repos", get(repos))
        .route("/api/clones", get(clones).post(add_clone))
        .route("/api/clones/{owner}/{name}", delete(remove_clone))
        .route(
            "/api/repos/{owner}/{name}/settings",
            get(repo_settings).put(set_repo_settings),
        )
        .route("/api/auto-reviews", get(auto_reviews))
        .route(
            "/api/auto-reviews/{id}",
            get(auto_review).delete(cancel_auto_review),
        )
        .route(
            "/api/agents",
            get(agents)
                .post(create_agent)
                .layer(DefaultBodyLimit::max(PROMPT_BODY_LIMIT)),
        )
        .route("/api/agents/backends", get(agent_backends))
        .route("/api/slash-commands", get(slash_commands))
        .route("/api/agents/{id}", get(agent).delete(delete_agent))
        .route(
            "/api/agents/{id}/messages",
            post(agent_message).layer(DefaultBodyLimit::max(PROMPT_BODY_LIMIT)),
        )
        .route("/api/agents/{id}/images/{name}", get(agent_image))
        .route(
            "/api/agents/{id}/attachments/{dir}/{name}",
            get(agent_attachment),
        )
        .route(
            "/api/uploads",
            // The upload checks the size itself, as the file streams in.
            put(upload).layer(DefaultBodyLimit::disable()),
        )
        .route("/api/uploads/{id}", get(uploaded).delete(delete_upload))
        .route("/api/agents/{id}/interrupt", post(interrupt_agent))
        .route(
            "/api/agents/{id}/approvals",
            post(approve).layer(DefaultBodyLimit::max(PROMPT_BODY_LIMIT)),
        )
        .route(
            "/api/agents/{id}/needs-input",
            axum::routing::delete(clear_needs_input),
        )
        .route("/api/agents/{id}/wrap-up", post(wrap_up_agent))
        .route("/api/agents/{id}/handoff", post(write_handoff))
        .route(
            "/api/agents/{id}/handoff/{proposal}",
            post(answer_handoff).layer(DefaultBodyLimit::max(PROMPT_BODY_LIMIT)),
        )
        .route("/api/agents/{id}/events", get(agent_events))
        .route("/api/agents/{id}/changes", get(agent_changes))
        .route("/api/agents/{id}/prs", get(agent_prs))
        .route("/api/agents/{id}/slash-commands", get(agent_slash_commands))
        .route("/api/images/{id}", get(image))
        .route("/api/agents/{id}/processes", get(processes))
        .route(
            "/api/agents/{id}/terminals",
            get(terminals).post(open_terminal),
        )
        .route(
            "/api/agents/{id}/terminals/{terminal}",
            axum::routing::delete(close_terminal),
        )
        .route(
            "/api/agents/{id}/terminals/{terminal}/ws",
            get(terminal_socket),
        )
        .route("/api/dictation", get(dictation_info))
        .route("/api/dictation/ws", get(dictation_socket))
        .route("/api/cleanup", get(cleanup))
        .route("/api/cleanup/sessions", post(create_cleanup_session))
        .route(
            "/api/cleanup/{id}",
            axum::routing::delete(delete_cleanup_item),
        )
}

async fn inboxes(AxState(state): St) -> ApiResult<Json<Vec<InboxWithPrs>>> {
    let mut out = Vec::new();
    for inbox in state.db.inboxes()? {
        out.push(InboxWithPrs {
            prs: state.db.inbox_prs(inbox.id)?,
            error: state.db.inbox_error(inbox.id)?,
            truncated: state.db.inbox_truncation(inbox.id)?,
            searched_at: state.db.inbox_searched_at(inbox.id)?,
            inbox,
        });
    }
    Ok(Json(out))
}

fn check_edit(edit: &InboxEdit) -> Result<(), (StatusCode, String)> {
    if edit.name.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "the inbox needs a name".into()));
    }
    // A filter without gr: terms is GitHub's problem; one with them is
    // parsed now so that a bad one fails the save.
    if grenadine_core::filter::has_local_terms(&edit.filter)
        && let Err(e) = grenadine_core::filter::parse(&edit.filter)
    {
        return Err((StatusCode::BAD_REQUEST, e));
    }
    Ok(())
}

/// Tells pages about an inbox change and searches again right away.
fn inboxes_changed(state: &State) {
    state.send(grenadine_core::api::ServerEvent::InboxesChanged);
    state.poke.notify_one();
}

async fn create_inbox(AxState(state): St, Json(edit): Json<InboxEdit>) -> ApiResult<Response> {
    if let Err(r) = check_edit(&edit) {
        return Ok(r.into_response());
    }
    let id = state.db.create_inbox(&edit)?;
    state.inbox_searches.lock().unwrap().request(id);
    inboxes_changed(&state);
    Ok(Json(id).into_response())
}

async fn update_inbox(
    AxState(state): St,
    Path(id): Path<i64>,
    Json(edit): Json<InboxEdit>,
) -> ApiResult<Response> {
    if let Err(r) = check_edit(&edit) {
        return Ok(r.into_response());
    }
    if !state.db.update_inbox(id, &edit)? {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    state.inbox_searches.lock().unwrap().request(id);
    inboxes_changed(&state);
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn delete_inbox(AxState(state): St, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    if !state.db.delete_inbox(id)? {
        return Ok(StatusCode::NOT_FOUND);
    }
    state.inbox_searches.lock().unwrap().forget(id);
    inboxes_changed(&state);
    Ok(StatusCode::NO_CONTENT)
}

/// Searches every inbox on the next poll, due or not.
async fn refresh_inboxes(AxState(state): St) -> StatusCode {
    state.inbox_searches.lock().unwrap().request_all();
    state.poke.notify_one();
    StatusCode::NO_CONTENT
}

fn missing(what: PrMissing) -> Response {
    (StatusCode::NOT_FOUND, Json(what)).into_response()
}

/// The PR's detail, or why there is none. A configured repository's PR
/// that no background-syncing inbox covers is synced when a page's event
/// stream watches it; a never-synced one gets a sync on the first
/// request so a direct link works before the stream is up. The page
/// refetches on the PrChanged event.
async fn pr(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
) -> ApiResult<Response> {
    let key = PrKey {
        repo: format!("{owner}/{name}"),
        number,
    };
    if !state.repos.contains(&key.repo) {
        return Ok(missing(PrMissing::NotConfigured));
    }
    // A watched PR's resyncs come from the watch, so a request only
    // syncs a PR that was never synced; `sync_once` dedupes it against
    // the watch's own.
    if !state.db.in_background_inbox(&key)? && state.db.sync_mark(&key)?.is_none() {
        state.sync_once(key.clone());
    }
    if let Some(pr) = state.db.pr(&key)? {
        prefetch_stack(&state, &pr)?;
        return Ok(Json::<PrDetail>(pr).into_response());
    }
    let what = match state.db.pr_sync_error(&key)? {
        Some(e) => PrMissing::SyncFailed(e),
        None => PrMissing::NotSynced,
    };
    Ok(missing(what))
}

/// The PR a write goes to, if its repository is configured.
fn writable(owner: String, name: String, number: u64, state: &State) -> ApiResult<PrKey> {
    let key = PrKey {
        repo: format!("{owner}/{name}"),
        number,
    };
    if !state.repos.contains(&key.repo) {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            format!("{} is not a configured repository", key.repo),
        ));
    }
    Ok(key)
}

fn require_body(body: &str) -> ApiResult<()> {
    if body.trim().is_empty() {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            "the comment is empty".into(),
        ));
    }
    Ok(())
}

/// Edits the PR's title or description. Each field carries the text it
/// was edited from, which the PR's current text on GitHub must still
/// match: a title or description that changed on GitHub since the edit
/// started is refused rather than overwritten.
async fn edit_pr(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
    Json(e): Json<EditPr>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    if e.title.is_none() && e.body.is_none() {
        return Err(refuse(StatusCode::BAD_REQUEST, "nothing to change".into()));
    }
    if e.title.as_ref().is_some_and(|t| t.new.trim().is_empty()) {
        return Err(refuse(StatusCode::BAD_REQUEST, "the title is empty".into()));
    }
    // GitHub's PR text uses CRLF line endings, the editor's doesn't, so
    // both sides are compared without returns.
    let current = state.github.pr_node(&key, "title body").await?;
    let norm = |s: &str| s.replace("\r\n", "\n");
    for (sent, field, what) in [
        (&e.title, "/title", "title"),
        (&e.body, "/body", "description"),
    ] {
        let Some(edit) = sent else { continue };
        let now = current
            .pointer(field)
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if norm(&edit.old) != norm(now) {
            return Err(refuse(
                StatusCode::CONFLICT,
                format!(
                    "The {what} changed on GitHub since you started editing. \
                     Cancel and edit it again."
                ),
            ));
        }
    }
    state
        .github
        .update_pr_text(
            &key,
            e.title.as_ref().map(|t| t.new.as_str()),
            e.body.as_ref().map(|b| b.new.as_str()),
        )
        .await?;
    state.resync(key);
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Refuses `thread` unless it's one of the PR's review threads, so that a
/// request can only change the PR it names.
fn require_thread(state: &State, key: &PrKey, thread: &str) -> ApiResult<()> {
    if !state.db.has_thread(key, thread)? {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            format!(
                "{thread} is not a review thread of {}#{}",
                key.repo, key.number
            ),
        ));
    }
    Ok(())
}

/// Comments on the PR itself.
async fn add_comment(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
    Json(c): Json<NewComment>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    require_body(&c.body)?;
    let id = state.github.pr_id(&key).await?;
    state.github.add_comment(&id, &c.body).await?;
    state.resync(key);
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn reply_to_thread(
    AxState(state): St,
    Path((owner, name, number, thread)): Path<(String, String, u64, String)>,
    Json(r): Json<NewReply>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    require_thread(&state, &key, &thread)?;
    require_body(&r.body)?;
    if r.review {
        let _lock = state.lock_review(&key).await;
        let item = ReviewItem::Reply {
            thread: &thread,
            body: &r.body,
        };
        state.github.add_to_review(&key, item).await?;
    } else {
        state.github.reply_to_thread(&thread, &r.body, None).await?;
    }
    state.resync(key);
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn set_resolved(
    state: Arc<State>,
    (owner, name, number, thread): (String, String, u64, String),
    resolved: bool,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    require_thread(&state, &key, &thread)?;
    state.github.set_thread_resolved(&thread, resolved).await?;
    state.resync(key);
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Refuses a thread that GitHub would refuse with an opaque error.
fn require_thread_place(t: &NewThread) -> ApiResult<()> {
    require_body(&t.body)?;
    if t.path.is_empty() {
        return Err(refuse(StatusCode::BAD_REQUEST, "the path is empty".into()));
    }
    if t.line == Some(0) || t.start_line == Some(0) {
        return Err(refuse(
            StatusCode::BAD_REQUEST,
            "lines are numbered from 1".into(),
        ));
    }
    match (t.start_line, t.line) {
        (None, _) if t.start_side.is_some() => Err(refuse(
            StatusCode::BAD_REQUEST,
            "a start side needs a start line".into(),
        )),
        (Some(_), None) => Err(refuse(
            StatusCode::BAD_REQUEST,
            "a comment on the whole file has no start line".into(),
        )),
        (Some(_), Some(_)) if t.start_side == Some(Side::Right) && t.side == Side::Left => {
            Err(refuse(
                StatusCode::BAD_REQUEST,
                "a range can't go from the new side to the old one".into(),
            ))
        }
        (Some(start), Some(end)) if t.start_side.unwrap_or(t.side) == t.side && start >= end => {
            Err(refuse(
                StatusCode::BAD_REQUEST,
                "the start line must come before the line".into(),
            ))
        }
        _ => Ok(()),
    }
}

/// Refuses `comment` unless it's the GraphQL ID of one of the viewer's
/// pending comments on the PR, so that a request can only change the PR
/// it names.
fn require_pending_comment(state: &State, key: &PrKey, comment: &str) -> ApiResult<()> {
    if !state.db.has_pending_comment(key, comment)? {
        return Err(refuse(
            StatusCode::NOT_FOUND,
            format!(
                "{comment} is not a pending comment on {}#{}",
                key.repo, key.number
            ),
        ));
    }
    Ok(())
}

/// Adds a thread to the viewer's pending review, starting one if needed.
async fn add_review_thread(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
    Json(t): Json<NewThread>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    require_thread_place(&t)?;
    {
        let _lock = state.lock_review(&key).await;
        state
            .github
            .add_to_review(&key, ReviewItem::Thread(&t))
            .await?;
    }
    state.resync(key);
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn edit_review_comment(
    AxState(state): St,
    Path((owner, name, number, comment)): Path<(String, String, u64, String)>,
    Json(c): Json<NewComment>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    require_pending_comment(&state, &key, &comment)?;
    require_body(&c.body)?;
    {
        let _lock = state.lock_review(&key).await;
        state.github.edit_review_comment(&comment, &c.body).await?;
    }
    state.resync(key);
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn delete_review_comment(
    AxState(state): St,
    Path((owner, name, number, comment)): Path<(String, String, u64, String)>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    require_pending_comment(&state, &key, &comment)?;
    {
        let _lock = state.lock_review(&key).await;
        state.github.delete_review_comment(&comment).await?;
    }
    state.resync(key);
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn submit_review(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
    Json(s): Json<SubmitReview>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    {
        let _lock = state.lock_review(&key).await;
        let pending = state.github.pending_review(&key).await?;
        if let Some(why) = submit_blocker(s.event, &s.body, pending.comments) {
            return Err(refuse(StatusCode::BAD_REQUEST, why.into()));
        }
        state.github.submit_review(&pending, &s).await?;
    }
    state.resync(key);
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The reviewer picker's changes: adds, then removes, then a resync
/// even when GitHub refused so the page settles on what's true. The
/// first error comes back to the page.
async fn change_reviewers(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
    Json(c): Json<ReviewerChange>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    let mut result = Ok(());
    if !c.add_users.is_empty() || !c.add_teams.is_empty() {
        result = state
            .github
            .request_reviewers(&key, &c.add_users, &c.add_teams)
            .await;
    }
    if !c.remove_users.is_empty() || !c.remove_teams.is_empty() {
        let removed = state
            .github
            .remove_review_requests(&key, &c.remove_users, &c.remove_teams)
            .await;
        if result.is_ok() {
            result = removed;
        }
    }
    state.resync(key);
    result?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
struct CandidatesQuery {
    #[serde(default)]
    q: String,
}

/// Who the reviewer picker can offer on the PR.
async fn reviewer_candidates(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
    Query(q): Query<CandidatesQuery>,
) -> ApiResult<Json<ReviewerCandidates>> {
    let key = writable(owner, name, number, &state)?;
    Ok(Json(state.github.reviewer_candidates(&key, &q.q).await?))
}

/// An asynchronous merge the merge box started, so that the progress
/// endpoint can report on it and clean up its branches. `State::merges`
/// keeps them by the ID the page polls.
pub struct PendingMerge {
    /// The PR the merge was started on.
    key: PrKey,
    /// The head branches to delete once the merge lands — the PR's and
    /// the open PRs' below it in its GitHub stack — as (branch, ref ID).
    delete: Vec<(String, String)>,
    /// GitHub's terminal answer when it came with the request itself;
    /// `None` while the merge runs and the endpoint asks GitHub.
    terminal: Option<MergeStatus>,
    /// The landed merge's branches were deleted already, or are being.
    cleaned: bool,
    /// The merge ended and its branches are deleted: nothing is left to do
    /// for it.
    settled: bool,
    /// When the merge was started. GitHub forgets a merge's result after
    /// a day, so grenadine does too.
    started: std::time::Instant,
}

/// An ID the merge progress endpoint accepts: GitHub's merge-async
/// UUIDs, or a synthesized `done-*` for merges that finished at once.
fn is_merge_uuid(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// The next synthesized merge ID, for merge-async requests GitHub
/// answered terminally already, which carry no UUID.
static LOCAL_MERGE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Remembers a merge under `uuid`, or under a synthesized ID when the
/// request finished at once, and returns the ID the page polls.
fn remember_merge(
    state: &State,
    key: PrKey,
    delete: Vec<(String, String)>,
    result: MergeAsync,
) -> String {
    let (uuid, terminal) = match result {
        MergeAsync::Pending(uuid) => (uuid, None),
        MergeAsync::Done(status) => (
            format!(
                "done-{}",
                LOCAL_MERGE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ),
            Some(status),
        ),
    };
    let mut merges = state.merges.lock().unwrap();
    merges.retain(|_, p| p.started.elapsed() < std::time::Duration::from_secs(86400));
    merges.insert(
        uuid.clone(),
        PendingMerge {
            key,
            delete,
            terminal,
            cleaned: false,
            settled: false,
            started: std::time::Instant::now(),
        },
    );
    uuid
}

/// How long a merge that the page polls holds up a restart: somewhat
/// longer than the page polls. The page may be closed, and then nothing
/// asks how the merge went.
const MERGE_BUSY: std::time::Duration =
    MERGE_POLL_LIMIT.saturating_add(std::time::Duration::from_secs(60));

/// The PRs whose merge a restart would forget, along with the branches to
/// delete once it lands.
pub fn busy_merges(state: &State) -> Vec<PrKey> {
    let mut keys = state.starting_merges.lock().unwrap().clone();
    keys.extend(
        state
            .merges
            .lock()
            .unwrap()
            .values()
            .filter(|p| !p.settled && p.started.elapsed() < MERGE_BUSY)
            .map(|p| p.key.clone()),
    );
    keys.sort();
    keys.dedup();
    keys
}

/// Has the PR count as being merged until it's dropped: while GitHub is
/// asked to merge it, before `remember_merge`.
struct StartingMerge<'a>(&'a State, PrKey);

impl StartingMerge<'_> {
    fn new<'a>(state: &'a State, key: &PrKey) -> StartingMerge<'a> {
        state.starting_merges.lock().unwrap().push(key.clone());
        StartingMerge(state, key.clone())
    }
}

impl Drop for StartingMerge<'_> {
    fn drop(&mut self) {
        let mut starting = self.0.starting_merges.lock().unwrap();
        if let Some(i) = starting.iter().position(|k| *k == self.1) {
            starting.swap_remove(i);
        }
    }
}

async fn merge(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
    Json(m): Json<MergeRequest>,
) -> ApiResult<Json<Merged>> {
    let key = writable(owner, name, number, &state)?;
    if !is_sha(&m.head_oid) {
        return Err(refuse(StatusCode::BAD_REQUEST, "bad head_oid".into()));
    }
    let _starting = StartingMerge::new(&state, &key);
    let delete = match m.delete_branch {
        true => state.github.merge_refs(&key).await?,
        false => Vec::new(),
    };
    // GitHub breaks the long lines of a squash commit's message without
    // joining the rest, so they're rewrapped first.
    let commit = match m.title.zip(m.body) {
        Some((title, body)) if m.method == MergeMethod::Squash => {
            Some((title, reflow(&body, COMMIT_WIDTH)))
        }
        Some(commit) => Some(commit),
        None if m.method == MergeMethod::Squash => {
            // Not worth failing the merge for.
            let default = state.github.squash_message(&key).await;
            let default = default.unwrap_or_else(|e| {
                tracing::warn!("merging with GitHub's default message: {e:#}");
                None
            });
            default.and_then(|(title, body)| {
                let body = body.trim_end();
                let wrapped = reflow(body, COMMIT_WIDTH);
                // `reflow` also empties blank lines that have spaces, which
                // isn't worth replacing GitHub's message for.
                let changed = !wrapped
                    .lines()
                    .map(str::trim_end)
                    .eq(body.lines().map(str::trim_end));
                changed.then_some((title, wrapped))
            })
        }
        None => None,
    };
    let merged = state
        .github
        .merge_async(
            &key,
            "direct_merge",
            Some(m.method),
            &m.head_oid,
            commit.as_ref().map(|(t, b)| (t.as_str(), b.as_str())),
            m.bypass_rules,
        )
        .await;
    // A refused merge may be about a change the page doesn't show yet,
    // such as a push to the head.
    state.resync(key.clone());
    let uuid = remember_merge(&state, key, delete, merged?);
    Ok(Json(Merged { uuid }))
}

/// Re-runs the replaced runs that fail the checks for GitHub alone, on
/// the PR's head and on the heads of the open PRs below it in its GitHub
/// stack, which merging it merges too. The runs are read from GitHub
/// again, since the page's may be re-running already.
async fn rerun_checks(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    let pr = state.github.pr(&key).await?;
    let merge = pr.review.map(|r| r.merge);
    let below: Vec<_> = merge
        .iter()
        .flat_map(|m| m.stack.iter().flat_map(|s| &s.below))
        .collect();
    let runs: BTreeSet<u64> = merge
        .iter()
        .flat_map(|m| &m.stale_runs)
        .chain(below.iter().flat_map(|p| &p.stale_runs))
        .filter_map(|r| r.run_id)
        .collect();
    // The PRs below whose runs are re-run, which their own pages and
    // inbox rows show.
    let rerun_below: Vec<PrKey> = below
        .iter()
        .filter(|p| p.stale_runs.iter().any(|r| r.run_id.is_some()))
        .map(|p| PrKey {
            repo: key.repo.clone(),
            number: p.number,
        })
        .collect();
    let mut done = Ok(());
    for (i, &run) in runs.iter().enumerate() {
        done = state.github.rerun_workflow(&key.repo, run).await;
        if let Err(e) = done {
            // The runs re-run already stay re-run, which the error says.
            done = Err(match i {
                0 => e,
                _ => e.context(format!("Re-ran {i} of {} runs, then", runs.len())),
            });
            break;
        }
    }
    state.resync(key);
    for below in rerun_below {
        state.resync(below);
    }
    done?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// How the merge GitHub runs as `uuid` is doing. A merged merge's
/// branches are deleted on its first `merged` report.
async fn merge_progress(
    AxState(state): St,
    Path((owner, name, number, uuid)): Path<(String, String, u64, String)>,
) -> ApiResult<Json<MergeProgress>> {
    let key = writable(owner, name, number, &state)?;
    if !is_merge_uuid(&uuid) {
        return Err(refuse(StatusCode::NOT_FOUND, "no such merge".into()));
    }
    let status = {
        let pending = state
            .merges
            .lock()
            .unwrap()
            .get(&uuid)
            .map(|p| (p.key.clone(), p.terminal.clone()));
        match pending {
            Some((k, _)) if k != key => {
                return Err(refuse(StatusCode::NOT_FOUND, "no such merge".into()));
            }
            Some((_, Some(status))) => Some(status),
            Some((_, None)) => None,
            None => return Err(refuse(StatusCode::NOT_FOUND, "no such merge".into())),
        }
    };
    let status = match status {
        Some(status) => status,
        None => state.github.merge_progress(&key, &uuid).await?,
    };
    if status != MergeStatus::Pending
        && let Some(p) = state.merges.lock().unwrap().get_mut(&uuid)
    {
        p.terminal = Some(status.clone());
        // A landed merge's branches are still to be deleted.
        p.settled |= status != MergeStatus::Merged;
    }
    if matches!(status, MergeStatus::Failed(_) | MergeStatus::Enqueued) {
        state.resync(key.clone());
    }
    if status != MergeStatus::Merged {
        return Ok(Json(MergeProgress {
            status,
            warning: None,
        }));
    }
    // The merge landed: delete the remembered branches once, then keep
    // reporting the result for later polls.
    let delete = {
        let mut merges = state.merges.lock().unwrap();
        match merges.get_mut(&uuid) {
            Some(p) if !p.cleaned => {
                p.cleaned = true;
                Some(std::mem::take(&mut p.delete))
            }
            _ => None,
        }
    };
    let mut warning = None;
    if let Some(delete) = delete {
        let mut failed = Vec::new();
        for (branch, ref_id) in delete {
            if let Err(e) = state.github.delete_ref(&key.repo, &ref_id).await {
                failed.push(format!("{branch}: {e:#}"));
            }
        }
        if let Some(p) = state.merges.lock().unwrap().get_mut(&uuid) {
            p.settled = true;
        }
        if !failed.is_empty() {
            warning = Some(format!(
                "Merged, but the branch wasn't deleted: {}",
                failed.join("; ")
            ));
        }
    }
    state.resync(key);
    Ok(Json(MergeProgress { status, warning }))
}

async fn enqueue(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
    Json(e): Json<Enqueue>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    if !is_sha(&e.head_oid) {
        return Err(refuse(StatusCode::BAD_REQUEST, "bad head_oid".into()));
    }
    if state.github.in_stack(&key).await? {
        if e.jump {
            return Err(refuse(
                StatusCode::BAD_REQUEST,
                "a stacked PR can't jump the queue".into(),
            ));
        }
        let _starting = StartingMerge::new(&state, &key);
        let done = state
            .github
            .merge_async(&key, "merge_queue", None, &e.head_oid, None, false)
            .await;
        state.resync(key.clone());
        let uuid = remember_merge(&state, key, Vec::new(), done?);
        return Ok(Json(Some(Merged { uuid })).into_response());
    }
    let done = state.github.enqueue(&key, &e).await;
    state.resync(key);
    done?;
    Ok(Json(None::<Merged>).into_response())
}

async fn dequeue(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    let done = state.github.dequeue(&key).await;
    state.resync(key);
    done?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn enable_auto_merge(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
    Json(m): Json<AutoMerge>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    if !is_sha(&m.head_oid) {
        return Err(refuse(StatusCode::BAD_REQUEST, "bad head_oid".into()));
    }
    let done = state.github.enable_auto_merge(&key, &m).await;
    state.resync(key);
    done?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn disable_auto_merge(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    let done = state.github.disable_auto_merge(&key).await;
    state.resync(key);
    done?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn discard_review(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    {
        let _lock = state.lock_review(&key).await;
        state.github.discard_review(&key).await?;
    }
    state.resync(key);
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn resolve_thread(
    AxState(state): St,
    Path(path): Path<(String, String, u64, String)>,
) -> ApiResult<Response> {
    set_resolved(state, path, true).await
}

async fn unresolve_thread(
    AxState(state): St,
    Path(path): Path<(String, String, u64, String)>,
) -> ApiResult<Response> {
    set_resolved(state, path, false).await
}

/// Syncs the PR's stack-mates that changed since their last sync, going by
/// what the stack says about them, so that clicking through the stack is
/// fast. Stack-mates in a background-syncing inbox are left to the
/// poller.
fn prefetch_stack(state: &Arc<State>, pr: &PrDetail) -> ApiResult<()> {
    let Some(stack) = &pr.stack else {
        return Ok(());
    };
    for mate in stack
        .prs
        .iter()
        .filter(|p| p.number != pr.summary.key.number)
    {
        let key = PrKey {
            repo: pr.summary.key.repo.clone(),
            number: mate.number,
        };
        // A sync stores a newer updatedAt than the stack saw, so only an
        // older one means the mate changed since.
        let stale = state
            .db
            .sync_mark(&key)?
            .is_none_or(|m| m.updated_at < mate.updated_at);
        if stale && !state.db.in_background_inbox(&key)? {
            state.sync_once(key);
        }
    }
    Ok(())
}

fn is_sha(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Commits, blobs and images never change, so their responses can be cached
/// forever.
fn immutable<T: IntoResponse>(body: T) -> Response {
    (
        [(header::CACHE_CONTROL, "public, max-age=31536000, immutable")],
        body,
    )
        .into_response()
}

#[derive(Deserialize)]
struct ChangesQuery {
    repo: String,
    from: String,
    to: String,
}

async fn changes(AxState(state): St, Query(q): Query<ChangesQuery>) -> ApiResult<Response> {
    if !is_sha(&q.from) || !is_sha(&q.to) {
        return Ok((
            StatusCode::BAD_REQUEST,
            "from and to must be full commit SHAs",
        )
            .into_response());
    }
    let Some(repo) = state.repo(&q.repo) else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let files = tokio::task::spawn_blocking(move || repo.changed_files(&q.from, &q.to)).await??;
    Ok(immutable(Json(Changes { files })))
}

async fn blobs(AxState(state): St, Json(req): Json<BlobsRequest>) -> ApiResult<Response> {
    if !req.ids.iter().all(|id| is_sha(id)) {
        return Ok((StatusCode::BAD_REQUEST, "ids must be full blob SHAs").into_response());
    }
    let Some(repo) = state.repo(&req.repo) else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let blobs = tokio::task::spawn_blocking(move || repo.blobs(&req.ids)).await??;
    Ok(Json(BlobsResponse { blobs }).into_response())
}

/// The poller's current progress; pages fetch it once and then follow the
/// SyncStatus events.
async fn sync_status(AxState(state): St) -> Json<grenadine_core::api::SyncStatus> {
    Json(state.sync_status.lock().unwrap().clone())
}

/// What the GitHub client spent and where the limits stand, for the
/// Debug tab.
async fn github_usage(AxState(state): St) -> Json<grenadine_core::api::GitHubUsage> {
    Json(state.github.usage())
}

/// The machine's and sessions' resource use, for the Debug tab.
async fn system_stats(AxState(state): St) -> ApiResult<Json<grenadine_core::api::SystemStats>> {
    let sessions = state.db.agents()?;
    let cgroup = crate::system::agent_cgroup(&state).await;
    let stats = tokio::task::spawn_blocking(move || {
        crate::system::sample(&state, &sessions, cgroup.as_deref())
    })
    .await?;
    Ok(Json(stats))
}

/// Where the server's update to a newer version stands.
async fn update_status(AxState(state): St) -> Json<grenadine_core::api::UpdateStatus> {
    Json(state.update.status())
}

/// What an update would bring.
async fn check_update(AxState(state): St) -> ApiResult<Json<grenadine_core::api::UpdateCheck>> {
    Ok(Json(crate::update::check(&state).await?))
}

async fn start_update(AxState(state): St) -> ApiResult<StatusCode> {
    accepted(crate::update::start(&state), "can't start an update now")
}

/// Restarts into the waiting update without waiting any longer.
async fn force_update(AxState(state): St) -> ApiResult<StatusCode> {
    accepted(state.update.force(), "no update is waiting")
}

/// Drops the update being built or waiting, or dismisses a failed one.
async fn cancel_update(AxState(state): St) -> ApiResult<StatusCode> {
    accepted(crate::update::cancel(&state), "no update can be cancelled")
}

fn accepted(ok: bool, otherwise: &str) -> ApiResult<StatusCode> {
    if !ok {
        return Err(refuse(StatusCode::CONFLICT, otherwise.into()));
    }
    Ok(StatusCode::ACCEPTED)
}

/// How often a socket of events gets a [`PING`].
const PING_EVERY: Duration = Duration::from_secs(15);

/// `events` with a [`PING`] every `every` among them; it ends when
/// `events` does.
fn with_pings(events: impl Stream<Item = String>, every: Duration) -> impl Stream<Item = String> {
    let start = tokio::time::Instant::now() + every;
    let pings =
        IntervalStream::new(tokio::time::interval_at(start, every)).map(|_| Some(PING.to_owned()));
    events
        .map(Some)
        .chain(tokio_stream::once(None))
        .merge(pings)
        .map_while(|message| message)
}

/// Sends the page each of `events` as a text message, with pings among
/// them, until the events end or the page goes away. The event streams
/// are WebSockets because a browser only keeps six HTTP connections to a
/// server: as server-sent events, three tabs' streams took them all and
/// every further request waited forever.
async fn send_events(mut socket: WebSocket, events: impl Stream<Item = String>) {
    let mut messages = std::pin::pin!(with_pings(events, PING_EVERY));
    loop {
        tokio::select! {
            message = messages.next() => {
                let Some(text) = message else { break };
                if socket.send(Message::Text(text.into())).await.is_err() {
                    return;
                }
            }
            received = socket.recv() => match received {
                // The page sends nothing; axum answers pings itself.
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
        }
    }
    let _ = socket.send(Message::Close(None)).await;
}

const CROSS_ORIGIN_EVENTS: &str = "cross-origin events connection";

/// The server's events as JSON; the stream ends on shutdown so that open
/// connections don't block the server's graceful shutdown.
fn event_stream(state: &State) -> impl Stream<Item = String> + use<> {
    let shutdown = state.shutdown.clone();
    futures::StreamExt::take_until(
        BroadcastStream::new(state.events.subscribe()).filter_map(|e| {
            // A lagging receiver misses events; tell it to refetch everything.
            let e = e.unwrap_or(grenadine_core::api::ServerEvent::InboxesChanged);
            serde_json::to_string(&e).ok()
        }),
        shutdown.cancelled_owned(),
    )
}

/// The PR keys a `watch` parameter names: `pr/<owner>/<name>/<number>`.
/// Malformed values and unconfigured repositories are ignored.
fn watch_keys(state: &State, query: &[(String, String)]) -> Vec<PrKey> {
    query
        .iter()
        .filter(|(k, _)| k == "watch")
        .filter_map(|(_, v)| v.strip_prefix("pr/"))
        .filter_map(|v| {
            let (repo, number) = v.rsplit_once('/')?;
            let key = PrKey {
                repo: repo.to_owned(),
                number: number.parse().ok()?,
            };
            state.repos.contains(&key.repo).then_some(key)
        })
        .collect()
}

/// The server's events from now on, and a watch on the PRs that `query`
/// names for as long as the caller keeps it: its `watch` parameters are
/// the PRs the page is showing. A watched PR the background inboxes
/// don't cover gets a sync, however often it synced before, and the
/// polls keep it fresh while it's watched.
fn watch_events(
    state: &Arc<State>,
    query: &[(String, String)],
) -> (crate::sync::Watch, impl Stream<Item = String> + use<>) {
    let keys = watch_keys(state, query);
    for key in &keys {
        // A database error doesn't block the stream; it only skips the
        // watch's sync.
        if !state.db.in_background_inbox(key).unwrap_or(true) {
            state.sync_once(key.clone());
        }
    }
    (state.watch(keys), event_stream(state))
}

async fn events(
    AxState(state): St,
    Query(query): Query<Vec<(String, String)>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !same_origin(&headers) {
        return (StatusCode::FORBIDDEN, CROSS_ORIGIN_EVENTS).into_response();
    }
    let (watch, events) = watch_events(&state, &query);
    // The socket's task holds the watch, so a dropped connection, a
    // closed tab or a reload unregisters it.
    ws.on_upgrade(move |socket| async move {
        send_events(socket, events).await;
        drop(watch);
    })
}

/// The configured repositories, for the page's repository pickers.
async fn repos(AxState(state): St) -> Json<Vec<String>> {
    Json(state.repos.slugs())
}

/// The saved list of repositories, for the settings: also the ones whose
/// clone can't be used.
async fn clones(AxState(state): St) -> ApiResult<Json<Vec<CloneInfo>>> {
    Ok(Json(crate::repos::list(&state)?))
}

/// Adds a clone to the list and returns its `owner/name`.
async fn add_clone(AxState(state): St, Json(new): Json<NewClone>) -> ApiResult<Json<String>> {
    match crate::repos::add(&state, &new.spec).await {
        Ok(slug) => Ok(Json(slug)),
        Err(e) => Err(refuse(StatusCode::BAD_REQUEST, format!("{e:#}"))),
    }
}

async fn remove_clone(
    AxState(state): St,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let slug = format!("{owner}/{name}");
    let removed = tokio::task::spawn_blocking(move || crate::repos::remove(&state, &slug));
    match removed.await.map_err(anyhow::Error::from)?? {
        Removed::Yes => Ok(StatusCode::NO_CONTENT),
        Removed::NotListed => Err(refuse(
            StatusCode::NOT_FOUND,
            "the repository isn't in the list".into(),
        )),
        Removed::Busy(why) => Err(refuse(StatusCode::CONFLICT, why)),
    }
}

/// The settings for every repository.
async fn global_settings(AxState(state): St) -> ApiResult<Json<GlobalSettings>> {
    Ok(Json(state.db.global_settings()?))
}

async fn set_global_settings(
    AxState(state): St,
    Json(settings): Json<GlobalSettings>,
) -> ApiResult<StatusCode> {
    state.db.set_global_settings(&settings)?;
    state.send(ServerEvent::GlobalSettingsChanged);
    Ok(StatusCode::NO_CONTENT)
}

async fn repo_settings(
    AxState(state): St,
    Path((owner, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    let repo = format!("{owner}/{name}");
    if !state.repos.contains(&repo) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    Ok(Json(state.db.repo_settings(&repo)?).into_response())
}

async fn set_repo_settings(
    AxState(state): St,
    Path((owner, name)): Path<(String, String)>,
    Json(settings): Json<RepoSettings>,
) -> ApiResult<Response> {
    let repo = format!("{owner}/{name}");
    if !state.repos.contains(&repo) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let old = state.db.repo_settings(&repo)?;
    let settings = match auto_review::to_save(&old, settings, agent::now()) {
        Ok(s) => s,
        Err(e) => return Ok((StatusCode::BAD_REQUEST, e).into_response()),
    };
    if settings.review_backend != old.review_backend
        && !state.agents.offered(settings.review_backend).await
    {
        let message = format!(
            "{} isn't installed on the server",
            settings.review_backend.label()
        );
        return Ok((StatusCode::BAD_REQUEST, message).into_response());
    }
    for (b, m) in &settings.review_models {
        if !state.agents.offers(*b, Some(m)).await {
            let message = format!("{} doesn't offer that model", b.label());
            return Ok((StatusCode::BAD_REQUEST, message).into_response());
        }
    }
    state.db.set_repo_settings(&repo, &settings)?;
    state.send(ServerEvent::RepoSettingsChanged(repo));
    // Reviews that were just turned on look for PRs right away.
    state.poke.notify_one();
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn auto_reviews(AxState(state): St) -> ApiResult<Json<Vec<AutoReviewEntry>>> {
    Ok(Json(state.db.auto_reviews()?))
}

/// The review `id`, with what its session said once it's deleted.
async fn auto_review(AxState(state): St, Path(id): Path<i64>) -> ApiResult<Response> {
    let Some(review) = state.db.auto_review(id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let (saved, events) = match state.db.auto_review_transcript(id)? {
        Some((saved, events)) => (Some(saved), events),
        None => (None, Vec::new()),
    };
    Ok(Json(AutoReviewDetail {
        review,
        saved,
        events,
    })
    .into_response())
}

/// The PR's auto-reviews, newest first.
async fn pr_auto_reviews(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
) -> ApiResult<Json<Vec<AutoReviewEntry>>> {
    let key = PrKey {
        repo: format!("{owner}/{name}"),
        number,
    };
    Ok(Json(state.db.auto_reviews_of(&key)?))
}

/// Queues a review of the PR, which starts as soon as there's room.
async fn ask_auto_review(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
) -> ApiResult<Response> {
    let key = writable(owner, name, number, &state)?;
    match auto_review::ask(&state, &key).await? {
        Ok(_) => Ok(StatusCode::NO_CONTENT.into_response()),
        Err(why) => {
            let status = match why {
                auto_review::Refused::NotYours => StatusCode::FORBIDDEN,
                _ => StatusCode::CONFLICT,
            };
            Err(refuse(status, why.to_string()))
        }
    }
}

/// Cancels a queued or running review.
async fn cancel_auto_review(AxState(state): St, Path(id): Path<i64>) -> ApiResult<Response> {
    if state.db.auto_review(id)?.is_none() {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    if !auto_review::cancel(&state, id).await? {
        return Err(refuse(
            StatusCode::CONFLICT,
            "the review isn't queued or running".into(),
        ));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn agents(AxState(state): St) -> ApiResult<Json<Vec<AgentSession>>> {
    let mut sessions = state.db.agents()?;
    for s in &mut sessions {
        s.unstaged = state.agents.unstaged.get(&s.id);
    }
    Ok(Json(sessions))
}

/// The backends, with the models each offers.
async fn agent_backends(AxState(state): St) -> Json<Vec<AgentBackendInfo>> {
    Json(state.agents.backends().await)
}

const UNKNOWN_MODE: &str = "the backend has no such permission mode";
const UNKNOWN_OPTION: &str = "unknown approval option";

/// Whether `backend` offers `model` and `mode`; the response when not.
async fn offers(
    state: &State,
    backend: grenadine_core::api::AgentBackend,
    model: Option<&str>,
    mode: &PermissionMode,
) -> Option<Response> {
    if !backend.has_mode(mode.as_str()) {
        return Some((StatusCode::BAD_REQUEST, UNKNOWN_MODE).into_response());
    }
    if !state.agents.offers(backend, model).await {
        let message = format!("{} doesn't offer that model", backend.label());
        return Some((StatusCode::BAD_REQUEST, message).into_response());
    }
    None
}

#[derive(Deserialize)]
struct SlashCommandsQuery {
    repo: String,
    backend: grenadine_core::api::AgentBackend,
}

/// The commands a new session's prompt in the repository can start with.
async fn slash_commands(
    AxState(state): St,
    Query(q): Query<SlashCommandsQuery>,
) -> ApiResult<Response> {
    if !can_start_in(&state, &q.repo) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    Ok(Json(crate::slash_commands::list(
        &state, &q.repo, q.backend, None,
    )?)
    .into_response())
}

/// The commands the session's next prompt can start with.
async fn agent_slash_commands(AxState(state): St, Path(id): Path<String>) -> ApiResult<Response> {
    let Some(session) = find_agent(&state, &id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let list = crate::slash_commands::list(&state, &session.repo, session.backend, Some(&id))?;
    Ok(Json(list).into_response())
}

/// Whether sessions can start in `repo`: a configured repository, or
/// none for a general session.
fn can_start_in(state: &State, repo: &str) -> bool {
    repo == GENERAL || state.repos.contains(repo)
}

async fn create_agent(AxState(state): St, Json(req): Json<NewAgent>) -> ApiResult<Response> {
    if let Some(r) = check_new_agent(&state, &req).await {
        return Ok(r);
    }
    Ok(Json(agent::create(&state, req).await?).into_response())
}

/// The response refusing to start `req`, if it can't be started: from
/// the form, or from a handoff's approval card.
async fn check_new_agent(state: &Arc<State>, req: &NewAgent) -> Option<Response> {
    if req.terminal_only {
        if !req.prompt.trim().is_empty() || !req.images.is_empty() || !req.attachments.is_empty() {
            return Some(
                (
                    StatusCode::BAD_REQUEST,
                    "a terminal-only session starts without a prompt",
                )
                    .into_response(),
            );
        }
    } else if req.prompt.trim().is_empty() {
        return Some((StatusCode::BAD_REQUEST, "the prompt is empty").into_response());
    }
    if let Some(d) = &req.draft
        && (d.is_empty() || d.len() > 64 || !d.bytes().all(|b| b.is_ascii_alphanumeric()))
    {
        return Some((StatusCode::BAD_REQUEST, "not a valid draft id").into_response());
    }
    if let Some(e) = agent::check_images(&req.images) {
        return Some((StatusCode::BAD_REQUEST, e).into_response());
    }
    // A repeated start of a draft returns the session the first start
    // started, which claimed the uploads. Checked while no start is
    // claiming, so a start that's halfway doesn't look like gone uploads.
    let starting = state.agents.starting.lock().await;
    let started = || {
        req.draft
            .as_ref()
            .is_some_and(|d| state.db.agent_by_draft(d).ok().flatten().is_some())
    };
    if let Some(e) = attachments::check(state.agents.uploads(), &req.attachments)
        && !started()
    {
        return Some((StatusCode::BAD_REQUEST, e).into_response());
    }
    drop(starting);
    if let Some(r) = offers(
        state,
        req.backend,
        req.model.as_deref(),
        &req.permission_mode,
    )
    .await
    {
        return Some(r);
    }
    if !can_start_in(state, &req.repo) {
        return Some((StatusCode::BAD_REQUEST, "not a configured repository").into_response());
    }
    if !state.agents.offered(req.backend).await {
        let message = format!("{} isn't installed on the server", req.backend.label());
        return Some((StatusCode::BAD_REQUEST, message).into_response());
    }
    None
}

async fn cleanup(AxState(state): St) -> ApiResult<Json<CleanupState>> {
    Ok(Json(cleanup::cleanup_state(&state)?))
}

async fn delete_cleanup_item(AxState(state): St, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    if !state.db.delete_cleanup_item(id)? {
        return Ok(StatusCode::NOT_FOUND);
    }
    state.send(ServerEvent::CleanupChanged);
    Ok(StatusCode::NO_CONTENT)
}

/// Hands cleanup items off to a new agent session, which starts in plan
/// mode.
async fn create_cleanup_session(
    AxState(state): St,
    Json(req): Json<NewCleanupSession>,
) -> ApiResult<Response> {
    if let Some(r) = offers(
        &state,
        req.backend,
        req.model.as_deref(),
        &PermissionMode::plan(),
    )
    .await
    {
        return Ok(r);
    }
    if !can_start_in(&state, &req.repo) {
        return Ok((StatusCode::BAD_REQUEST, "not a configured repository").into_response());
    }
    Ok(match cleanup::hand_off(&state, req).await? {
        Some(session) => Json(session).into_response(),
        None => (StatusCode::BAD_REQUEST, "no such cleanup items").into_response(),
    })
}

/// The session, if `id` names one.
fn find_agent(state: &State, id: &str) -> ApiResult<Option<AgentSession>> {
    if !agent::valid_id(id) {
        return Ok(None);
    }
    Ok(state.db.agent(id)?)
}

async fn agent(AxState(state): St, Path(id): Path<String>) -> ApiResult<Response> {
    Ok(match find_agent(&state, &id)? {
        Some(mut a) => {
            a.unstaged = state.agents.unstaged.get(&a.id);
            Json(a).into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    })
}

/// The unstaged changes in the session's worktree; none while the
/// worktree is being created or once it is gone.
async fn agent_changes(AxState(state): St, Path(id): Path<String>) -> ApiResult<Response> {
    let Some(session) = find_agent(&state, &id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let worktree = std::path::PathBuf::from(&session.worktree);
    let Some(repo) = state
        .repo(&session.repo)
        .filter(|_| session.status != AgentStatus::Creating && worktree.is_dir())
    else {
        return Ok(Json(WorktreeChanges::default()).into_response());
    };
    let files = tokio::task::spawn_blocking(move || repo.worktree_changes(&worktree)).await??;
    Ok(Json(WorktreeChanges { files }).into_response())
}

/// The sessions associated with the PR, oldest first.
async fn pr_agents(
    AxState(state): St,
    Path((owner, name, number)): Path<(String, String, u64)>,
) -> ApiResult<Json<Vec<AgentSession>>> {
    let mut sessions = state.db.pr_agents(&PrKey {
        repo: format!("{owner}/{name}"),
        number,
    })?;
    for s in &mut sessions {
        s.unstaged = state.agents.unstaged.get(&s.id);
    }
    Ok(Json(sessions))
}

/// The sessions associated with each PR that has any, for the inbox
/// rows.
async fn inbox_agents(AxState(state): St) -> ApiResult<Json<Vec<PrAgentDots>>> {
    Ok(Json(state.db.inbox_agents()?))
}

/// The PRs the session started from or opened, as of the last poll.
async fn agent_prs(AxState(state): St, Path(id): Path<String>) -> ApiResult<Response> {
    if find_agent(&state, &id)?.is_none() {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    Ok(Json(state.db.agent_pr_list(&id)?).into_response())
}

/// What runs in the session, for its Processes tab.
async fn processes(AxState(state): St, Path(id): Path<String>) -> ApiResult<Response> {
    if find_agent(&state, &id)?.is_none() {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let cgroup = crate::system::agent_cgroup(&state).await;
    let processes = tokio::task::spawn_blocking(move || {
        crate::system::session_processes(&state, &id, cgroup.as_deref())
    })
    .await?;
    Ok(Json(processes).into_response())
}

async fn terminals(AxState(state): St, Path(id): Path<String>) -> ApiResult<Response> {
    if find_agent(&state, &id)?.is_none() {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    Ok(Json(state.agents.terminals.list(&id)).into_response())
}

async fn open_terminal(AxState(state): St, Path(id): Path<String>) -> ApiResult<Response> {
    let Some(session) = find_agent(&state, &id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if !std::path::Path::new(&session.worktree).is_dir() {
        let why = if session.repo != GENERAL && session.base_sha.is_empty() {
            "the session's worktree isn't ready yet"
        } else {
            "the session's worktree is gone"
        };
        return Ok((StatusCode::CONFLICT, why).into_response());
    }
    Ok(Json(terminal::open(&state, &session)?).into_response())
}

async fn close_terminal(
    AxState(state): St,
    Path((id, terminal)): Path<(String, u64)>,
) -> StatusCode {
    if state.agents.terminals.close(&id, terminal) {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    }
}

/// Whether the request comes from one of the server's own pages. Browsers
/// let any page open a WebSocket to any server and only say where the
/// page is from, so without this any website could open a shell here.
fn same_origin(headers: &HeaderMap) -> bool {
    let value = |name| headers.get(name).and_then(|v| v.to_str().ok());
    let (Some(origin), Some(host)) = (value(header::ORIGIN), value(header::HOST)) else {
        return false;
    };
    origin
        .split_once("://")
        .is_some_and(|(_, authority)| authority.eq_ignore_ascii_case(host))
}

/// Refuses requests other than reads unless they come from the server's
/// own pages. Without this, any website open in the browser could post a
/// form here, e.g. to resolve a thread (cross-site request forgery).
/// Browsers send `Origin` with every such request, also with their own.
async fn same_origin_writes(req: axum::extract::Request, next: Next) -> Response {
    let read = matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS);
    if !read && !same_origin(req.headers()) {
        return (StatusCode::FORBIDDEN, "cross-origin request").into_response();
    }
    next.run(req).await
}

async fn terminal_socket(
    AxState(state): St,
    Path((id, terminal)): Path<(String, u64)>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    if !same_origin(&headers) {
        return (StatusCode::FORBIDDEN, "cross-origin terminal connection").into_response();
    }
    let Some(t) = state.agents.terminals.get(&id, terminal) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    ws.on_upgrade(move |socket| terminal::attach(state, t, socket))
}

async fn dictation_info(AxState(state): St) -> Json<DictationInfo> {
    Json(DictationInfo {
        available: state.dictation.available(),
    })
}

async fn dictation_socket(
    AxState(state): St,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    // The microphone's audio is the user's; other sites mustn't open one.
    if !same_origin(&headers) {
        return (StatusCode::FORBIDDEN, "cross-origin dictation").into_response();
    }
    if !state.dictation.available() {
        return (StatusCode::NOT_FOUND, "dictation is off").into_response();
    }
    ws.on_upgrade(move |socket| async move {
        crate::dictation::session(&state.dictation, socket).await;
    })
}

async fn delete_agent(AxState(state): St, Path(id): Path<String>) -> ApiResult<StatusCode> {
    // Not `find_agent`: a session whose backend this build doesn't know
    // can still be deleted.
    if !agent::valid_id(&id) {
        return Ok(StatusCode::NOT_FOUND);
    }
    // The deletion runs in a task of its own so that a page closing
    // mid-request doesn't stop it halfway.
    let state = state.clone();
    if !tokio::spawn(async move { agent::delete(&state, &id).await }).await?? {
        return Ok(StatusCode::NOT_FOUND);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn agent_message(
    AxState(state): St,
    Path(id): Path<String>,
    Json(msg): Json<AgentMessage>,
) -> ApiResult<Response> {
    let Some(session) = find_agent(&state, &id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    // An image or a file can say it all.
    if msg.prompt.trim().is_empty() && msg.images.is_empty() && msg.attachments.is_empty() {
        return Ok((StatusCode::BAD_REQUEST, "the prompt is empty").into_response());
    }
    if let Some(e) = agent::check_images(&msg.images) {
        return Ok((StatusCode::BAD_REQUEST, e).into_response());
    }
    if let Some(e) = attachments::check(state.agents.uploads(), &msg.attachments) {
        return Ok((StatusCode::BAD_REQUEST, e).into_response());
    }
    if let Some(r) = offers(
        &state,
        session.backend,
        msg.model.as_deref(),
        &msg.permission_mode,
    )
    .await
    {
        return Ok(r);
    }
    let images = agent::save_images(&state, &id, &msg.images).await?;
    let files = attachments::claim(
        state.agents.uploads(),
        state.agents.attachments(),
        &id,
        &msg.attachments,
    )
    .await?;
    agent::send_with_files(
        &state,
        &id,
        msg.prompt,
        images,
        files,
        msg.permission_mode,
        msg.model,
        msg.queue,
    );
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
struct UploadQuery {
    name: String,
}

/// Stores a file to go with a prompt that's being written; sending the
/// prompt with the upload's id claims it.
async fn upload(
    AxState(state): St,
    Query(q): Query<UploadQuery>,
    headers: HeaderMap,
    body: axum::body::Body,
) -> ApiResult<Response> {
    let Some(name) = attachments::safe_name(&q.name) else {
        return Ok((StatusCode::BAD_REQUEST, "not a usable file name").into_response());
    };
    let too_big = || {
        let limit = attachments::human_size(attachments::MAX_UPLOAD_BYTES);
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("files can be at most {limit}"),
        )
            .into_response()
    };
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    if length.is_some_and(|n| n > attachments::MAX_UPLOAD_BYTES) {
        return Ok(too_big());
    }
    match attachments::store(state.agents.uploads(), &name, body.into_data_stream()).await? {
        Some(up) => Ok(Json(up).into_response()),
        None => Ok(too_big()),
    }
}

/// An upload that's waiting for its prompt; 404 once it's gone, e.g.
/// because it expired.
async fn uploaded(AxState(state): St, Path(id): Path<String>) -> ApiResult<Response> {
    Ok(match attachments::upload(state.agents.uploads(), &id) {
        Some(up) => Json(up).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    })
}

/// Deletes an upload that was taken off its prompt.
async fn delete_upload(AxState(state): St, Path(id): Path<String>) -> ApiResult<StatusCode> {
    Ok(if attachments::delete(state.agents.uploads(), &id).await? {
        StatusCode::NO_CONTENT
    } else {
        StatusCode::NOT_FOUND
    })
}

/// A file sent with one of the session's prompts, as a download. They
/// never change.
async fn agent_attachment(
    AxState(state): St,
    Path((id, dir, name)): Path<(String, String, String)>,
) -> ApiResult<Response> {
    let Some(path) = attachments::file(state.agents.attachments(), &id, &dir, &name) else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(StatusCode::NOT_FOUND.into_response());
        }
        Err(e) => return Err(e.into()),
    };
    let size = file.metadata().await?.len();
    let body = axum::body::Body::from_stream(tokio_util::io::ReaderStream::new(file));
    Ok(immutable((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::CONTENT_LENGTH, size.to_string()),
            (header::CONTENT_DISPOSITION, content_disposition(&name)),
        ],
        body,
    )))
}

/// A `Content-Disposition` that downloads a file as `name`: a plain ASCII
/// fallback and the UTF-8 name percent-encoded (RFC 6266).
fn content_disposition(name: &str) -> String {
    let ascii: String = name
        .chars()
        .map(|c| match c {
            ' '..='~' if c != '"' && c != '\\' => c,
            _ => '_',
        })
        .collect();
    let encoded: String = name
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'-' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

/// An image sent with one of the session's prompts. Images never change.
async fn agent_image(
    AxState(state): St,
    Path((id, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    let Some((path, media_type)) = agent::image_file(&state, &id, &name) else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => Ok(immutable(([(header::CONTENT_TYPE, media_type)], bytes))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(StatusCode::NOT_FOUND.into_response())
        }
        Err(e) => Err(e.into()),
    }
}

async fn interrupt_agent(AxState(state): St, Path(id): Path<String>) -> ApiResult<StatusCode> {
    if find_agent(&state, &id)?.is_none() {
        return Ok(StatusCode::NOT_FOUND);
    }
    agent::interrupt(&state, &id);
    Ok(StatusCode::NO_CONTENT)
}

/// Marks the session as not waiting for the user, when the user says
/// that what its agent last asked is done with.
async fn clear_needs_input(AxState(state): St, Path(id): Path<String>) -> ApiResult<StatusCode> {
    if find_agent(&state, &id)?.is_none() {
        return Ok(StatusCode::NOT_FOUND);
    }
    crate::needs_input::clear(&state, &id);
    Ok(StatusCode::NO_CONTENT)
}

/// Lands the session's work once its turns are done; the outcome shows up
/// in its transcript. 409 while it is already wrapping up.
async fn wrap_up_agent(
    AxState(state): St,
    Path(id): Path<String>,
    Json(req): Json<WrapUp>,
) -> ApiResult<Response> {
    let Some(session) = find_agent(&state, &id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if let Some(r) = offers(
        &state,
        session.backend,
        req.model.as_deref(),
        &req.permission_mode,
    )
    .await
    {
        return Ok(r);
    }
    if session.repo != GENERAL && session.base_sha.is_empty() {
        return Ok((
            StatusCode::CONFLICT,
            "the session's worktree isn't ready yet",
        )
            .into_response());
    }
    if !agent::wrap_up(&state, &id, req).await {
        return Ok((StatusCode::CONFLICT, "the session is already wrapping up").into_response());
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Has a background job write a handoff from the session's transcript,
/// without a turn in the session; the proposal shows up in its
/// transcript. 409 while the session runs a turn or a handoff is being
/// written already.
async fn write_handoff(
    AxState(state): St,
    Path(id): Path<String>,
    Json(req): Json<WriteHandoff>,
) -> ApiResult<Response> {
    let Some(session) = find_agent(&state, &id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    if let Some(why) = handoff::refusal(&session) {
        return Ok((StatusCode::BAD_REQUEST, why).into_response());
    }
    if let Some(r) = offers(
        &state,
        session.backend,
        req.model.as_deref(),
        &req.permission_mode,
    )
    .await
    {
        return Ok(r);
    }
    if !state.agents.offered(session.backend).await {
        let message = format!("{} isn't installed on the server", session.backend.label());
        return Ok((StatusCode::BAD_REQUEST, message).into_response());
    }
    if !handoff::start(&state, &session, req)? {
        return Ok((
            StatusCode::CONFLICT,
            "the session is busy: wait for its turn or the handoff being written",
        )
            .into_response());
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Answers a handoff proposal written for the user: starts the session
/// as the form has it and returns it, or declines the proposal. 404
/// when it isn't waiting for an answer.
async fn answer_handoff(
    AxState(state): St,
    Path((id, proposal)): Path<(String, String)>,
    Json(answer): Json<AnswerHandoff>,
) -> ApiResult<Response> {
    let Some(session) = find_agent(&state, &id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    // Checked as the form's start would be, so a session that can't
    // start doesn't use up the proposal.
    if let Some(req) = &answer.start
        && let Some(r) = check_new_agent(&state, req).await
    {
        return Ok(r);
    }
    Ok(
        match handoff::answer(&state, &session, &proposal, answer).await? {
            handoff::Answered::NotFound => StatusCode::NOT_FOUND.into_response(),
            handoff::Answered::Declined => StatusCode::NO_CONTENT.into_response(),
            handoff::Answered::Started(child) => Json(*child).into_response(),
        },
    )
}

/// Answers a permission request; 404 when it isn't waiting anymore.
async fn approve(
    AxState(state): St,
    Path(id): Path<String>,
    Json(approval): Json<Approval>,
) -> ApiResult<Response> {
    let Some(session) = find_agent(&state, &id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    // The mode a plan approval carries goes on the turn, so it has to be
    // one the backend offers there.
    if let Some(mode) = &approval.mode
        && !session.backend.allows_after_plan(mode.as_str())
    {
        return Ok((StatusCode::BAD_REQUEST, UNKNOWN_MODE).into_response());
    }
    // A picked option says by its kind whether the tool use goes ahead.
    let allow = match &approval.option {
        None => approval.allow,
        Some(option) => match agent::offered_option(&state, &id, &approval.id, option) {
            Some(o) => o.kind.is_allow(),
            None => return Ok((StatusCode::BAD_REQUEST, UNKNOWN_OPTION).into_response()),
        },
    };
    // An edited handoff is checked as the form's start would be, so a
    // session it can't start doesn't use up the agent's request.
    if let Some(req) = approval.handoff.as_ref().filter(|_| allow)
        && let Some(r) = check_new_agent(&state, req).await
    {
        return Ok(r);
    }
    let decision = Decision {
        allow,
        message: approval.message,
        mode: approval.mode,
        option: approval.option,
        answers: approval.answers,
        handoff: approval.handoff,
    };
    Ok(if agent::approve(&state, &id, &approval.id, decision)? {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    })
}

/// The session's transcript so far, then its new events as they happen,
/// as JSON. The stream ends when the page falls behind; the page
/// reconnects and gets the whole transcript again.
fn agent_event_stream(state: &State, id: &str) -> ApiResult<impl Stream<Item = String> + use<>> {
    // Subscribe first so that nothing falls between the stored events and
    // the live ones; live events that were stored already are skipped.
    let (live, follow_ups) = state.agents.subscribe(id);
    let past = state.db.agent_events(id)?;
    let last = past.last().and_then(|e| e.seq).unwrap_or(0);
    let live = BroadcastStream::new(live)
        .map_while(Result::ok)
        .filter(move |e: &AgentEvent| e.seq.is_none_or(|s| s > last));
    let follow_ups = AgentEvent {
        seq: None,
        at: None,
        kind: AgentEventKind::FollowUps(follow_ups),
    };
    let events = tokio_stream::iter(past)
        .chain(tokio_stream::once(follow_ups))
        .chain(live)
        .filter_map(|e| serde_json::to_string(&e).ok());
    Ok(futures::StreamExt::take_until(
        events,
        state.shutdown.clone().cancelled_owned(),
    ))
}

async fn agent_events(
    AxState(state): St,
    Path(id): Path<String>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> ApiResult<Response> {
    if !same_origin(&headers) {
        return Ok((StatusCode::FORBIDDEN, CROSS_ORIGIN_EVENTS).into_response());
    }
    if find_agent(&state, &id)?.is_none() {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let events = agent_event_stream(&state, &id)?;
    Ok(ws.on_upgrade(move |socket| send_events(socket, events)))
}

/// An image of a session's transcript. Images never change once stored.
async fn image(AxState(state): St, Path(id): Path<String>) -> ApiResult<Response> {
    Ok(match state.db.agent_image(&id)? {
        Some((mime, data)) => immutable(([(header::CONTENT_TYPE, mime)], data)),
        None => StatusCode::NOT_FOUND.into_response(),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use grenadine_core::api::Side;

    #[tokio::test]
    async fn a_merge_is_busy_until_it_settles_or_its_page_gave_up() {
        let state = crate::sync::test_state();
        let key = |number| PrKey {
            repo: "o/n".into(),
            number,
        };
        let starting = StartingMerge::new(&state, &key(1));
        assert_eq!(busy_merges(&state), [key(1)]);
        let uuid = remember_merge(
            &state,
            key(1),
            Vec::new(),
            MergeAsync::Pending("u-1".into()),
        );
        drop(starting);
        remember_merge(
            &state,
            key(2),
            Vec::new(),
            MergeAsync::Done(MergeStatus::Merged),
        );
        assert_eq!(busy_merges(&state), [key(1), key(2)]);

        let settle = |uuid: &str| {
            state.merges.lock().unwrap().get_mut(uuid).unwrap().settled = true;
        };
        settle(&uuid);
        assert_eq!(busy_merges(&state), [key(2)]);

        let mut merges = state.merges.lock().unwrap();
        for p in merges.values_mut() {
            p.started = std::time::Instant::now().checked_sub(MERGE_BUSY).unwrap();
        }
        drop(merges);
        assert!(busy_merges(&state).is_empty());
    }

    #[test]
    fn thread_places_github_would_refuse_are_refused() {
        let thread = |start_side, start_line, line| NewThread {
            path: "src/lib.rs".into(),
            side: Side::Right,
            line,
            start_line,
            start_side,
            body: "Comment".into(),
        };
        let ok = |t: NewThread| require_thread_place(&t).is_ok();
        assert!(ok(thread(None, None, Some(4))));
        assert!(ok(thread(None, None, None)));
        assert!(ok(thread(None, Some(2), Some(4))));
        assert!(ok(thread(Some(Side::Right), Some(2), Some(4))));
        // Across the sides, the old line may have any number.
        assert!(ok(thread(Some(Side::Left), Some(9), Some(4))));
        assert!(!ok(thread(None, Some(0), Some(4))));
        assert!(!ok(thread(None, Some(4), Some(4))));
        assert!(!ok(thread(None, Some(5), Some(4))));
        assert!(!ok(thread(None, Some(2), None)));
        assert!(!ok(thread(Some(Side::Left), None, Some(4))));
        // GitHub only takes ranges that cross from the old side to the new.
        let back = NewThread {
            side: Side::Left,
            ..thread(Some(Side::Right), Some(2), Some(4))
        };
        assert!(!ok(back));
    }

    #[test]
    fn terminals_only_open_from_the_servers_pages() {
        let headers = |origin: Option<&str>, host: &str| {
            let mut h = HeaderMap::new();
            h.insert(header::HOST, host.parse().unwrap());
            if let Some(o) = origin {
                h.insert(header::ORIGIN, o.parse().unwrap());
            }
            h
        };
        assert!(same_origin(&headers(
            Some("http://127.0.0.1:8765"),
            "127.0.0.1:8765"
        )));
        assert!(same_origin(&headers(
            Some("https://Box.example"),
            "box.example"
        )));
        assert!(!same_origin(&headers(
            Some("http://evil.example"),
            "127.0.0.1:8765"
        )));
        assert!(!same_origin(&headers(
            Some("http://127.0.0.1:9999"),
            "127.0.0.1:8765"
        )));
        assert!(!same_origin(&headers(Some("null"), "127.0.0.1:8765")));
        assert!(!same_origin(&headers(None, "127.0.0.1:8765")));
    }

    #[tokio::test]
    async fn writes_only_come_from_the_servers_pages() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, router(crate::sync::test_state())).into_future());
        let http = reqwest::Client::new();
        let resolve = format!("http://{addr}/api/pr/o/n/1/threads/T/resolve");
        let status =
            |req: reqwest::RequestBuilder| async move { req.send().await.unwrap().status() };

        // A form on another site, or a request that doesn't say where it's
        // from.
        let evil = http.post(&resolve).header("Origin", "http://evil.example");
        assert_eq!(status(evil).await, StatusCode::FORBIDDEN);
        assert_eq!(status(http.delete(&resolve)).await, StatusCode::FORBIDDEN);
        let inbox = http
            .post(format!("http://{addr}/api/inboxes"))
            .header("Origin", "http://evil.example")
            .json(&serde_json::json!({ "name": "x", "query": "y" }));
        assert_eq!(status(inbox).await, StatusCode::FORBIDDEN);

        // The server's own pages get through, to find that o/n isn't
        // configured.
        let own = http
            .post(&resolve)
            .header("Origin", format!("http://{addr}"));
        assert_eq!(status(own).await, StatusCode::NOT_FOUND);
        // Reads need no origin.
        let inboxes = http.get(format!("http://{addr}/api/inboxes"));
        assert_eq!(status(inboxes).await, StatusCode::OK);
    }

    /// An upload waits under its id until a prompt claims it or it's
    /// deleted; a prompt with an upload that's gone is refused.
    #[tokio::test]
    async fn uploads_wait_for_their_prompt() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = crate::sync::test_state();
        tokio::spawn(axum::serve(listener, router(state.clone())).into_future());
        let http = reqwest::Client::new();
        let origin = format!("http://{addr}");

        let response = http
            .put(format!(
                "http://{addr}/api/uploads?name=..%2Fsome%20notes.txt"
            ))
            .header("Origin", &origin)
            .body("hello")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let up: grenadine_core::api::Upload = response.json().await.unwrap();
        assert_eq!((up.name.as_str(), up.size), ("some notes.txt", 5));
        let url = format!("http://{addr}/api/uploads/{}", up.id);
        let got: grenadine_core::api::Upload =
            http.get(&url).send().await.unwrap().json().await.unwrap();
        assert_eq!(got, up);

        let unnamed = http
            .put(format!("http://{addr}/api/uploads?name=.."))
            .header("Origin", &origin)
            .body("x")
            .send()
            .await
            .unwrap();
        assert_eq!(unnamed.status(), StatusCode::BAD_REQUEST);

        let delete = || http.delete(&url).header("Origin", &origin).send();
        assert_eq!(delete().await.unwrap().status(), StatusCode::NO_CONTENT);
        assert_eq!(delete().await.unwrap().status(), StatusCode::NOT_FOUND);
        let gone = http.get(&url).send().await.unwrap();
        assert_eq!(gone.status(), StatusCode::NOT_FOUND);

        let start = http
            .post(format!("http://{addr}/api/agents"))
            .header("Origin", &origin)
            .json(&serde_json::json!({
                "repo": GENERAL,
                "pr": null,
                "prompt": "read it",
                "permission_mode": "plan",
                "attachments": [up.id],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::BAD_REQUEST);
        assert!(
            start
                .text()
                .await
                .unwrap()
                .contains("attach the file again")
        );

        let bogus = format!(
            "http://{addr}/api/agents/{}/attachments/..%2F..%2Fetc/passwd",
            agent::uuid()
        );
        let bogus = http.get(bogus).send().await.unwrap();
        assert_eq!(bogus.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn attachments_download_under_their_names() {
        assert_eq!(
            content_disposition("a b.pdf"),
            "attachment; filename=\"a b.pdf\"; filename*=UTF-8''a%20b.pdf"
        );
        assert_eq!(
            content_disposition("ü\"x.txt"),
            "attachment; filename=\"__x.txt\"; filename*=UTF-8''%C3%BC%22x.txt"
        );
    }

    #[tokio::test]
    async fn events_stream_ends_on_shutdown() {
        let state = crate::sync::test_state();
        let mut stream = std::pin::pin!(event_stream(&state));
        state.shutdown.cancel();
        let next = tokio::time::timeout(std::time::Duration::from_secs(1), stream.next()).await;
        assert!(matches!(next, Ok(None)));
    }

    /// Asks for `path` as a WebSocket from a page at `origin`.
    async fn open_socket(
        addr: std::net::SocketAddr,
        path: &str,
        origin: &str,
    ) -> reqwest::Response {
        reqwest::Client::new()
            .get(format!("http://{addr}{path}"))
            .header("Origin", origin)
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
            .send()
            .await
            .unwrap()
    }

    /// The next frame the server sent: its opcode and payload. The
    /// server's frames aren't masked.
    async fn frame(io: &mut (impl tokio::io::AsyncRead + Unpin)) -> (u8, Vec<u8>) {
        use tokio::io::AsyncReadExt;
        let read = async {
            let opcode = io.read_u8().await.unwrap() & 0x0f;
            let len = match io.read_u8().await.unwrap() {
                126 => io.read_u16().await.unwrap() as usize,
                127 => io.read_u64().await.unwrap() as usize,
                n => n as usize,
            };
            let mut payload = vec![0; len];
            io.read_exact(&mut payload).await.unwrap();
            (opcode, payload)
        };
        tokio::time::timeout(Duration::from_secs(5), read)
            .await
            .expect("no frame")
    }

    const TEXT: u8 = 1;
    const CLOSE: u8 = 8;

    #[tokio::test]
    async fn a_session_socket_replays_the_transcript_then_follows_it() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = crate::sync::test_state();
        tokio::spawn(axum::serve(listener, router(state.clone())).into_future());
        let origin = format!("http://{addr}");
        let id = agent::uuid();
        state
            .db
            .create_agent(&AgentSession::fixture(&id, "o/n"))
            .unwrap();
        let text = |t: &str| grenadine_core::api::AgentEventKind::Text(t.into());
        agent::emit(&state, &id, text("stored")).unwrap();
        let path = format!("/api/agents/{id}/events");

        // Any website could otherwise read the transcript.
        let evil = open_socket(addr, &path, "http://evil.example").await;
        assert_eq!(evil.status(), StatusCode::FORBIDDEN);
        let unknown = format!("/api/agents/{}/events", agent::uuid());
        let unknown = open_socket(addr, &unknown, &origin).await;
        assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

        let response = open_socket(addr, &path, &origin).await;
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        let mut io = response.upgrade().await.unwrap();
        let mut event = async || {
            let (opcode, payload) = frame(&mut io).await;
            assert_eq!(opcode, TEXT);
            serde_json::from_slice::<AgentEvent>(&payload).unwrap()
        };
        let stored = event().await;
        assert_eq!((stored.seq, stored.kind), (Some(1), text("stored")));
        // Then what becomes of the user's prompts as of now.
        let follow_ups = event().await;
        assert_eq!(
            (follow_ups.seq, follow_ups.kind),
            (None, AgentEventKind::FollowUps(Default::default()))
        );
        agent::emit(&state, &id, text("live")).unwrap();
        let live = event().await;
        assert_eq!((live.seq, live.kind), (Some(2), text("live")));

        // Open sockets don't hold up the server's shutdown.
        state.shutdown.cancel();
        assert_eq!(frame(&mut io).await.0, CLOSE);
    }

    #[tokio::test]
    async fn the_events_socket_sends_server_events() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = crate::sync::test_state();
        tokio::spawn(axum::serve(listener, router(state.clone())).into_future());

        let evil = open_socket(addr, "/api/events", "http://evil.example").await;
        assert_eq!(evil.status(), StatusCode::FORBIDDEN);

        let response = open_socket(addr, "/api/events", &format!("http://{addr}")).await;
        assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
        let mut io = response.upgrade().await.unwrap();
        state.send(ServerEvent::CleanupChanged);
        let (opcode, payload) = frame(&mut io).await;
        assert_eq!(opcode, TEXT);
        assert!(matches!(
            serde_json::from_slice(&payload).unwrap(),
            ServerEvent::CleanupChanged
        ));
    }

    /// A quiet stream still says something, so that the page can tell a
    /// dead connection from one with nothing to say.
    #[tokio::test]
    async fn quiet_event_streams_are_pinged() {
        let (events, quiet) = tokio::sync::mpsc::unbounded_channel::<String>();
        let quiet = tokio_stream::wrappers::UnboundedReceiverStream::new(quiet);
        let every = Duration::from_millis(20);
        // Before the pings start counting, or a pause in between would
        // make the first one look early.
        let start = tokio::time::Instant::now();
        let mut messages = std::pin::pin!(with_pings(quiet, every));
        assert_eq!(messages.next().await.as_deref(), Some(PING));
        assert!(start.elapsed() >= every);
        // On a slow machine another ping may be due before what's
        // expected next, so the pings in between are passed over.
        events.send("{}".into()).unwrap();
        let event = loop {
            match messages.next().await {
                Some(message) if message == PING => {}
                other => break other,
            }
        };
        assert_eq!(event.as_deref(), Some("{}"));
        assert_eq!(messages.next().await.as_deref(), Some(PING));
        // The pings don't keep an ended stream going.
        drop(events);
        let ended = async {
            while let Some(message) = messages.next().await {
                assert_eq!(message, PING);
            }
        };
        tokio::time::timeout(Duration::from_secs(10), ended)
            .await
            .expect("the stream ends once its events do");
    }

    /// A watch registers while its stream lives and unregisters when the
    /// stream ends; two streams on the same PR keep it watched until
    /// both end.
    #[tokio::test]
    async fn watches_follow_their_streams() {
        let fx = crate::git::tests::fixture();
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state =
            crate::sync::test_state_with([(fx.clone.slug.clone(), cloned)].into_iter().collect());
        let key = PrKey {
            repo: "owner/name".into(),
            number: 7,
        };
        let query = [("watch".to_owned(), "pr/owner/name/7".to_owned())];
        let one = watch_events(&state, &query);
        let two = watch_events(&state, &query);
        assert_eq!(
            state.watched(),
            std::collections::BTreeSet::from([key.clone()])
        );
        drop(one);
        assert!(state.watched().contains(&key));
        drop(two);
        assert!(state.watched().is_empty());
    }

    /// Malformed watch values and unconfigured repositories watch
    /// nothing.
    #[tokio::test]
    async fn malformed_watches_are_ignored() {
        let fx = crate::git::tests::fixture();
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state =
            crate::sync::test_state_with([(fx.clone.slug.clone(), cloned)].into_iter().collect());
        let stream = watch_events(
            &state,
            &[
                ("watch".into(), "bogus".into()),
                ("watch".into(), "pr/owner/name".into()),
                ("watch".into(), "pr/owner/name/abc".into()),
                ("watch".into(), "pr/other/repo/7".into()),
                ("other".into(), "pr/owner/name/7".into()),
            ],
        );
        assert!(state.watched().is_empty());
        drop(stream);
    }

    #[tokio::test]
    async fn sync_status_returns_the_snapshot() {
        let state = crate::sync::test_state();
        let Json(s) = sync_status(AxState(state)).await;
        assert_eq!(s, grenadine_core::api::SyncStatus::default());
    }

    #[tokio::test]
    async fn diffs_do_not_wait_for_syncs() {
        let fx = crate::git::tests::fixture();
        let to = crate::git::tests::commit(&fx.clone.path, "b", "2\n");
        let from = crate::git::tests::run(&fx.clone.path, &["rev-parse", "HEAD~1"]);

        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state = crate::sync::test_state_with(
            [(fx.clone.slug.clone(), cloned.clone())]
                .into_iter()
                .collect(),
        );

        let _guard = cloned.git_lock.lock().await;
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            changes(
                AxState(state),
                Query(ChangesQuery {
                    repo: "owner/name".to_owned(),
                    from,
                    to,
                }),
            ),
        )
        .await
        .expect("changes blocked behind the sync lock")
        .map_err(|e| e.0)
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn agent_changes_come_from_the_worktree() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("wt");
        fx.clone.worktree_add(&worktree, "x", "HEAD").unwrap();
        std::fs::write(worktree.join("a"), "2\n").unwrap();
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state =
            crate::sync::test_state_with([(fx.clone.slug.clone(), cloned)].into_iter().collect());
        let id = "00000000-0000-0000-0000-000000000000";
        state
            .db
            .create_agent(&AgentSession {
                title: "t".into(),
                branch: "x".into(),
                worktree: worktree.to_string_lossy().into_owned(),
                base_sha: "s".into(),
                ..AgentSession::fixture(id, &fx.clone.slug)
            })
            .unwrap();
        let get = |id: &str| agent_changes(AxState(state.clone()), Path(id.to_owned()));

        let response = get(id).await.map_err(|e| e.0).unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let changes: WorktreeChanges = serde_json::from_str(&body(response).await).unwrap();
        assert_eq!(changes.files.len(), 1);
        assert_eq!(changes.files[0].change.path(), "a");
        // The listing counts them.
        let unstaged = || async {
            let Json(list) = agents(AxState(state.clone()))
                .await
                .map_err(|e| e.0)
                .unwrap();
            list[0].unstaged
        };
        assert!(crate::unstaged::recount(&state, id).await);
        assert_eq!(unstaged().await, 1);
        assert!(!crate::unstaged::recount(&state, id).await);

        std::fs::remove_dir_all(&worktree).unwrap();
        let response = get(id).await.map_err(|e| e.0).unwrap();
        assert_eq!(body(response).await, r#"{"files":[]}"#);
        assert!(crate::unstaged::recount(&state, id).await);
        assert_eq!(unstaged().await, 0);

        let response = get("00000000-0000-0000-0000-000000000001")
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn agent_changes_wait_for_the_created_worktree() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let worktree = dir.path().join("wt");
        fx.clone.worktree_add(&worktree, "x", "HEAD").unwrap();
        std::fs::write(worktree.join("a"), "2\n").unwrap();
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state =
            crate::sync::test_state_with([(fx.clone.slug.clone(), cloned)].into_iter().collect());
        let id = "00000000-0000-0000-0000-000000000000";
        state
            .db
            .create_agent(&AgentSession {
                title: "t".into(),
                branch: "x".into(),
                worktree: worktree.to_string_lossy().into_owned(),
                base_sha: "s".into(),
                status: AgentStatus::Creating,
                ..AgentSession::fixture(id, &fx.clone.slug)
            })
            .unwrap();
        let get = |id: &str| agent_changes(AxState(state.clone()), Path(id.to_owned()));
        let unstaged = || async {
            let Json(list) = agents(AxState(state.clone()))
                .await
                .map_err(|e| e.0)
                .unwrap();
            list[0].unstaged
        };

        // While the worktree is still being written the change in it
        // isn't reported.
        let response = get(id).await.map_err(|e| e.0).unwrap();
        assert_eq!(body(response).await, r#"{"files":[]}"#);
        assert!(!crate::unstaged::recount(&state, id).await);
        assert_eq!(unstaged().await, 0);

        state.db.set_agent_status(id, AgentStatus::Running).unwrap();
        let response = get(id).await.map_err(|e| e.0).unwrap();
        let changes: WorktreeChanges = serde_json::from_str(&body(response).await).unwrap();
        assert_eq!(changes.files.len(), 1);
        assert!(crate::unstaged::recount(&state, id).await);
        assert_eq!(unstaged().await, 1);
    }

    #[tokio::test]
    async fn agent_prs_come_from_the_polls() {
        let state = crate::sync::test_state();
        let id = "00000000-0000-0000-0000-000000000000";
        state
            .db
            .create_agent(&AgentSession::fixture(id, "o/n"))
            .unwrap();
        let get = |id: &str| agent_prs(AxState(state.clone()), Path(id.to_owned()));

        let response = get(id).await.map_err(|e| e.0).unwrap();
        assert_eq!(body(response).await, "[]");

        let key = PrKey {
            repo: "o/n".into(),
            number: 7,
        };
        state.db.add_agent_pr(id, &key, "OPEN").unwrap();
        state
            .db
            .set_agent_pr_state(
                &key,
                &crate::github::PrStatus {
                    state: "OPEN".into(),
                    queued: false,
                    conflicting: Some(false),
                    title: "Fix it".into(),
                    base_ref: "main".into(),
                    head_oid: "h".into(),
                    ci: Some(grenadine_core::api::CiStatus::Passing),
                },
            )
            .unwrap();

        let response = get(id).await.map_err(|e| e.0).unwrap();
        assert_eq!(
            body(response).await,
            r#"[{"key":{"repo":"o/n","number":7},"title":"Fix it","state":"OPEN","ci":"Passing","conflicting":false,"queued":false}]"#
        );

        let response = get("00000000-0000-0000-0000-000000000001")
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn inbox_writes_request_searches() {
        let state = crate::sync::test_state();
        let edit = |name: &str| {
            Json(InboxEdit {
                name: name.into(),
                filter: "state:open".into(),
                position: None,
                count_in_total: false,
                sync_in_background: false,
            })
        };
        // A create requests the new inbox's search.
        let r = create_inbox(AxState(state.clone()), edit("custom"))
            .await
            .map_err(|e| e.0)
            .unwrap();
        let id: i64 = body(r).await.parse().unwrap();
        assert!(state.inbox_searches.lock().unwrap().now.contains(&id));
        // So does an update.
        state.inbox_searches.lock().unwrap().now.clear();
        let r = update_inbox(AxState(state.clone()), Path(1), edit("renamed"))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        assert!(state.inbox_searches.lock().unwrap().now.contains(&1));
        // A refresh requests them all.
        assert_eq!(
            refresh_inboxes(AxState(state.clone())).await,
            StatusCode::NO_CONTENT
        );
        assert!(state.inbox_searches.lock().unwrap().all);
        // A delete drops the inbox's request and its search time.
        {
            let mut searches = state.inbox_searches.lock().unwrap();
            searches.now.insert(2);
            searches.last.insert(2, std::time::Instant::now());
        }
        assert_eq!(
            delete_inbox(AxState(state.clone()), Path(2))
                .await
                .map_err(|e| e.0)
                .unwrap(),
            StatusCode::NO_CONTENT
        );
        let searches = state.inbox_searches.lock().unwrap();
        assert!(!searches.now.contains(&2));
        assert!(!searches.last.contains_key(&2));
    }

    #[tokio::test]
    async fn pr_agents_are_the_sessions_on_the_pr() {
        let state = crate::sync::test_state();
        let started = "00000000-0000-0000-0000-000000000000";
        let opened = "00000000-0000-0000-0000-000000000001";
        state
            .db
            .create_agent(&AgentSession {
                pr: Some(7),
                created_at: 2,
                ..AgentSession::fixture(started, "o/n")
            })
            .unwrap();
        state
            .db
            .create_agent(&AgentSession {
                created_at: 1,
                ..AgentSession::fixture(opened, "o/n")
            })
            .unwrap();
        state
            .db
            .add_agent_pr(
                opened,
                &PrKey {
                    repo: "o/n".into(),
                    number: 7,
                },
                "OPEN",
            )
            .unwrap();
        state
            .db
            .create_agent(&AgentSession::fixture(
                "00000000-0000-0000-0000-000000000002",
                "o/n",
            ))
            .unwrap();

        let get = |number| {
            pr_agents(
                AxState(state.clone()),
                Path(("o".to_owned(), "n".to_owned(), number)),
            )
        };
        let Json(list) = get(7).await.map_err(|e| e.0).unwrap();
        let ids: Vec<_> = list.iter().map(|s| s.id.as_str()).collect();
        // Oldest first: the session that opened the PR before the one
        // that started from it; the unrelated one isn't listed.
        assert_eq!(ids, [opened, started]);
        let Json(list) = get(8).await.map_err(|e| e.0).unwrap();
        assert!(list.is_empty());
    }

    /// The inbox's dots are each listed PR's `pr_agents`, grouped by PR;
    /// PRs without any, and PRs no inbox lists, are left out.
    #[tokio::test]
    async fn inbox_agents_are_each_prs_sessions() {
        use grenadine_core::api::{AgentDot, SessionKind};
        let state = crate::sync::test_state();
        let key = |repo: &str, number| PrKey {
            repo: repo.into(),
            number,
        };
        let add = |id: &str, repo: &str, session: AgentSession, prs: &[PrKey]| {
            state
                .db
                .create_agent(&AgentSession {
                    id: id.into(),
                    repo: repo.into(),
                    ..session
                })
                .unwrap();
            for pr in prs {
                state.db.add_agent_pr(id, pr, "OPEN").unwrap();
            }
        };
        let base = AgentSession::fixture("", "");
        add(
            "working",
            "o/n",
            AgentSession {
                status: AgentStatus::Running,
                title: "Fix it".into(),
                created_at: 1,
                ..base.clone()
            },
            &[key("o/n", 7), key("o/n", 8)],
        );
        add(
            "asking",
            "o/n",
            AgentSession {
                title: "ask".into(),
                created_at: 2,
                ..base.clone()
            },
            &[key("o/n", 7)],
        );
        state
            .db
            .set_agent_summary("asking", "Ask about it")
            .unwrap();
        state.db.set_agent_needs_input("asking", true).unwrap();
        // An auto-review, and a session in another repository that names
        // the PR, aren't the PR's agents.
        add(
            "review",
            "o/n",
            AgentSession {
                kind: SessionKind::AutoReview,
                ..base.clone()
            },
            &[key("o/n", 9)],
        );
        add("elsewhere", "x/y", base.clone(), &[key("o/n", 9)]);
        add("unrelated", "o/n", base.clone(), &[]);
        // A PR no inbox lists has no row to show its dots in.
        add("unlisted", "o/n", base, &[key("o/n", 10)]);
        let hit = |key: PrKey| crate::github::Hit {
            key,
            title: "t".into(),
            author: "a".into(),
            state: "OPEN".into(),
            is_draft: false,
            queued: false,
            url: "u".into(),
            updated_at: "u".into(),
            head_oid: "h".into(),
            threads: Default::default(),
            ci: None,
            review_decision: None,
            facts: Default::default(),
        };
        state
            .db
            .set_inbox_results(1, Ok(&[hit(key("o/n", 7)), hit(key("o/n", 9))]), None)
            .unwrap();
        state
            .db
            .set_inbox_results(2, Ok(&[hit(key("o/n", 8))]), None)
            .unwrap();

        let Json(list) = inbox_agents(AxState(state.clone()))
            .await
            .map_err(|e| e.0)
            .unwrap();
        let dot = |id: &str, name: &str, status, needs_input| AgentDot {
            id: id.into(),
            name: name.into(),
            status,
            needs_input,
        };
        assert_eq!(
            list,
            [
                PrAgentDots {
                    key: key("o/n", 7),
                    agents: vec![
                        dot("working", "Fix it", AgentStatus::Running, false),
                        dot("asking", "Ask about it", AgentStatus::Idle, true),
                    ],
                },
                PrAgentDots {
                    key: key("o/n", 8),
                    agents: vec![dot("working", "Fix it", AgentStatus::Running, false)],
                },
            ]
        );
    }

    async fn body(response: Response) -> String {
        String::from_utf8(
            axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn repo_settings_are_only_for_configured_repos() {
        let fx = crate::git::tests::fixture();
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state =
            crate::sync::test_state_with([(fx.clone.slug.clone(), cloned)].into_iter().collect());
        let (owner, name) = fx.clone.slug.split_once('/').unwrap();
        let path = || Path((owner.to_owned(), name.to_owned()));
        let mut events = state.events.subscribe();

        let response = repo_settings(AxState(state.clone()), path())
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let got: RepoSettings = serde_json::from_str(&body(response).await).unwrap();
        assert_eq!(got, RepoSettings::default());
        let skill = |skill: &str| RepoSettings {
            review_skill: Some(skill.into()),
            ..RepoSettings::default()
        };
        let response = set_repo_settings(AxState(state.clone()), path(), Json(skill("/review")))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let saved = state.db.repo_settings(&fx.clone.slug).unwrap();
        assert_eq!(saved.review_skill.as_deref(), Some("review"));
        assert!(saved.auto_review_since.is_some());
        assert!(matches!(
            events.try_recv(),
            Ok(ServerEvent::RepoSettingsChanged(repo)) if repo == fx.clone.slug
        ));

        let other = || Path(("o".to_owned(), "n".to_owned()));
        let response = repo_settings(AxState(state.clone()), other())
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = set_repo_settings(
            AxState(state.clone()),
            other(),
            Json(RepoSettings::default()),
        )
        .await
        .map_err(|e| e.0)
        .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        // A bad skill isn't saved.
        let response = set_repo_settings(AxState(state.clone()), path(), Json(skill("a b")))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        // A permission mode the backend doesn't have isn't either.
        let bad_mode = RepoSettings {
            session_modes: [(grenadine_core::api::AgentBackend::Devin, "auto".into())]
                .into_iter()
                .collect(),
            ..RepoSettings::default()
        };
        let response = set_repo_settings(AxState(state.clone()), path(), Json(bad_mode))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn global_settings_save_and_announce() {
        use grenadine_core::api::ApprovePrPushes;
        let state = crate::sync::test_state();
        let mut events = state.events.subscribe();
        let Json(got) = global_settings(AxState(state.clone()))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(got, GlobalSettings::default());
        let settings = GlobalSettings {
            approve_pr_pushes: ApprovePrPushes::UnlessMine,
        };
        let status = set_global_settings(AxState(state.clone()), Json(settings.clone()))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(state.db.global_settings().unwrap(), settings);
        assert!(matches!(
            events.try_recv(),
            Ok(ServerEvent::GlobalSettingsChanged)
        ));
    }

    /// A review model is saved only when the backend offers it.
    #[tokio::test]
    async fn repo_settings_check_the_review_model() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = crate::agent::tests::state_with_claude(
            &fx,
            dir.path(),
            crate::claude::tests::LISTS_SONNET,
        );
        let (owner, name) = fx.clone.slug.split_once('/').unwrap();
        let path = || Path((owner.to_owned(), name.to_owned()));
        let settings = |model: &str| {
            Json(RepoSettings {
                review_models: [(grenadine_core::api::AgentBackend::Claude, model.to_owned())]
                    .into_iter()
                    .collect(),
                ..RepoSettings::default()
            })
        };

        let response = set_repo_settings(AxState(state.clone()), path(), settings("sonnet"))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let saved = state.db.repo_settings(&fx.clone.slug).unwrap();
        assert_eq!(
            saved.review_models[&grenadine_core::api::AgentBackend::Claude],
            "sonnet"
        );

        // One the backend doesn't list isn't saved.
        let response = set_repo_settings(AxState(state.clone()), path(), settings("nope"))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body(response).await, "Claude Code doesn't offer that model");
    }

    /// A review backend that isn't installed can't be picked.
    #[tokio::test]
    async fn repo_settings_check_the_review_backend() {
        use grenadine_core::api::AgentBackend;
        let fx = crate::git::tests::fixture();
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state =
            crate::sync::test_state_with([(fx.clone.slug.clone(), cloned)].into_iter().collect());
        let (owner, name) = fx.clone.slug.split_once('/').unwrap();
        let path = || Path((owner.to_owned(), name.to_owned()));
        let settings = |backend: AgentBackend| {
            Json(RepoSettings {
                review_backend: backend,
                ..RepoSettings::default()
            })
        };

        // Whichever backend isn't installed can't be switched to.
        let missing = if state.agents.offered(AgentBackend::Devin).await {
            let response = set_repo_settings(
                AxState(state.clone()),
                path(),
                settings(AgentBackend::Devin),
            )
            .await
            .map_err(|e| e.0)
            .unwrap();
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
            AgentBackend::Claude
        } else {
            AgentBackend::Devin
        };
        let stored = state
            .db
            .repo_settings(&fx.clone.slug)
            .unwrap()
            .review_backend;
        let response = set_repo_settings(AxState(state.clone()), path(), settings(missing))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body(response).await,
            format!("{} isn't installed on the server", missing.label())
        );
        // The rejected pick wasn't stored.
        assert_eq!(
            state
                .db
                .repo_settings(&fx.clone.slug)
                .unwrap()
                .review_backend,
            stored
        );
    }

    /// The stored backend being uninstalled doesn't keep other fields
    /// from saving; only picking an uninstalled one is refused.
    #[tokio::test]
    async fn repo_settings_save_with_a_missing_backend() {
        let fx = crate::git::tests::fixture();
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state =
            crate::sync::test_state_with([(fx.clone.slug.clone(), cloned)].into_iter().collect());
        let (owner, name) = fx.clone.slug.split_once('/').unwrap();
        let path = || Path((owner.to_owned(), name.to_owned()));
        // The stored default is Claude Code, which test_state doesn't offer.
        let response = set_repo_settings(
            AxState(state.clone()),
            path(),
            Json(RepoSettings {
                review_skill: Some("review".into()),
                ..RepoSettings::default()
            }),
        )
        .await
        .map_err(|e| e.0)
        .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let saved = state.db.repo_settings(&fx.clone.slug).unwrap();
        assert_eq!(saved.review_skill.as_deref(), Some("review"));
    }

    #[tokio::test]
    async fn unconfigured_repo_is_not_configured() {
        let state = crate::sync::test_state();
        let response = pr(AxState(state), Path(("o".into(), "n".into(), 7)))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(body(response).await, r#""not_configured""#);
    }

    /// A configured PR that no inbox covers gets an on-demand sync; the
    /// dummy GitHub client makes it fail and the error is then reported.
    #[tokio::test]
    async fn non_inbox_pr_syncs_on_demand() {
        let fx = crate::git::tests::fixture();
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state =
            crate::sync::test_state_with([(fx.clone.slug.clone(), cloned)].into_iter().collect());
        let response = pr(
            AxState(state.clone()),
            Path(("owner".into(), "name".into(), 7)),
        )
        .await
        .map_err(|e| e.0)
        .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(body(response).await, r#""not_synced""#);

        let key = PrKey {
            repo: "owner/name".into(),
            number: 7,
        };
        for _ in 0..50 {
            if state.db.pr_sync_error(&key).unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(state.db.pr_sync_error(&key).unwrap().is_some());
        let response = pr(AxState(state), Path(("owner".into(), "name".into(), 7)))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert!(body(response).await.contains("sync_failed"));
    }

    /// A cached PR that no background inbox covers isn't resynced on a
    /// plain request: its resyncs come from a page watching it. The dead
    /// test API would make a sync fail, so an error showing up means one
    /// ran.
    #[tokio::test]
    async fn cached_non_inbox_pr_is_not_resynced() {
        let fx = crate::git::tests::fixture();
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state =
            crate::sync::test_state_with([(fx.clone.slug.clone(), cloned)].into_iter().collect());
        let key = PrKey {
            repo: "owner/name".into(),
            number: 7,
        };
        state
            .db
            .store_sync(
                &crate::db::PrMeta {
                    key: key.clone(),
                    title: "t".into(),
                    body: "b".into(),
                    author: "a".into(),
                    state: "OPEN".into(),
                    is_draft: false,
                    queued: false,
                    url: "u".into(),
                    created_at: "c".into(),
                    updated_at: "u".into(),
                    base_ref: "main".into(),
                    head_ref: "pr".into(),
                    head_oid: "h".into(),
                    ci: None,
                    review: None,
                    review_error: None,
                },
                &[],
                &[],
                None,
                false,
                None,
            )
            .unwrap();
        let response = pr(
            AxState(state.clone()),
            Path(("owner".into(), "name".into(), 7)),
        )
        .await
        .map_err(|e| e.0)
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(state.on_demand.lock().unwrap().is_empty());
        assert!(state.db.pr_sync_error(&key).unwrap().is_none());
    }

    /// Opening a PR syncs its stack-mates that no inbox covers; the dead
    /// test API makes those syncs fail, which leaves an error behind.
    #[tokio::test]
    async fn stack_mates_are_prefetched() {
        let fx = crate::git::tests::fixture();
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state =
            crate::sync::test_state_with([(fx.clone.slug.clone(), cloned)].into_iter().collect());
        let key = |number| PrKey {
            repo: "owner/name".into(),
            number,
        };
        let mate = |number, parent| grenadine_core::api::StackPr {
            number,
            title: "t".into(),
            state: "OPEN".into(),
            is_draft: false,
            url: "u".into(),
            updated_at: "u".into(),
            head_oid: "h".into(),
            parent,
            queued: false,
        };
        let stack = grenadine_core::api::Stack {
            base_ref: "main".into(),
            prs: vec![mate(7, Some(6)), mate(6, None), mate(8, Some(7))],
            more_ancestors: false,
            more_descendants: false,
        };
        state
            .db
            .set_inbox_results(
                1,
                Ok(&[
                    crate::github::Hit {
                        key: key(7),
                        title: "t".into(),
                        author: "a".into(),
                        state: "OPEN".into(),
                        is_draft: false,
                        queued: false,
                        url: "u".into(),
                        updated_at: "u".into(),
                        head_oid: "h".into(),
                        threads: Default::default(),
                        ci: None,
                        review_decision: None,
                        facts: Default::default(),
                    },
                    crate::github::Hit {
                        key: key(8),
                        title: "t".into(),
                        author: "a".into(),
                        state: "OPEN".into(),
                        is_draft: false,
                        queued: false,
                        url: "u".into(),
                        updated_at: "u".into(),
                        head_oid: "h".into(),
                        threads: Default::default(),
                        ci: None,
                        review_decision: None,
                        facts: Default::default(),
                    },
                ]),
                None,
            )
            .unwrap();
        state
            .db
            .store_sync(
                &crate::db::PrMeta {
                    key: key(7),
                    title: "t".into(),
                    body: "b".into(),
                    author: "a".into(),
                    state: "OPEN".into(),
                    is_draft: false,
                    queued: false,
                    url: "u".into(),
                    created_at: "c".into(),
                    updated_at: "u".into(),
                    base_ref: "main".into(),
                    head_ref: "pr".into(),
                    head_oid: "h".into(),
                    ci: None,
                    review: None,
                    review_error: None,
                },
                &[],
                &[],
                Some(&stack),
                false,
                None,
            )
            .unwrap();
        let response = pr(
            AxState(state.clone()),
            Path(("owner".into(), "name".into(), 7)),
        )
        .await
        .map_err(|e| e.0)
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        for _ in 0..50 {
            if state.db.pr_sync_error(&key(6)).unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(state.db.pr_sync_error(&key(6)).unwrap().is_some());
        // 8 is in an inbox, so it's the poller's.
        assert_eq!(state.db.pr_sync_error(&key(8)).unwrap(), None);
    }

    /// A mode a plan approval carries that the turn can't go on in is a
    /// 400, like an unknown permission mode on a prompt.
    #[tokio::test]
    async fn an_unknown_after_plan_mode_is_rejected() {
        let state = crate::sync::test_state();
        let id = "00000000-0000-0000-0000-000000000000";
        state
            .db
            .create_agent(&AgentSession {
                title: "t".into(),
                branch: "x".into(),
                worktree: "/w".into(),
                base_sha: "s".into(),
                status: AgentStatus::AwaitingApproval,
                ..AgentSession::fixture(id, "o/n")
            })
            .unwrap();
        let approval = |mode| Approval {
            id: "t".into(),
            allow: true,
            message: None,
            mode,
            option: None,
            answers: None,
            handoff: None,
        };
        let response = approve(
            AxState(state.clone()),
            Path(id.to_owned()),
            Json(approval(Some("plan".into()))),
        )
        .await
        .map_err(|e| e.0)
        .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = approve(
            AxState(state.clone()),
            Path(id.to_owned()),
            Json(approval(Some("auto".into()))),
        )
        .await
        .map_err(|e| e.0)
        .unwrap();
        // Valid, but nothing was waiting for an answer.
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = approve(AxState(state), Path(id.to_owned()), Json(approval(None)))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// The option an answer picks decides whether the tool use goes
    /// ahead, whatever its `allow` says; an option the request didn't
    /// offer is a 400.
    #[tokio::test]
    async fn an_option_decides_the_answer() {
        use grenadine_core::api::{ApprovalKind, ApprovalOption};
        let state = crate::sync::test_state();
        let id = "00000000-0000-0000-0000-000000000001";
        state
            .db
            .create_agent(&AgentSession {
                title: "t".into(),
                branch: "x".into(),
                worktree: "/w".into(),
                base_sha: "s".into(),
                ..AgentSession::fixture(id, "o/n")
            })
            .unwrap();
        let option = |id: &str, kind| ApprovalOption {
            id: id.into(),
            label: id.into(),
            kind,
        };
        let rx = agent::request_approval(
            &state,
            id,
            "t",
            "Bash",
            &serde_json::json!({}),
            vec![
                option("allow_once", ApprovalKind::AllowOnce),
                option("reject_once", ApprovalKind::RejectOnce),
            ],
        )
        .unwrap();
        let approval = |option: &str| Approval {
            id: "t".into(),
            allow: true,
            message: None,
            mode: None,
            option: Some(option.into()),
            answers: None,
            handoff: None,
        };
        let response = approve(
            AxState(state.clone()),
            Path(id.to_owned()),
            Json(approval("allow_always")),
        )
        .await
        .map_err(|e| e.0)
        .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let response = approve(
            AxState(state.clone()),
            Path(id.to_owned()),
            Json(approval("reject_once")),
        )
        .await
        .map_err(|e| e.0)
        .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let decision = rx.await.unwrap();
        assert!(!decision.allow);
        assert_eq!(decision.option.as_deref(), Some("reject_once"));
    }

    /// A permission mode the backend doesn't list is a 400, like an
    /// unknown model.
    #[tokio::test]
    async fn an_unknown_permission_mode_is_rejected() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        // The listing failing keeps Claude Code offered.
        let state = crate::agent::tests::state_with_claude(&fx, dir.path(), "#!/bin/sh\nexit 1\n");
        let req = |mode: &str| NewAgent {
            terminal_only: false,
            backend: grenadine_core::api::AgentBackend::Claude,
            repo: GENERAL.into(),
            pr: None,
            prompt: "hi".into(),
            permission_mode: mode.into(),
            model: None,
            images: Vec::new(),
            attachments: Vec::new(),
            draft: None,
        };
        let response = create_agent(AxState(state.clone()), Json(req("nonsense")))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body(response).await, UNKNOWN_MODE);
        let response = create_agent(AxState(state), Json(req("auto")))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    /// A session on a backend that isn't installed is a 400.
    #[tokio::test]
    async fn a_missing_backend_is_rejected() {
        let state = crate::sync::test_state();
        let req = NewAgent {
            terminal_only: false,
            backend: grenadine_core::api::AgentBackend::Claude,
            repo: GENERAL.into(),
            pr: None,
            prompt: "hi".into(),
            permission_mode: "auto".into(),
            model: None,
            images: Vec::new(),
            attachments: Vec::new(),
            draft: None,
        };
        let response = create_agent(AxState(state), Json(req))
            .await
            .map_err(|e| e.0)
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body(response).await,
            "Claude Code isn't installed on the server"
        );
    }

    /// An inbox PR is the poller's: no on-demand sync starts for it.
    #[tokio::test]
    async fn inbox_pr_is_not_synced_on_demand() {
        let fx = crate::git::tests::fixture();
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state =
            crate::sync::test_state_with([(fx.clone.slug.clone(), cloned)].into_iter().collect());
        let key = PrKey {
            repo: "owner/name".into(),
            number: 7,
        };
        state
            .db
            .set_inbox_results(
                1,
                Ok(&[crate::github::Hit {
                    key: key.clone(),
                    title: "t".into(),
                    author: "a".into(),
                    state: "OPEN".into(),
                    is_draft: false,
                    queued: false,
                    url: "u".into(),
                    updated_at: "u".into(),
                    head_oid: "h".into(),
                    threads: Default::default(),
                    ci: None,
                    review_decision: None,
                    facts: Default::default(),
                }]),
                None,
            )
            .unwrap();
        let response = pr(
            AxState(state.clone()),
            Path(("owner".into(), "name".into(), 7)),
        )
        .await
        .map_err(|e| e.0)
        .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(body(response).await, r#""not_synced""#);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(state.on_demand.lock().unwrap().is_empty());
    }

    /// A PR that only an inbox without background sync covers syncs on
    /// its first request, like one in no inbox.
    #[tokio::test]
    async fn off_inbox_pr_syncs_on_first_request() {
        let fx = crate::git::tests::fixture();
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state =
            crate::sync::test_state_with([(fx.clone.slug.clone(), cloned)].into_iter().collect());
        let key = PrKey {
            repo: "owner/name".into(),
            number: 7,
        };
        // Inbox 2 doesn't sync in background.
        state
            .db
            .set_inbox_results(
                2,
                Ok(&[crate::github::Hit {
                    key: key.clone(),
                    title: "t".into(),
                    author: "a".into(),
                    state: "OPEN".into(),
                    is_draft: false,
                    queued: false,
                    url: "u".into(),
                    updated_at: "u".into(),
                    head_oid: "h".into(),
                    threads: Default::default(),
                    ci: None,
                    review_decision: None,
                    facts: Default::default(),
                }]),
                None,
            )
            .unwrap();
        let response = pr(
            AxState(state.clone()),
            Path(("owner".into(), "name".into(), 7)),
        )
        .await
        .map_err(|e| e.0)
        .unwrap();
        assert_eq!(body(response).await, r#""not_synced""#);
        for _ in 0..50 {
            if state.db.pr_sync_error(&key).unwrap().is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(state.db.pr_sync_error(&key).unwrap().is_some());
    }

    /// The query and variables of each request `stub_github` got.
    pub(crate) type Requests = Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>>;

    /// A GraphQL endpoint that answers the `pr_node` lookup with `node`
    /// and every mutation with success, recording each request's query
    /// and variables.
    pub(crate) async fn stub_github(node: serde_json::Value) -> (String, Requests) {
        stub_changing_github(Arc::new(std::sync::Mutex::new(node))).await
    }

    /// Like `stub_github`, with a node the test can change.
    pub(crate) async fn stub_changing_github(
        node: Arc<std::sync::Mutex<serde_json::Value>>,
    ) -> (String, Requests) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requests = seen.clone();
        let app = Router::new().route(
            "/graphql",
            post(move |Json(request): Json<serde_json::Value>| {
                let node = node.clone();
                let requests = requests.clone();
                async move {
                    let query = request["query"].as_str().unwrap_or("").to_owned();
                    requests
                        .lock()
                        .unwrap()
                        .push((query.clone(), request["variables"].clone()));
                    let data = if query.trim_start().starts_with("mutation") {
                        serde_json::json!({ "updatePullRequest": { "clientMutationId": null } })
                    } else {
                        serde_json::json!({ "repository": { "pullRequest": *node.lock().unwrap() } })
                    };
                    Json(serde_json::json!({ "data": data }))
                }
            }),
        );
        let requests = seen.clone();
        let app = app.route(
            "/repos/{owner}/{name}/pulls/{number}/merge-async",
            axum::routing::put(move |Json(request): Json<serde_json::Value>| {
                requests
                    .lock()
                    .unwrap()
                    .push(("merge-async".into(), request));
                let accepted = serde_json::json!({ "details": { "uuid": "merge-1" } });
                async move { (StatusCode::ACCEPTED, Json(accepted)) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(axum::serve(listener, app).into_future());
        (api, seen)
    }

    /// The commit title and message a merge of PR 7 by `method` sends,
    /// when GitHub describes the PR as `node` and the viewer edited the
    /// message to `edited`.
    async fn merge_message(
        node: serde_json::Value,
        method: MergeMethod,
        edited: Option<(&str, &str)>,
    ) -> Option<(String, String)> {
        let (api, seen) = stub_github(node).await;
        let (title, body) = edited.map(|(t, b)| (t.to_owned(), b.to_owned())).unzip();
        let _ = merge(
            AxState(edit_state(&api)),
            Path(("owner".into(), "name".into(), 7)),
            Json(MergeRequest {
                method,
                head_oid: "a".repeat(40),
                title,
                body,
                delete_branch: false,
                bypass_rules: false,
            }),
        )
        .await
        .map_err(|e| e.0)
        .unwrap();
        let seen = seen.lock().unwrap();
        let (_, sent) = seen.iter().find(|(q, _)| q == "merge-async").unwrap();
        let text = |field: &str| sent[field].as_str().map(str::to_owned);
        text("commit_title").zip(text("commit_message"))
    }

    /// A squash merge sends a rewrapped message only when GitHub's
    /// default would break a line of it (REVIEW-MERGE-10).
    #[tokio::test]
    async fn squash_merges_rewrap_the_message() {
        use MergeMethod::{Merge, Squash};
        let long = "word ".repeat(20);
        let body = format!("{long}\r\n\r\nAssisted-By: Claude\r\n");
        let wrapped = format!(
            "{}\n{}\n\nAssisted-By: Claude",
            "word ".repeat(14).trim_end(),
            "word ".repeat(6).trim_end()
        );
        let node = |body: &str, message: &str, below: Option<&str>| {
            let title = if message == "PR_BODY" {
                "PR_TITLE"
            } else {
                "COMMIT_OR_PR_TITLE"
            };
            let mut node = serde_json::json!({
                "id": "PR", "title": "T", "body": body,
                "repository": {
                    "squashMergeCommitTitle": title,
                    "squashMergeCommitMessage": message,
                },
                "stackEntry": null,
                "stack": null,
            });
            if let Some(below) = below {
                node["stackEntry"] = serde_json::json!({ "position": 2 });
                node["stack"] = serde_json::json!({ "entries": { "nodes": [
                    { "position": 1, "pullRequest": { "state": below } },
                    { "position": 2, "pullRequest": { "state": "OPEN" } },
                    { "position": 3, "pullRequest": { "state": "OPEN" } },
                ] } });
            }
            node
        };
        let rewrapped = Some(("T (#7)".to_owned(), wrapped.clone()));
        let trailer = format!("Co-authored-by: {long}<someone@example.com>");
        for (node, method, expected) in [
            (node(&body, "PR_BODY", None), Squash, &rewrapped),
            (node(&body, "PR_BODY", Some("MERGED")), Squash, &rewrapped),
            (node(&body, "PR_BODY", Some("OPEN")), Squash, &None),
            (node("Fits.\r\n", "PR_BODY", None), Squash, &None),
            (
                node("Fits.\r\n  \r\nAlso fits.", "PR_BODY", None),
                Squash,
                &None,
            ),
            (node(&trailer, "PR_BODY", None), Squash, &None),
            (node(&body, "COMMIT_MESSAGES", None), Squash, &None),
            (node(&body, "PR_BODY", None), Merge, &None),
            // The lookup fails, which doesn't stop the merge.
            (serde_json::json!({}), Squash, &None),
        ] {
            assert_eq!(
                &merge_message(node.clone(), method, None).await,
                expected,
                "{node}"
            );
        }
        let edited = format!("{long}\n\nAssisted-By: Claude");
        assert_eq!(
            merge_message(node("", "PR_BODY", None), Squash, Some(("Mine", &edited))).await,
            Some(("Mine".to_owned(), wrapped))
        );
        assert_eq!(
            merge_message(node("", "PR_BODY", None), Squash, Some(("Mine", &trailer))).await,
            Some(("Mine".to_owned(), trailer))
        );
    }

    /// A test state with `owner/name` configured and a GitHub client
    /// pointed at `api`.
    pub(crate) fn edit_state(api: &str) -> Arc<State> {
        let fx = crate::git::tests::fixture();
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let mut state =
            crate::sync::test_state_with([(fx.clone.slug.clone(), cloned)].into_iter().collect());
        Arc::get_mut(&mut state).unwrap().github =
            crate::github::GitHub::new("token", api).unwrap();
        state
    }

    /// An edit sends updatePullRequest with only the fields it changes.
    #[tokio::test]
    async fn edits_the_pr_text() {
        use grenadine_core::api::EditText;
        let (api, seen) = stub_github(serde_json::json!({
            "id": "PR", "title": "Old title", "body": "Old body"
        }))
        .await;
        let state = edit_state(&api);
        let response = edit_pr(
            AxState(state),
            Path(("owner".into(), "name".into(), 7)),
            Json(EditPr {
                title: Some(EditText {
                    old: "Old title".into(),
                    new: "New title".into(),
                }),
                body: None,
            }),
        )
        .await
        .map_err(|e| e.0)
        .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let seen = seen.lock().unwrap();
        // The staleness lookup, the mutation's PR id lookup, then the
        // mutation. Its input names the title only, so the body is left
        // alone.
        assert_eq!(seen.len(), 3);
        assert!(seen[0].0.contains("title body"));
        assert!(seen[2].0.starts_with("mutation"));
        assert_eq!(seen[2].1["input"]["title"], "New title");
        assert!(seen[2].1["input"].get("body").is_none());
    }

    /// A field that moved on GitHub since the edit started is refused
    /// before any mutation goes out.
    #[tokio::test]
    async fn a_stale_pr_edit_is_refused() {
        use grenadine_core::api::EditText;
        let (api, seen) = stub_github(serde_json::json!({
            "id": "PR", "title": "Old title", "body": "Someone else wrote this"
        }))
        .await;
        let state = edit_state(&api);
        let err = edit_pr(
            AxState(state),
            Path(("owner".into(), "name".into(), 7)),
            Json(EditPr {
                title: None,
                body: Some(EditText {
                    old: "Old body".into(),
                    new: "New body".into(),
                }),
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::CONFLICT);
        // Only the lookup ran; no mutation was sent.
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    /// A blank title is refused before GitHub is even asked.
    #[tokio::test]
    async fn a_blank_pr_title_is_refused() {
        use grenadine_core::api::EditText;
        let (api, seen) = stub_github(serde_json::json!({ "id": "PR" })).await;
        let state = edit_state(&api);
        let err = edit_pr(
            AxState(state),
            Path(("owner".into(), "name".into(), 7)),
            Json(EditPr {
                title: Some(EditText {
                    old: "Old title".into(),
                    new: "  ".into(),
                }),
                body: None,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(seen.lock().unwrap().is_empty());
    }

    /// An edit that changes nothing is refused.
    #[tokio::test]
    async fn an_empty_pr_edit_is_refused() {
        let (api, seen) = stub_github(serde_json::json!({ "id": "PR" })).await;
        let state = edit_state(&api);
        let err = edit_pr(
            AxState(state),
            Path(("owner".into(), "name".into(), 7)),
            Json(EditPr {
                title: None,
                body: None,
            }),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(seen.lock().unwrap().is_empty());
    }
}
