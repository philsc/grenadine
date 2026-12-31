//! Talks to the grenadine server. Tree comparisons and blobs never change,
//! so they are cached for the life of the page.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use gloo_net::http::{Request, Response};
use grenadine_core::api::{
    AgentBackend, AgentBackendInfo, AgentMessage, AgentPr, AgentSession, AnswerHandoff, Approval,
    AutoMerge, AutoReviewDetail, AutoReviewEntry, Blob, BlobsRequest, BlobsResponse, Changes,
    CleanupState, CloneInfo, DictationInfo, EditPr, Enqueue, GitHubUsage, GlobalSettings,
    InboxEdit, InboxWithPrs, MergeProgress, MergeRequest, Merged, NewAgent, NewCleanupSession,
    NewClone, NewComment, NewReply, NewThread, PermissionMode, PrAgentDots, PrDetail, PrKey,
    PrMissing, PromptImage, RepoSettings, ReviewerCandidates, ReviewerChange, SessionProcesses,
    SlashCommand, SubmitReview, SyncStatus, SystemStats, TerminalInfo, UpdateCheck, UpdateStatus,
    WorktreeChanges, WrapUp, WriteHandoff,
};

use leptos::prelude::*;

use crate::Updates;

pub type Result<T> = std::result::Result<T, String>;

thread_local! {
    static CHANGES: RefCell<HashMap<(String, String, String), Arc<Changes>>> = RefCell::default();
    static BLOBS: RefCell<HashMap<String, Arc<Blob>>> = RefCell::default();
}

async fn check(resp: std::result::Result<Response, gloo_net::Error>) -> Result<Response> {
    let resp = resp.map_err(|e| e.to_string())?;
    if resp.ok() {
        Ok(resp)
    } else {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        Err(format!("{status}: {text}"))
    }
}

pub async fn inboxes() -> Result<Vec<InboxWithPrs>> {
    check(Request::get("/api/inboxes").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

pub async fn create_inbox(edit: &InboxEdit) -> Result<()> {
    let req = Request::post("/api/inboxes")
        .json(edit)
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

pub async fn update_inbox(id: i64, edit: &InboxEdit) -> Result<()> {
    let req = Request::put(&format!("/api/inboxes/{id}"))
        .json(edit)
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

pub async fn refresh_inboxes() -> Result<()> {
    check(Request::post("/api/inboxes/refresh").send().await)
        .await
        .map(|_| ())
}

pub async fn delete_inbox(id: i64) -> Result<()> {
    check(Request::delete(&format!("/api/inboxes/{id}")).send().await)
        .await
        .map(|_| ())
}

pub async fn global_settings() -> Result<GlobalSettings> {
    check(Request::get("/api/settings").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

pub async fn set_global_settings(settings: &GlobalSettings) -> Result<()> {
    let req = Request::put("/api/settings")
        .json(settings)
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

pub async fn repo_settings(repo: &str) -> Result<RepoSettings> {
    check(
        Request::get(&format!("/api/repos/{repo}/settings"))
            .send()
            .await,
    )
    .await?
    .json()
    .await
    .map_err(|e| e.to_string())
}

pub async fn set_repo_settings(repo: &str, settings: &RepoSettings) -> Result<()> {
    let req = Request::put(&format!("/api/repos/{repo}/settings"))
        .json(settings)
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

pub async fn auto_reviews() -> Result<Vec<AutoReviewEntry>> {
    check(Request::get("/api/auto-reviews").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// The review `id`; `None` when there is no such review.
pub async fn auto_review(id: i64) -> Result<Option<AutoReviewDetail>> {
    let resp = Request::get(&format!("/api/auto-reviews/{id}"))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status() == 404 {
        return Ok(None);
    }
    check(Ok(resp))
        .await?
        .json()
        .await
        .map(Some)
        .map_err(|e| e.to_string())
}

/// The PR's auto-reviews, newest first.
pub async fn pr_auto_reviews(key: &PrKey) -> Result<Vec<AutoReviewEntry>> {
    check(
        Request::get(&format!("{}/auto-reviews", pr_url(key)))
            .send()
            .await,
    )
    .await?
    .json()
    .await
    .map_err(|e| e.to_string())
}

/// Asks for a review of the PR, which starts once there's room.
pub async fn ask_auto_review(key: &PrKey) -> Result<()> {
    check(
        Request::post(&format!("{}/auto-reviews", pr_url(key)))
            .send()
            .await,
    )
    .await
    .map(|_| ())
}

/// Cancels a queued or running review.
pub async fn cancel_auto_review(id: i64) -> Result<()> {
    check(
        Request::delete(&format!("/api/auto-reviews/{id}"))
            .send()
            .await,
    )
    .await
    .map(|_| ())
}

/// What `/api/pr` answered for a PR that isn't synced.
#[derive(Clone, Debug, PartialEq)]
pub enum PrResponse {
    Ready(Box<PrDetail>),
    /// The repository isn't one of the server's configured repos.
    NotConfigured,
    /// Known but not synced yet; a sync may be in flight.
    Pending,
    /// The last sync attempt failed; carries its error.
    Failed(String),
}

/// The API URL of a PR; its actions are under it.
fn pr_url(key: &PrKey) -> String {
    format!("/api/pr/{}/{}", key.repo, key.number)
}

pub async fn pr(key: &PrKey) -> Result<PrResponse> {
    let resp = Request::get(&pr_url(key))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status() == 404 {
        let missing: PrMissing = resp.json().await.unwrap_or(PrMissing::NotSynced);
        return Ok(match missing {
            PrMissing::NotConfigured => PrResponse::NotConfigured,
            PrMissing::NotSynced => PrResponse::Pending,
            PrMissing::SyncFailed(e) => PrResponse::Failed(e),
        });
    }
    if !resp.ok() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(format!("{status}: {text}"));
    }
    resp.json()
        .await
        .map(|d| PrResponse::Ready(Box::new(d)))
        .map_err(|e| e.to_string())
}

/// What the server spent on GitHub, for the Debug tab.
pub async fn github_usage() -> Result<GitHubUsage> {
    check(Request::get("/api/debug/github").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// The machine's and sessions' resource use, for the Debug tab.
pub async fn system_stats() -> Result<SystemStats> {
    check(Request::get("/api/debug/system").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// Where the server's update to a newer version stands.
pub async fn update_status() -> Result<UpdateStatus> {
    check(Request::get("/api/update").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// What an update would bring. The server fetches for it.
pub async fn check_update() -> Result<UpdateCheck> {
    check(Request::get("/api/update/check").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

pub async fn start_update() -> Result<()> {
    post_update("/api/update").await
}

/// Restarts into the waiting update without waiting any longer.
pub async fn force_update() -> Result<()> {
    post_update("/api/update/force").await
}

/// Drops the waiting update, or dismisses a failed one.
pub async fn cancel_update() -> Result<()> {
    post_update("/api/update/cancel").await
}

async fn post_update(url: &str) -> Result<()> {
    check(Request::post(url).send().await).await.map(|_| ())
}

pub async fn sync_status() -> Result<SyncStatus> {
    check(Request::get("/api/sync").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// The files that differ between two commits.
pub async fn changes(repo: &str, from: &str, to: &str) -> Result<Arc<Changes>> {
    let cache_key = (repo.to_owned(), from.to_owned(), to.to_owned());
    if let Some(c) = CHANGES.with_borrow(|m| m.get(&cache_key).cloned()) {
        return Ok(c);
    }
    let url = format!("/api/changes?repo={repo}&from={from}&to={to}");
    let changes: Changes = check(Request::get(&url).send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    let changes = Arc::new(changes);
    CHANGES.with_borrow_mut(|m| m.insert(cache_key, changes.clone()));
    Ok(changes)
}

/// Fetches the blobs that aren't cached yet.
pub async fn load_blobs(repo: &str, ids: impl IntoIterator<Item = String>) -> Result<()> {
    let mut missing: Vec<String> = ids
        .into_iter()
        .filter(|id| !BLOBS.with_borrow(|m| m.contains_key(id)))
        .collect();
    missing.sort();
    missing.dedup();
    // Keep requests to a reasonable size.
    for chunk in missing.chunks(200) {
        let body = BlobsRequest {
            repo: repo.to_owned(),
            ids: chunk.to_vec(),
        };
        let req = Request::post("/api/blobs")
            .json(&body)
            .map_err(|e| e.to_string())?;
        let resp: BlobsResponse = check(req.send().await)
            .await?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        BLOBS.with_borrow_mut(|m| {
            for (id, blob) in resp.blobs {
                m.insert(id, Arc::new(blob));
            }
        });
    }
    Ok(())
}

/// A blob that `load_blobs` fetched.
pub fn blob(id: &str) -> Option<Arc<Blob>> {
    BLOBS.with_borrow(|m| m.get(id).cloned())
}

/// The blob cache's entry count and the size of its cached text.
pub fn blob_cache_stats() -> (usize, u64) {
    BLOBS.with_borrow(|m| {
        (
            m.len(),
            m.values()
                .map(|b| b.text.as_deref().map_or(0, str::len) as u64)
                .sum(),
        )
    })
}

/// The changes cache's entry count and the total files it holds.
pub fn changes_cache_stats() -> (usize, usize) {
    CHANGES.with_borrow(|m| (m.len(), m.values().map(|c| c.files.len()).sum()))
}

/// The configured repositories.
async fn repos() -> Result<Vec<String>> {
    check(Request::get("/api/repos").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// The configured repositories, refetched when one is added or removed.
pub fn repos_resource() -> LocalResource<Result<Vec<String>>> {
    let updates = expect_context::<Updates>();
    LocalResource::new(move || {
        updates.repos.track();
        repos()
    })
}

/// The saved list of repositories, also those whose clone can't be used.
pub async fn clones() -> Result<Vec<CloneInfo>> {
    check(Request::get("/api/clones").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// Adds the clone at `spec`, a `PATH[:REMOTE]` on the server.
pub async fn add_clone(spec: String) -> Result<()> {
    let req = Request::post("/api/clones")
        .json(&NewClone { spec })
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

/// Takes `owner/name` off the list.
pub async fn remove_clone(repo: &str) -> Result<()> {
    check(Request::delete(&format!("/api/clones/{repo}")).send().await)
        .await
        .map(|_| ())
}

/// Whether the server transcribes dictation.
pub async fn dictation_info() -> Result<DictationInfo> {
    check(Request::get("/api/dictation").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// The backends, with the permission modes and models each offers.
pub async fn agent_backends() -> Result<Vec<AgentBackendInfo>> {
    check(Request::get("/api/agents/backends").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

pub async fn agents() -> Result<Vec<AgentSession>> {
    check(Request::get("/api/agents").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// `None` when there is no such session.
pub async fn agent(id: &str) -> Result<Option<AgentSession>> {
    let resp = Request::get(&format!("/api/agents/{id}"))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status() == 404 {
        return Ok(None);
    }
    check(Ok(resp))
        .await?
        .json()
        .await
        .map(Some)
        .map_err(|e| e.to_string())
}

/// The unstaged changes in a session's worktree.
pub async fn agent_changes(id: &str) -> Result<WorktreeChanges> {
    check(
        Request::get(&format!("/api/agents/{id}/changes"))
            .send()
            .await,
    )
    .await?
    .json()
    .await
    .map_err(|e| e.to_string())
}

/// The commands a new session's prompt in `repo` can start with.
pub async fn slash_commands(repo: &str, backend: AgentBackend) -> Result<Vec<SlashCommand>> {
    check(
        Request::get("/api/slash-commands")
            .query([("repo", repo), ("backend", backend.as_str())])
            .send()
            .await,
    )
    .await?
    .json()
    .await
    .map_err(|e| e.to_string())
}

/// The commands the session's next prompt can start with.
pub async fn agent_slash_commands(id: &str) -> Result<Vec<SlashCommand>> {
    check(
        Request::get(&format!("/api/agents/{id}/slash-commands"))
            .send()
            .await,
    )
    .await?
    .json()
    .await
    .map_err(|e| e.to_string())
}

/// The PRs a session opened, as of the last poll.
pub async fn agent_prs(id: &str) -> Result<Vec<AgentPr>> {
    check(Request::get(&format!("/api/agents/{id}/prs")).send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// What runs in the session, for its Processes tab.
pub async fn processes(id: &str) -> Result<SessionProcesses> {
    check(
        Request::get(&format!("/api/agents/{id}/processes"))
            .send()
            .await,
    )
    .await?
    .json()
    .await
    .map_err(|e| e.to_string())
}

/// The session's open terminals, oldest first.
pub async fn terminals(id: &str) -> Result<Vec<TerminalInfo>> {
    check(
        Request::get(&format!("/api/agents/{id}/terminals"))
            .send()
            .await,
    )
    .await?
    .json()
    .await
    .map_err(|e| e.to_string())
}

/// Starts a login shell in the session's worktree.
pub async fn open_terminal(id: &str) -> Result<TerminalInfo> {
    check(
        Request::post(&format!("/api/agents/{id}/terminals"))
            .send()
            .await,
    )
    .await?
    .json()
    .await
    .map_err(|e| e.to_string())
}

pub async fn close_terminal(id: &str, terminal: u64) -> Result<()> {
    check(
        Request::delete(&format!("/api/agents/{id}/terminals/{terminal}"))
            .send()
            .await,
    )
    .await
    .map(|_| ())
}

pub async fn create_agent(req: &NewAgent) -> Result<AgentSession> {
    let req = Request::post("/api/agents")
        .json(req)
        .map_err(|e| e.to_string())?;
    check(req.send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

pub async fn send_agent_message(
    id: &str,
    prompt: String,
    images: Vec<PromptImage>,
    attachments: Vec<String>,
    permission_mode: PermissionMode,
    model: Option<String>,
    queue: bool,
) -> Result<()> {
    let req = Request::post(&format!("/api/agents/{id}/messages"))
        .json(&AgentMessage {
            prompt,
            permission_mode,
            model,
            images,
            attachments,
            queue,
        })
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

/// Whether the upload `id` is still waiting for its prompt.
pub async fn upload_exists(id: &str) -> Result<bool> {
    let resp = Request::get(&format!("/api/uploads/{id}"))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status() == 404 {
        return Ok(false);
    }
    check(Ok(resp)).await.map(|_| true)
}

/// Deletes an upload no prompt is going to take.
pub async fn delete_upload(id: &str) -> Result<()> {
    let resp = Request::delete(&format!("/api/uploads/{id}"))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status() == 404 {
        return Ok(());
    }
    check(Ok(resp)).await.map(|_| ())
}

pub async fn interrupt_agent(id: &str) -> Result<()> {
    check(
        Request::post(&format!("/api/agents/{id}/interrupt"))
            .send()
            .await,
    )
    .await
    .map(|_| ())
}

/// Shows a session that needs input as idle again.
pub async fn clear_needs_input(id: &str) -> Result<()> {
    check(
        Request::delete(&format!("/api/agents/{id}/needs-input"))
            .send()
            .await,
    )
    .await
    .map(|_| ())
}

/// Answers a permission request; the server has a 404 for a request that
/// stopped waiting, such as one cut off by a restart.
pub async fn approve(id: &str, approval: &Approval) -> Result<()> {
    let resp = Request::post(&format!("/api/agents/{id}/approvals"))
        .json(approval)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status() == 404 {
        return Err("This request isn't waiting anymore.".into());
    }
    check(Ok(resp)).await.map(|_| ())
}

pub async fn delete_agent(id: &str) -> Result<()> {
    check(Request::delete(&format!("/api/agents/{id}")).send().await)
        .await
        .map(|_| ())
}

pub async fn cleanup() -> Result<CleanupState> {
    check(Request::get("/api/cleanup").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

pub async fn delete_cleanup_item(id: i64) -> Result<()> {
    check(Request::delete(&format!("/api/cleanup/{id}")).send().await)
        .await
        .map(|_| ())
}

/// Hands cleanup items off to a new agent session, in plan mode.
pub async fn create_cleanup_session(req: &NewCleanupSession) -> Result<AgentSession> {
    let req = Request::post("/api/cleanup/sessions")
        .json(req)
        .map_err(|e| e.to_string())?;
    check(req.send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

pub async fn wrap_up_agent(id: &str, wrap_up: &WrapUp) -> Result<()> {
    let req = Request::post(&format!("/api/agents/{id}/wrap-up"))
        .json(wrap_up)
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

/// Asks for a handoff to be written from the session's transcript; the
/// proposal shows up in the transcript.
pub async fn write_handoff(id: &str, req: &WriteHandoff) -> Result<()> {
    let req = Request::post(&format!("/api/agents/{id}/handoff"))
        .json(req)
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

/// Answers the handoff `proposal` written for the user in the session's
/// transcript; the server has a 404 for one that was answered already.
pub async fn answer_handoff(id: &str, proposal: &str, answer: &AnswerHandoff) -> Result<()> {
    let resp = Request::post(&format!("/api/agents/{id}/handoff/{proposal}"))
        .json(answer)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.status() == 404 {
        return Err("This handoff isn't waiting anymore.".into());
    }
    check(Ok(resp)).await.map(|_| ())
}

/// Comments on the PR itself.
pub async fn add_comment(key: &PrKey, body: String) -> Result<()> {
    let req = Request::post(&format!("{}/comments", pr_url(key)))
        .json(&NewComment { body })
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

/// Replies to a thread: right away, or in the viewer's pending review if
/// `review`.
pub async fn reply_to_thread(key: &PrKey, thread: &str, body: String, review: bool) -> Result<()> {
    let req = Request::post(&format!("{}/threads/{thread}/replies", pr_url(key)))
        .json(&NewReply { body, review })
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

pub async fn set_thread_resolved(key: &PrKey, thread: &str, resolved: bool) -> Result<()> {
    let url = format!("{}/threads/{thread}/resolve", pr_url(key));
    let req = if resolved {
        Request::post(&url)
    } else {
        Request::delete(&url)
    };
    check(req.send().await).await.map(|_| ())
}

/// Adds a thread to the viewer's pending review, starting one if needed.
pub async fn add_review_thread(key: &PrKey, thread: &NewThread) -> Result<()> {
    let req = Request::post(&format!("{}/review/comments", pr_url(key)))
        .json(thread)
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

/// Edits the PR's title or description. A field left `None` keeps its
/// text.
pub async fn edit_pr(key: &PrKey, edit: &EditPr) -> Result<()> {
    let req = Request::patch(&pr_url(key))
        .json(edit)
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

/// Edits a pending comment by its GraphQL ID.
pub async fn edit_review_comment(key: &PrKey, comment: &str, body: String) -> Result<()> {
    let req = Request::patch(&format!("{}/review/comments/{comment}", pr_url(key)))
        .json(&NewComment { body })
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

pub async fn delete_review_comment(key: &PrKey, comment: &str) -> Result<()> {
    check(
        Request::delete(&format!("{}/review/comments/{comment}", pr_url(key)))
            .send()
            .await,
    )
    .await
    .map(|_| ())
}

pub async fn submit_review(key: &PrKey, review: &SubmitReview) -> Result<()> {
    let req = Request::post(&format!("{}/review", pr_url(key)))
        .json(review)
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

pub async fn discard_review(key: &PrKey) -> Result<()> {
    check(
        Request::delete(&format!("{}/review", pr_url(key)))
            .send()
            .await,
    )
    .await
    .map(|_| ())
}

/// The sessions associated with each PR that has any.
pub async fn inbox_agents() -> Result<Vec<PrAgentDots>> {
    check(Request::get("/api/inbox-agents").send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// The sessions associated with the PR, oldest first.
pub async fn pr_agents(key: &PrKey) -> Result<Vec<AgentSession>> {
    check(
        Request::get(&format!("{}/agents", pr_url(key)))
            .send()
            .await,
    )
    .await?
    .json()
    .await
    .map_err(|e| e.to_string())
}

pub async fn merge(key: &PrKey, merge: &MergeRequest) -> Result<Merged> {
    let req = Request::post(&format!("{}/merge", pr_url(key)))
        .json(merge)
        .map_err(|e| e.to_string())?;
    check(req.send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// How the merge the server started as `uuid` is doing.
pub async fn merge_progress(key: &PrKey, uuid: &str) -> Result<MergeProgress> {
    check(
        Request::get(&format!("{}/merge/{uuid}", pr_url(key)))
            .send()
            .await,
    )
    .await?
    .json()
    .await
    .map_err(|e| e.to_string())
}

/// Adds the PR to its merge queue, or to the front when `e.jump`. A PR
/// in a GitHub stack goes through the merge-async API instead, whose
/// merge ID comes back for polling.
pub async fn enqueue(key: &PrKey, e: &Enqueue) -> Result<Option<Merged>> {
    let req = Request::post(&format!("{}/queue", pr_url(key)))
        .json(e)
        .map_err(|e| e.to_string())?;
    check(req.send().await)
        .await?
        .json()
        .await
        .map_err(|e| e.to_string())
}

/// Takes the PR out of its merge queue.
pub async fn dequeue(key: &PrKey) -> Result<()> {
    check(
        Request::delete(&format!("{}/queue", pr_url(key)))
            .send()
            .await,
    )
    .await
    .map(|_| ())
}

/// Re-runs the replaced runs that GitHub still counts against the PR's
/// checks and those of the PRs below it in its stack.
pub async fn rerun_checks(key: &PrKey) -> Result<()> {
    check(
        Request::post(&format!("{}/rerun-checks", pr_url(key)))
            .send()
            .await,
    )
    .await
    .map(|_| ())
}

/// Changes who's asked to review the PR: what the picker's ticks added
/// and removed, or a re-request's add of one user.
pub async fn change_reviewers(key: &PrKey, change: &ReviewerChange) -> Result<()> {
    let req = Request::post(&format!("{}/reviewers", pr_url(key)))
        .json(change)
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

/// The reviewers the picker can offer: the suggested ones first, then
/// the assignable users and the organization's teams matching `q`.
pub async fn reviewer_candidates(key: &PrKey, q: &str) -> Result<ReviewerCandidates> {
    check(
        Request::get(&format!(
            "{}/reviewers/candidates?q={}",
            pr_url(key),
            String::from(js_sys::encode_uri_component(q)),
        ))
        .send()
        .await,
    )
    .await?
    .json()
    .await
    .map_err(|e| e.to_string())
}

/// Makes the PR join its merge queue once its requirements are met.
pub async fn enable_auto_merge(key: &PrKey, m: &AutoMerge) -> Result<()> {
    let req = Request::post(&format!("{}/auto-merge", pr_url(key)))
        .json(m)
        .map_err(|e| e.to_string())?;
    check(req.send().await).await.map(|_| ())
}

/// Stops the PR joining its merge queue when ready.
pub async fn disable_auto_merge(key: &PrKey) -> Result<()> {
    check(
        Request::delete(&format!("{}/auto-merge", pr_url(key)))
            .send()
            .await,
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use grenadine_core::api::{ChangeStatus, FileChange};

    use super::*;

    #[test]
    fn the_caches_report_their_sizes() {
        let change = |path: &str| FileChange {
            status: ChangeStatus::Modified,
            old_path: Some(path.to_owned()),
            new_path: Some(path.to_owned()),
            old_blob: None,
            new_blob: None,
        };
        CHANGES.with_borrow_mut(|m| {
            m.insert(
                ("r".into(), "a".into(), "b".into()),
                Arc::new(Changes {
                    files: vec![change("x"), change("y")],
                }),
            );
            m.insert(
                ("r".into(), "b".into(), "c".into()),
                Arc::new(Changes {
                    files: vec![change("z")],
                }),
            );
        });
        BLOBS.with_borrow_mut(|m| {
            m.insert(
                "a".into(),
                Arc::new(Blob {
                    text: Some("hello".into()),
                    size: 5,
                }),
            );
            m.insert(
                "b".into(),
                Arc::new(Blob {
                    text: None,
                    size: 100,
                }),
            );
        });
        assert_eq!(changes_cache_stats(), (2, 3));
        assert_eq!(blob_cache_stats(), (2, 5));
    }
}
