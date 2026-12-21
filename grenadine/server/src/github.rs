//! The GitHub API: searches, PR details, PRs by branch, the head branch's
//! activity log and review comments.

use std::collections::BTreeMap;
use std::process::Command;

use anyhow::{Context, Result, anyhow, bail};
use chrono::DateTime;
use grenadine_core::api::{
    ApiResource, AutoMerge, Check, CiStatus, Enqueue, GitHubUsage, IssueComment, MergeInfo,
    MergeMethod, MergeQueueInfo, MergeState, MergeStatus, NewThread, Person, PrKey, QueueEntry,
    QueueState, RequestPriority, RequestedReviewer, Review, ReviewComment, ReviewDecision,
    ReviewEvent, ReviewInfo, ReviewState, ReviewerCandidates, Side, StackMerge, StackMergePr,
    StackPr, StaleRun, SubmitReview, TeamRef, ThreadCounts,
};
use grenadine_core::filter::{PrFacts, ReviewFact};
use grenadine_core::versions::{Activity, ActivityKind, ForcePush};
use reqwest::header;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::ratelimit::{self, LimitState, RateLimited};

pub const API: &str = "https://api.github.com";

/// Reads the token of the `gh` CLI's login.
pub fn gh_token() -> Result<String> {
    let out = Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com"])
        .output()
        .context("failed to run `gh auth token`; is the gh CLI installed?")?;
    if !out.status.success() {
        bail!(
            "`gh auth token` failed ({}); run `gh auth login`",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

#[derive(Clone)]
pub struct GitHub {
    http: reqwest::Client,
    api: String,
    /// The limits the responses reported and the requests sent, for
    /// admission and the Debug tab.
    usage: std::sync::Arc<std::sync::Mutex<ratelimit::Usage>>,
}

/// One PR that a search found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub key: PrKey,
    pub title: String,
    pub author: String,
    /// OPEN, CLOSED or MERGED.
    pub state: String,
    pub is_draft: bool,
    /// In a merge queue; `state` stays OPEN while one is.
    pub queued: bool,
    pub url: String,
    pub updated_at: String,
    pub head_oid: String,
    pub threads: ThreadCounts,
    /// `None` when the head has no checks.
    pub ci: Option<CiStatus>,
    /// `None` when GitHub has no decision.
    pub review_decision: Option<ReviewDecision>,
    /// What the inbox filters evaluate locally; see core::filter.
    pub facts: PrFacts,
}

/// One page of a search's results.
#[derive(Clone, Debug)]
pub struct SearchPage {
    pub hits: Vec<Hit>,
    /// How many hits the search found in total, fetched or not.
    pub issue_count: u64,
    pub has_next_page: bool,
    /// Pass back as `after` for the next page.
    pub end_cursor: Option<String>,
}

/// Everything about a PR that its sync needs from GraphQL.
#[derive(Clone, Debug)]
pub struct PrData {
    pub title: String,
    pub body: String,
    pub author: String,
    pub state: String,
    pub is_draft: bool,
    /// In a merge queue.
    pub queued: bool,
    pub url: String,
    pub created_at: String,
    pub updated_at: String,
    pub base_ref: String,
    /// The commit the base branch pointed at: its tip while the PR is open,
    /// and the tip when it was merged or closed afterwards.
    pub base_oid: String,
    /// The base branch no longer exists, as after a stack's merge deleted
    /// the head branch of the PR below.
    pub base_deleted: bool,
    pub head_ref: String,
    pub head_oid: String,
    /// `owner/name` of the repository the head branch lives in; `None` when
    /// it was deleted.
    pub head_repo: Option<String>,
    pub force_pushes: Vec<ForcePush>,
    /// The PR's commits in order, each with the time its first check suite
    /// was created (a stand-in for when it was pushed).
    pub commits: Vec<(String, Option<i64>)>,
    /// The combined state of the checks on the head, the same that a
    /// search reports as `Hit::ci`.
    pub ci: Option<CiStatus>,
    /// `None` when GitHub failed to report some of it; `review_error` then
    /// says why.
    pub review: Option<ReviewInfo>,
    pub review_error: Option<String>,
    /// The comments of the viewer's pending review. Empty when `review` is
    /// `None`, as they're part of what `review_error` is about.
    pub pending: Vec<ReviewComment>,
}

/// A review thread of a PR, as `GitHub::review_threads` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadState {
    /// The thread's GraphQL ID.
    pub id: String,
    pub resolved: bool,
    pub resolved_by: Option<Person>,
    /// The viewer may resolve the thread, or unresolve it if it's resolved.
    pub can_resolve: bool,
    pub side: Side,
    /// The side a multi-line thread starts on.
    pub start_side: Option<Side>,
}

/// The viewer's pending review on a PR, as `GitHub::pending_review`
/// reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingReview {
    /// The PR's GraphQL ID.
    pub pr_id: String,
    /// The review's GraphQL ID; `None` when the viewer has no pending
    /// review on the PR.
    pub review: Option<String>,
    /// How many comments the review has.
    pub comments: usize,
}

/// Something to add to the viewer's pending review, see
/// `GitHub::add_to_review`.
#[derive(Clone, Copy, Debug)]
pub enum ReviewItem<'a> {
    Thread(&'a NewThread),
    Reply { thread: &'a str, body: &'a str },
}

/// Which branch of a PR `GitHub::prs_by_ref` matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefField {
    Head,
    Base,
}

/// An open or merged PR that `GitHub::prs_by_ref` found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefPr {
    /// Its `parent` is always `None`; the stack walk fills it in.
    pub pr: StackPr,
    pub base_ref: String,
    pub head_ref: String,
    /// The head branch lives in a fork, so no PR can target it.
    pub cross_repo: bool,
    pub merged_at: Option<String>,
}

/// A GitHub stack: its number and its open, unmerged PRs, bottom first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GhStack {
    pub number: u64,
    pub open: Vec<u64>,
}

/// What looking up a PR's stack found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StackLookup {
    /// The repository doesn't have stacked PRs turned on.
    Off,
    /// The PR is in no stack.
    None,
    Found(GhStack),
}

/// Where a PR that `GitHub::pr_statuses` looked up stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrStatus {
    /// OPEN, CLOSED or MERGED.
    pub state: String,
    /// In a merge queue.
    pub queued: bool,
    /// Whether it conflicts with its base; `None` while GitHub is still
    /// working that out.
    pub conflicting: Option<bool>,
    pub title: String,
    /// The base branch's name.
    pub base_ref: String,
    /// The head branch's tip commit.
    pub head_oid: String,
    /// The combined state of the checks on its head, as `combined_ci`
    /// works it out; `None` when it has none.
    pub ci: Option<CiStatus>,
}

/// A full sync reads everything `pr_statuses` does, so it can report the
/// same status without a separate lookup.
impl From<&PrData> for PrStatus {
    fn from(data: &PrData) -> Self {
        Self {
            state: data.state.clone(),
            queued: data.queued,
            conflicting: data.review.as_ref().and_then(|r| r.merge.conflicting),
            title: data.title.clone(),
            base_ref: data.base_ref.clone(),
            head_oid: data.head_oid.clone(),
            // The checks the PR page shows, when the review fields could
            // be read.
            ci: data.review.as_ref().map_or(data.ci, |r| r.ci),
        }
    }
}

/// Parses an RFC 3339 timestamp into Unix seconds.
pub fn unix(ts: &str) -> Result<i64> {
    Ok(DateTime::parse_from_rfc3339(ts)
        .with_context(|| format!("bad timestamp {ts}"))?
        .timestamp())
}

/// Builds the GitHub search query for an inbox filter: `is:pr`, the
/// filter parenthesised because AND binds tighter than OR, the
/// repositories OR'd into one `repo:` group because space-separated
/// `repo:` qualifiers would AND, and any `sort:` tokens moved to the
/// end. A group is omitted when it would be empty.
pub fn search_query(filter: &str, repos: &[String]) -> String {
    let (sorts, terms): (Vec<&str>, Vec<&str>) = filter
        .split_whitespace()
        .partition(|t| t.starts_with("sort:"));
    let mut parts = vec!["is:pr".to_owned()];
    if !terms.is_empty() {
        parts.push(format!("({})", terms.join(" ")));
    }
    if !repos.is_empty() {
        let group = repos
            .iter()
            .map(|r| format!("repo:{r}"))
            .collect::<Vec<_>>()
            .join(" OR ");
        parts.push(format!("({group})"));
    }
    parts.extend(sorts.iter().map(|s| s.to_string()));
    parts.join(" ")
}

pub const SEARCH_LIMIT: usize = 100;

/// What a search's PR fields are, beyond the PR's metadata: its review
/// decision, whether it's in a merge queue, its review threads and the
/// checks on its head. Joining a queue doesn't change `updatedAt`, so
/// `isInMergeQueue` must be fetched for the resync check to see it.
const SEARCH_STATUS_FIELDS: &str = "reviewDecision isInMergeQueue
    reviewThreads(first: 100) { totalCount nodes { isResolved } }
    commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }";

/// The checks on a commit, as `head_checks` reads them. Every query that
/// uses it must append it.
const CHECKS_FRAGMENT: &str = "
fragment Checks on StatusCheckRollup {
  state
  contexts(first: 100) {
    pageInfo { hasNextPage }
    nodes {
      ... on CheckRun {
        name status conclusion detailsUrl startedAt
        checkSuite { workflowRun { databaseId workflow { name } } }
      }
      ... on StatusContext { context state targetUrl }
    }
  }
}
";

/// Maps a check run's `CheckStatusState` and `CheckConclusionState`.
/// Checks that finished without passing or failing, e.g. skipped ones,
/// have no status.
fn check_run_status(status: &str, conclusion: &str) -> Option<CiStatus> {
    if status != "COMPLETED" {
        return Some(CiStatus::Running);
    }
    match conclusion {
        "SUCCESS" => Some(CiStatus::Passing),
        "FAILURE" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED" | "STARTUP_FAILURE" => {
            Some(CiStatus::Failing)
        }
        _ => None,
    }
}

/// Maps a `PullRequestReviewDecision`; `None` for none.
fn review_decision(s: &str) -> Option<ReviewDecision> {
    match s {
        "" => None,
        "APPROVED" => Some(ReviewDecision::Approved),
        "CHANGES_REQUESTED" => Some(ReviewDecision::ChangesRequested),
        "REVIEW_REQUIRED" => Some(ReviewDecision::ReviewRequired),
        _ => {
            tracing::warn!("unknown review decision {s:?}");
            Some(ReviewDecision::Unknown)
        }
    }
}

/// Maps a `MergeStateStatus`.
fn merge_state(s: &str) -> MergeState {
    match s {
        "BEHIND" => MergeState::Behind,
        "BLOCKED" => MergeState::Blocked,
        "CLEAN" => MergeState::Clean,
        "DIRTY" => MergeState::Dirty,
        "DRAFT" => MergeState::Draft,
        "HAS_HOOKS" => MergeState::HasHooks,
        "UNSTABLE" => MergeState::Unstable,
        "UNKNOWN" => MergeState::Unknown,
        _ => {
            tracing::warn!("unknown merge state {s:?}");
            MergeState::Unknown
        }
    }
}

/// Maps a `MergeQueueEntryState`.
fn queue_state(s: &str) -> QueueState {
    match s {
        "AWAITING_CHECKS" => QueueState::AwaitingChecks,
        "LOCKED" => QueueState::Locked,
        "MERGEABLE" => QueueState::Mergeable,
        "QUEUED" => QueueState::Queued,
        "UNMERGEABLE" => QueueState::Unmergeable,
        _ => {
            tracing::warn!("unknown queue state {s:?}");
            QueueState::Unknown
        }
    }
}

/// What a merge-async request came back with.
pub enum MergeAsync {
    /// The merge runs; `merge_progress` reports on it under the ID.
    Pending(String),
    /// It finished already: merged, or enqueued for a queue request.
    Done(MergeStatus),
}

/// Maps a merge-async response's `status`; anything unexpected is still
/// in flight.
fn merge_async_status(v: &Value) -> MergeStatus {
    match str_at(v, "/status") {
        "merged" => MergeStatus::Merged,
        "enqueued" => MergeStatus::Enqueued,
        "failed" => MergeStatus::Failed(str_at(v, "/details/message").to_owned()),
        _ => MergeStatus::Pending,
    }
}

/// How the PR relates to the merge queue of its base branch in a
/// `PR_QUERY` response; `None` when the branch has no queue.
fn queue_info(pr: &Value) -> Option<MergeQueueInfo> {
    if pr["isMergeQueueEnabled"].as_bool() != Some(true) {
        return None;
    }
    let entry = pr.pointer("/mergeQueueEntry/position").and_then(|p| {
        Some(QueueEntry {
            position: p.as_u64()? as u32,
            state: queue_state(str_at(pr, "/mergeQueueEntry/state")),
        })
    });
    Some(MergeQueueInfo {
        method: MergeMethod::from_github(str_at(pr, "/mergeQueue/configuration/mergeMethod")),
        entry,
        auto_merge: !pr["autoMergeRequest"].is_null(),
        can_enable_auto_merge: pr["viewerCanEnableAutoMerge"].as_bool().unwrap_or(false),
        can_disable_auto_merge: pr["viewerCanDisableAutoMerge"].as_bool().unwrap_or(false),
    })
}

/// The extra fields a search selects when its inbox filter is evaluated
/// locally, besides the review decision and merge queue flag that every
/// search has. They cost a lot — every review and review request counts
/// towards the request's node limit — so searches that never read them
/// don't ask.
const SEARCH_FACT_FIELDS: &str = "
    reviews(first: 100) { nodes { author { __typename login } state } }
    reviewRequests(first: 100) { nodes { requestedReviewer { __typename ... on User { login } } } }";

/// Maps a `StatusState` of a commit's check rollup.
fn ci_status(state: &str) -> Option<CiStatus> {
    match state {
        "SUCCESS" => Some(CiStatus::Passing),
        "FAILURE" | "ERROR" => Some(CiStatus::Failing),
        "PENDING" | "EXPECTED" => Some(CiStatus::Running),
        _ => None,
    }
}

const PR_QUERY: &str = r#"
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      title body url state isDraft isInMergeQueue createdAt updatedAt
      author { login }
      baseRefName baseRefOid headRefName headRefOid
      baseBranch: baseRef { name }
      baseRef {
        refUpdateRule { requiresConversationResolution }
        rules(first: 100) {
          nodes {
            parameters {
              ... on PullRequestParameters { requiredReviewThreadResolution }
            }
          }
        }
      }
      headRepository { nameWithOwner }
      timelineItems(first: 100, itemTypes: [HEAD_REF_FORCE_PUSHED_EVENT]) {
        nodes {
          ... on HeadRefForcePushedEvent {
            createdAt
            beforeCommit { oid }
            afterCommit { oid }
            actor { login avatarUrl ... on User { name } }
          }
        }
      }
      commits(first: 100) {
        nodes { commit { oid checkSuites(first: 10) { nodes { createdAt } } } }
      }
      reviewDecision mergeable mergeStateStatus viewerCanMergeAsAdmin
      viewerCanUpdate
      isMergeQueueEnabled
      mergeQueue { configuration { mergeMethod } }
      mergeQueueEntry { position state jump }
      stack {
        baseRefName
        entries(first: 100) {
          nodes {
            position
            pullRequest {
              number title headRefName state isDraft mergeable mergeStateStatus
              reviewDecision
              commits(last: 1) {
                nodes { commit { statusCheckRollup { ...Checks } } }
              }
            }
          }
        }
      }
      stackEntry { position }
      autoMergeRequest { enabledAt }
      viewerCanEnableAutoMerge viewerCanDisableAutoMerge
      reviews(last: 100) {
        nodes { state body submittedAt url commit { oid } author { ...Who } }
      }
      pending: reviews(states: [PENDING], first: 1) {
        nodes {
          id viewerDidAuthor
          comments(first: 100) {
            nodes {
              id databaseId body path line startLine originalLine originalStartLine
              subjectType createdAt url
              replyTo { databaseId }
              originalCommit { oid }
            }
          }
        }
      }
      reviewRequests(first: 20) {
        nodes {
          requestedReviewer {
            __typename
            ... on User { login name avatarUrl }
            # Team's name isn't nullable while User's is; the same field
            # can't be both, so the team's is aliased.
            ... on Team { teamName: name slug }
            ... on Bot { login avatarUrl }
            ... on Mannequin { login }
          }
        }
      }
      comments(last: 100) {
        nodes { body createdAt url author { ...Who } }
      }
      head: commits(last: 1) {
        nodes {
          commit {
            statusCheckRollup { state ...Checks }
          }
        }
      }
    }
    mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed
    viewerDefaultMergeMethod deleteBranchOnMerge
  }
  viewer { login }
}

fragment Who on Actor { login avatarUrl ... on User { name } }
"#;

const THREADS_QUERY: &str = r#"
query($owner: String!, $name: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $after) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id diffSide startDiffSide
          isResolved viewerCanResolve viewerCanUnresolve
          resolvedBy { login name avatarUrl }
          comments(first: 1) { nodes { databaseId } }
        }
      }
    }
  }
}
"#;

/// The nodes of the connection at `ptr`.
fn nodes<'a>(v: &'a Value, ptr: &str) -> impl Iterator<Item = &'a Value> {
    v.pointer(ptr)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

/// The login of the author of a PR, review or comment; GitHub reports
/// deleted users as `null`, and shows them as "ghost".
fn author_login(v: &Value) -> &str {
    Some(str_at(v, "/author/login"))
        .filter(|s| !s.is_empty())
        .unwrap_or("ghost")
}

/// The author of a review or comment, see `author_login`.
fn author_at(v: &Value) -> Person {
    person_at(&v["author"]).unwrap_or_else(|| Person {
        login: Some(author_login(v).to_owned()),
        ..Person::default()
    })
}

/// The fields of `PR_QUERY` that `review_info` and `pending_review` read,
/// as the start of the `path` of an error in them.
const REVIEW_FIELDS: &[&[&str]] = &[
    &["viewer"],
    &["repository", "mergeCommitAllowed"],
    &["repository", "squashMergeAllowed"],
    &["repository", "rebaseMergeAllowed"],
    &["repository", "viewerDefaultMergeMethod"],
    &["repository", "deleteBranchOnMerge"],
    &["repository", "pullRequest", "reviewDecision"],
    &["repository", "pullRequest", "mergeable"],
    &["repository", "pullRequest", "mergeStateStatus"],
    &["repository", "pullRequest", "viewerCanMergeAsAdmin"],
    &["repository", "pullRequest", "isMergeQueueEnabled"],
    &["repository", "pullRequest", "mergeQueue"],
    &["repository", "pullRequest", "mergeQueueEntry"],
    &["repository", "pullRequest", "stack"],
    &["repository", "pullRequest", "stackEntry"],
    &["repository", "pullRequest", "autoMergeRequest"],
    &["repository", "pullRequest", "viewerCanEnableAutoMerge"],
    &["repository", "pullRequest", "viewerCanDisableAutoMerge"],
    &["repository", "pullRequest", "viewerCanUpdate"],
    &["repository", "pullRequest", "reviews"],
    &["repository", "pullRequest", "pending"],
    &["repository", "pullRequest", "reviewRequests"],
    &["repository", "pullRequest", "comments"],
    &["repository", "pullRequest", "head"],
];

/// The message of the first of `errors` in a field that `review_info`
/// reads. GitHub leaves such fields `null` and still returns the rest.
fn review_error(errors: &[Value]) -> Option<String> {
    errors
        .iter()
        .find(|e| {
            let path: Vec<&str> = nodes(e, "/path").filter_map(Value::as_str).collect();
            REVIEW_FIELDS.iter().any(|f| path.starts_with(f))
        })
        .map(|e| {
            Some(str_at(e, "/message"))
                .filter(|m| !m.is_empty())
                .unwrap_or("unknown error")
                .to_owned()
        })
}

/// The contexts of a `...Checks` fragment, the `statusCheckRollup` of a
/// commit, split into the ones that count and the check runs that later
/// runs of the same check replaced.
fn split_contexts(rollup: Option<&Value>) -> (Vec<&Value>, Vec<&Value>) {
    // A commit keeps the runs that later runs of the same workflow
    // superseded, e.g. ones a concurrency group cancelled. Only the run of
    // each check that started last counts; one that hasn't started yet is a
    // queued re-run, so it's the newest.
    let contexts: Vec<&Value> = rollup
        .map(|r| nodes(r, "/contexts/nodes").collect())
        .unwrap_or_default();
    let mut latest: BTreeMap<(&str, &str), &Value> = BTreeMap::new();
    for &c in contexts.iter().filter(|c| !str_at(c, "/name").is_empty()) {
        let key = (
            str_at(c, "/checkSuite/workflowRun/workflow/name"),
            str_at(c, "/name"),
        );
        let started = Some(str_at(c, "/startedAt")).filter(|s| !s.is_empty());
        latest
            .entry(key)
            .and_modify(|kept| {
                let kept_started = Some(str_at(kept, "/startedAt")).filter(|s| !s.is_empty());
                if started.is_none() || kept_started.is_some_and(|k| Some(k) <= started) {
                    *kept = c;
                }
            })
            .or_insert(c);
    }
    contexts.into_iter().partition(|&c| {
        str_at(c, "/name").is_empty() || latest.values().any(|&kept| std::ptr::eq(kept, c))
    })
}

/// The checks of a `...Checks` fragment, the `statusCheckRollup` of a
/// commit.
fn head_checks(rollup: Option<&Value>) -> Vec<Check> {
    split_contexts(rollup)
        .0
        .into_iter()
        .filter_map(|c| {
            let opt = |ptr: &str| {
                Some(str_at(c, ptr))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            };
            if let Some(name) = opt("/name") {
                Some(Check {
                    name,
                    status: check_run_status(str_at(c, "/status"), str_at(c, "/conclusion")),
                    url: opt("/detailsUrl"),
                })
            } else {
                Some(Check {
                    name: opt("/context")?,
                    status: ci_status(str_at(c, "/state")),
                    url: opt("/targetUrl"),
                })
            }
        })
        .collect()
}

/// The replaced runs that fail a commit's checks for GitHub alone: the
/// failed or cancelled runs that `head_checks` drops, when GitHub's
/// combined state of the `...Checks` fragment is failing while every
/// check that `head_checks` keeps is done and none failed. GitHub's
/// state can count a replaced run, so a push that starts a workflow twice
/// leaves the cancelled twin failing the commit, and a required check
/// with it, until that run is re-run. While a check still runs there's
/// nothing to say yet: it may be the re-run that replaces one. Nor is
/// there when the commit has more contexts than the fragment reads: one
/// beyond them may be what fails.
fn stale_runs(rollup: Option<&Value>) -> Vec<StaleRun> {
    let failing = matches!(
        rollup.map(|r| str_at(r, "/state")),
        Some("FAILURE" | "ERROR")
    );
    let truncated = rollup
        .and_then(|r| r.pointer("/contexts/pageInfo/hasNextPage"))
        .and_then(Value::as_bool)
        == Some(true);
    if !failing || truncated || combined_ci(&head_checks(rollup)) != Some(CiStatus::Passing) {
        return Vec::new();
    }
    split_contexts(rollup)
        .1
        .into_iter()
        .filter(|c| {
            check_run_status(str_at(c, "/status"), str_at(c, "/conclusion"))
                == Some(CiStatus::Failing)
        })
        .map(|c| StaleRun {
            name: str_at(c, "/name").to_owned(),
            url: Some(str_at(c, "/detailsUrl"))
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            run_id: c
                .pointer("/checkSuite/workflowRun/databaseId")
                .and_then(Value::as_u64),
        })
        .collect()
}

/// The combined state of `checks`. It's GitHub's rule, which counts
/// checks that were skipped or neutral as passing, but without the runs
/// that `head_checks` drops: GitHub's own combined state counts those
/// too, so a cancelled run fails it for good.
fn combined_ci(checks: &[Check]) -> Option<CiStatus> {
    [CiStatus::Failing, CiStatus::Running]
        .into_iter()
        .find(|&s| checks.iter().any(|c| c.status == Some(s)))
        .or((!checks.is_empty()).then_some(CiStatus::Passing))
}

/// Where the PR node of a `pr_statuses` lookup stands; `None` when
/// GitHub didn't find the PR.
fn pr_status(pr: &Value) -> Option<PrStatus> {
    let state = str_at(pr, "/state");
    if state.is_empty() {
        return None;
    }
    // GitHub says UNKNOWN until it has tried merging.
    let conflicting = match str_at(pr, "/mergeable") {
        "CONFLICTING" => Some(true),
        "MERGEABLE" => Some(false),
        _ => None,
    };
    Some(PrStatus {
        state: state.to_owned(),
        queued: pr["isInMergeQueue"].as_bool().unwrap_or_default(),
        conflicting,
        title: str_at(pr, "/title").to_owned(),
        base_ref: str_at(pr, "/baseRefName").to_owned(),
        head_oid: str_at(pr, "/headRefOid").to_owned(),
        // Not GitHub's own combined state, which a superseded cancelled
        // run fails: the same as the PR page's.
        ci: combined_ci(&head_checks(
            pr.pointer("/commits/nodes/0/commit/statusCheckRollup"),
        )),
    })
}

/// A search's PR node as a hit.
fn hit_from_node(n: &Value) -> Hit {
    Hit {
        key: PrKey {
            repo: str_at(n, "/repository/nameWithOwner").to_owned(),
            number: n["number"].as_u64().unwrap_or_default(),
        },
        title: str_at(n, "/title").to_owned(),
        author: author_login(n).to_owned(),
        state: str_at(n, "/state").to_owned(),
        is_draft: n["isDraft"].as_bool().unwrap_or_default(),
        queued: n["isInMergeQueue"].as_bool().unwrap_or_default(),
        url: str_at(n, "/url").to_owned(),
        updated_at: str_at(n, "/updatedAt").to_owned(),
        head_oid: str_at(n, "/headRefOid").to_owned(),
        threads: ThreadCounts {
            // Only the first 100 threads say whether they're resolved;
            // that's plenty in practice.
            resolved: nodes(n, "/reviewThreads/nodes")
                .filter(|t| t["isResolved"].as_bool() == Some(true))
                .count() as u32,
            total: n
                .pointer("/reviewThreads/totalCount")
                .and_then(Value::as_u64)
                .unwrap_or_default() as u32,
        },
        ci: ci_status(str_at(n, "/commits/nodes/0/commit/statusCheckRollup/state")),
        review_decision: review_decision(str_at(n, "/reviewDecision")),
        facts: PrFacts {
            title: str_at(n, "/title").to_owned(),
            author: author_login(n).to_owned(),
            state: str_at(n, "/state").to_owned(),
            is_draft: n["isDraft"].as_bool().unwrap_or_default(),
            archived: n
                .pointer("/repository/isArchived")
                .and_then(Value::as_bool)
                .unwrap_or_default(),
            queued: n["isInMergeQueue"].as_bool().unwrap_or_default(),
            review_decision: Some(str_at(n, "/reviewDecision"))
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            reviews: nodes(n, "/reviews/nodes")
                .map(|r| ReviewFact {
                    author: str_at(r, "/author/login").to_owned(),
                    bot: str_at(r, "/author/__typename") == "Bot",
                    state: str_at(r, "/state").to_owned(),
                })
                .collect(),
            // Teams asked to review aren't Users, so they don't make it.
            user_review_requests: nodes(n, "/reviewRequests/nodes")
                .filter(|r| str_at(r, "/requestedReviewer/__typename") == "User")
                .map(|r| str_at(r, "/requestedReviewer/login").to_owned())
                .collect(),
        },
    }
}

/// The reviews, the conversation, the checks and the merge state from a
/// `PR_QUERY` response; `data` is the whole response, `pr` its pull
/// request.
fn review_info(data: &Value, pr: &Value) -> ReviewInfo {
    let reviews = nodes(pr, "/reviews/nodes")
        .filter_map(|r| {
            let state = match str_at(r, "/state") {
                "APPROVED" => ReviewState::Approved,
                "CHANGES_REQUESTED" => ReviewState::ChangesRequested,
                "COMMENTED" => ReviewState::Commented,
                "DISMISSED" => ReviewState::Dismissed,
                // Pending reviews haven't been submitted yet.
                _ => return None,
            };
            Some(Review {
                author: author_at(r),
                state,
                body: str_at(r, "/body").to_owned(),
                submitted_at: str_at(r, "/submittedAt").to_owned(),
                url: str_at(r, "/url").to_owned(),
                commit: r
                    .pointer("/commit/oid")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        })
        .collect();
    let requested = nodes(pr, "/reviewRequests/nodes")
        .filter_map(|n| {
            let r = &n["requestedReviewer"];
            match str_at(r, "/__typename") {
                "Team" => Some(str_at(r, "/teamName"))
                    .filter(|s| !s.is_empty())
                    .map(|name| {
                        RequestedReviewer::Team(TeamRef {
                            name: name.to_owned(),
                            slug: str_at(r, "/slug").to_owned(),
                        })
                    }),
                _ => person_at(r).map(RequestedReviewer::Person),
            }
        })
        .collect();
    let comments = nodes(pr, "/comments/nodes")
        .map(|c| IssueComment {
            author: author_at(c),
            body: str_at(c, "/body").to_owned(),
            created_at: str_at(c, "/createdAt").to_owned(),
            url: str_at(c, "/url").to_owned(),
        })
        .collect();
    let rollup = pr.pointer("/head/nodes/0/commit/statusCheckRollup");
    let checks = head_checks(rollup);
    let repo = &data["repository"];
    let methods = [
        ("/mergeCommitAllowed", MergeMethod::Merge),
        ("/squashMergeAllowed", MergeMethod::Squash),
        ("/rebaseMergeAllowed", MergeMethod::Rebase),
    ]
    .into_iter()
    .filter(|(ptr, _)| repo.pointer(ptr).and_then(Value::as_bool) == Some(true))
    .map(|(_, m)| m)
    .collect();
    ReviewInfo {
        viewer: str_at(data, "/viewer/login").to_owned(),
        decision: review_decision(str_at(pr, "/reviewDecision")),
        reviews,
        requested,
        can_edit_reviewers: pr["viewerCanUpdate"].as_bool().unwrap_or(false),
        comments,
        ci: combined_ci(&checks),
        checks,
        merge: MergeInfo {
            // GitHub says UNKNOWN until it has tried merging.
            conflicting: match str_at(pr, "/mergeable") {
                "CONFLICTING" => Some(true),
                "MERGEABLE" => Some(false),
                _ => None,
            },
            state: merge_state(str_at(pr, "/mergeStateStatus")),
            methods,
            default_method: MergeMethod::from_github(str_at(repo, "/viewerDefaultMergeMethod")),
            delete_branch_on_merge: repo["deleteBranchOnMerge"].as_bool().unwrap_or(false),
            can_merge_as_admin: pr["viewerCanMergeAsAdmin"].as_bool().unwrap_or(false),
            // Classic branch protection reports the rule through
            // `refUpdateRule`, rulesets through `rules`. `baseRef` is null
            // when the base branch is gone.
            requires_conversation_resolution: pr
                .pointer("/baseRef/refUpdateRule/requiresConversationResolution")
                .and_then(Value::as_bool)
                == Some(true)
                || nodes(pr, "/baseRef/rules/nodes").any(|r| {
                    r.pointer("/parameters/requiredReviewThreadResolution")
                        .and_then(Value::as_bool)
                        == Some(true)
                }),
            stale_runs: stale_runs(rollup),
            queue: queue_info(pr),
            stack: stack_merge(pr),
        },
        pending_review: None,
        can_update: pr["viewerCanUpdate"].as_bool().unwrap_or(false),
    }
}

/// The PR's GitHub stack from a `PR_QUERY` response: `None` when it
/// isn't in one. `below` holds the stack's open, unmerged PRs under it,
/// bottom first.
fn stack_merge(pr: &Value) -> Option<StackMerge> {
    if pr["stack"].is_null() {
        return None;
    }
    let own = pr
        .pointer("/stackEntry/position")
        .and_then(Value::as_u64)
        .unwrap_or(u64::MAX);
    let mut below: Vec<(u64, StackMergePr)> = nodes(pr, "/stack/entries/nodes")
        .filter_map(|e| {
            let position = e["position"].as_u64()?;
            let p = &e["pullRequest"];
            if position >= own || p["state"].as_str() != Some("OPEN") {
                return None;
            }
            Some((
                position,
                StackMergePr {
                    number: p["number"].as_u64().unwrap_or_default(),
                    title: str_at(p, "/title").to_owned(),
                    head_ref: str_at(p, "/headRefName").to_owned(),
                    is_draft: p["isDraft"].as_bool().unwrap_or(false),
                    conflicting: match str_at(p, "/mergeable") {
                        "CONFLICTING" => Some(true),
                        "MERGEABLE" => Some(false),
                        _ => None,
                    },
                    state: merge_state(str_at(p, "/mergeStateStatus")),
                    // The checks its own page shows, without superseded runs.
                    ci: combined_ci(&head_checks(
                        p.pointer("/commits/nodes/0/commit/statusCheckRollup"),
                    )),
                    stale_runs: stale_runs(p.pointer("/commits/nodes/0/commit/statusCheckRollup")),
                    decision: review_decision(str_at(p, "/reviewDecision")),
                },
            ))
        })
        .collect();
    below.sort_by_key(|(position, _)| *position);
    Some(StackMerge {
        base_ref: str_at(pr, "/stack/baseRefName").to_owned(),
        below: below.into_iter().map(|(_, p)| p).collect(),
    })
}

/// The viewer's pending review in a `PR_QUERY` response: its ID and its
/// comments.
fn pending_review(pr: &Value, viewer: &str) -> (Option<String>, Vec<ReviewComment>) {
    let Some(review) = nodes(pr, "/pending/nodes").find(|r| r["viewerDidAuthor"] == true) else {
        return (None, Vec::new());
    };
    let line = |c: &Value, ptr: &str| c.pointer(ptr).and_then(Value::as_u64).map(|n| n as u32);
    let comments = nodes(review, "/comments/nodes")
        .filter_map(|c| {
            Some(ReviewComment {
                id: c["databaseId"].as_u64()?,
                in_reply_to: c.pointer("/replyTo/databaseId").and_then(Value::as_u64),
                author: viewer.to_owned(),
                body: str_at(c, "/body").to_owned(),
                path: str_at(c, "/path").to_owned(),
                original_commit: str_at(c, "/originalCommit/oid").to_owned(),
                original_line: line(c, "/originalLine"),
                original_start_line: line(c, "/originalStartLine"),
                line: line(c, "/line"),
                start_line: line(c, "/startLine"),
                start_side: None,
                // Comments don't say which side they're on, their threads
                // do; the sync fills it in from those.
                side: Side::Right,
                on_file: str_at(c, "/subjectType") == "FILE",
                created_at: str_at(c, "/createdAt").to_owned(),
                url: str_at(c, "/url").to_owned(),
                resolved: false,
                resolved_by: None,
                thread_id: None,
                can_resolve: false,
                pending: true,
                node_id: Some(str_at(c, "/id").to_owned()),
            })
        })
        .collect();
    (Some(str_at(review, "/id").to_owned()), comments)
}

/// The viewer's pending review from a `GitHub::pending_review` lookup of
/// the PR's node.
fn read_pending_review(pr: &Value) -> PendingReview {
    let review = nodes(pr, "/reviews/nodes").find(|r| r["viewerDidAuthor"] == true);
    PendingReview {
        pr_id: str_at(pr, "/id").to_owned(),
        review: review.map(|r| str_at(r, "/id").to_owned()),
        comments: review
            .and_then(|r| r.pointer("/comments/totalCount"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
    }
}

/// How many users or commits one batched GraphQL lookup asks for.
const LOOKUP_BATCH: usize = 50;

/// A user from GraphQL: `login`, `avatarUrl` and, for users (not bots),
/// `name`. `None` for an empty `login`.
fn person_at(v: &Value) -> Option<Person> {
    let login = str_at(v, "/login");
    if login.is_empty() {
        return None;
    }
    let opt = |ptr: &str| {
        Some(str_at(v, ptr))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    Some(Person {
        login: Some(login.to_owned()),
        name: opt("/name"),
        avatar_url: opt("/avatarUrl"),
    })
}

/// The `owner/name` repos a search query names: `repo:o/n` gives
/// `"o/n"`, `org:o` and `user:o` `"o/*"`, other qualifiers and terms
/// none. Parentheses around a token don't hide it.
fn search_repos(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .filter_map(|t| {
            let (qualifier, value) = t.trim_matches(['(', ')']).split_once(':')?;
            match qualifier {
                "repo" => Some(value.to_owned()),
                "org" | "user" => Some(format!("{value}/*")),
                _ => None,
            }
        })
        .collect()
}

/// The `owner/name` repo a URL's `/repos/{o}/{n}` path names, if any.
fn url_repos(url: &str) -> Vec<String> {
    let Some(path) = url.split("/repos/").nth(1) else {
        return Vec::new();
    };
    let parts: Vec<&str> = path.split(['/', '?']).take(2).collect();
    match parts.as_slice() {
        [owner, name] if !owner.is_empty() && !name.is_empty() => {
            vec![format!("{owner}/{name}")]
        }
        _ => Vec::new(),
    }
}

fn split_repo(repo: &str) -> Result<(&str, &str)> {
    repo.split_once('/')
        .ok_or_else(|| anyhow!("bad repo {repo}"))
}

#[derive(Deserialize)]
struct RestComment {
    id: u64,
    in_reply_to_id: Option<u64>,
    user: Option<Login>,
    body: String,
    path: String,
    original_commit_id: String,
    original_line: Option<u32>,
    original_start_line: Option<u32>,
    line: Option<u32>,
    start_line: Option<u32>,
    start_side: Option<String>,
    side: Option<String>,
    subject_type: Option<String>,
    created_at: String,
    html_url: String,
}

#[derive(Deserialize)]
struct Login {
    login: String,
    #[serde(default)]
    avatar_url: Option<String>,
}

#[derive(Deserialize)]
struct RestActivity {
    before: String,
    after: String,
    timestamp: String,
    activity_type: String,
    actor: Option<Login>,
}

fn str_at<'a>(v: &'a Value, ptr: &str) -> &'a str {
    v.pointer(ptr).and_then(Value::as_str).unwrap_or_default()
}

/// `query` with `rateLimit { cost }` added to the operation's top-level
/// selection set, so the response reports what it cost. All of
/// grenadine's queries start `query(...) {`, so inserting after the
/// first `{` lands in the operation, not in a fragment.
fn with_cost(query: &str) -> String {
    match query.find('{') {
        Some(i) => format!("{} rateLimit {{ cost }}\n{}", &query[..=i], &query[i + 1..]),
        None => query.to_owned(),
    }
}

/// The window a response's `x-ratelimit-*` headers report; `None`
/// without them.
fn limit_from_headers(headers: &header::HeaderMap) -> Option<LimitState> {
    fn get<T: std::str::FromStr>(headers: &header::HeaderMap, name: &str) -> Option<T> {
        headers.get(name)?.to_str().ok()?.parse().ok()
    }
    Some(LimitState {
        limit: get(headers, "x-ratelimit-limit")?,
        remaining: get(headers, "x-ratelimit-remaining")?,
        used: get(headers, "x-ratelimit-used")?,
        reset: get(headers, "x-ratelimit-reset")?,
        seen: 0,
    })
}

/// The URL of the `rel="next"` page in a `Link` header.
fn next_link(headers: &header::HeaderMap) -> Option<String> {
    let link = headers.get(header::LINK)?.to_str().ok()?;
    link.split(',').find_map(|part| {
        let (url, rel) = part.split_once(';')?;
        rel.contains("rel=\"next\"").then(|| {
            url.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned()
        })
    })
}

impl GitHub {
    /// A client for the API at `api`, normally `API`. Tests point it at a
    /// fake GitHub, or at a dead port so requests fail fast.
    pub fn new(token: &str, api: &str) -> Result<GitHub> {
        let mut headers = header::HeaderMap::new();
        let mut auth = header::HeaderValue::from_str(&format!("Bearer {token}"))?;
        auth.set_sensitive(true);
        headers.insert(header::AUTHORIZATION, auth);
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            "X-GitHub-Api-Version",
            header::HeaderValue::from_static("2022-11-28"),
        );
        let http = reqwest::Client::builder()
            .user_agent("grenadine")
            .default_headers(headers)
            .timeout(std::time::Duration::from_secs(60))
            .build()?;
        Ok(GitHub {
            http,
            api: api.to_owned(),
            usage: std::sync::Arc::new(std::sync::Mutex::new(ratelimit::Usage::default())),
        })
    }

    /// What the Debug tab shows: the known limits and the last hour's
    /// requests.
    pub fn usage(&self) -> GitHubUsage {
        self.usage
            .lock()
            .unwrap()
            .snapshot(chrono::Utc::now().timestamp())
    }

    /// The reset time when `priority`'s requests pause on any resource,
    /// else `None`.
    pub fn paused_until(&self, priority: RequestPriority) -> Option<i64> {
        self.usage
            .lock()
            .unwrap()
            .paused_until(priority, chrono::Utc::now().timestamp())
    }

    /// The reset time until which the reviews the server starts by
    /// itself wait, else `None`.
    pub fn reviews_paused_until(&self) -> Option<i64> {
        self.usage
            .lock()
            .unwrap()
            .reviews_paused_until(chrono::Utc::now().timestamp())
    }

    /// Records a counter's state as if a response had reported it.
    #[cfg(test)]
    pub fn saw_limit(&self, resource: ApiResource, state: LimitState) {
        self.usage
            .lock()
            .unwrap()
            .saw(resource, "test", Vec::new(), state);
    }

    /// Lets `kind`'s request on `resource` go under the current
    /// priority, or refuses it to keep the limit.
    fn admit(&self, kind: &'static str, resource: ApiResource) -> Result<()> {
        self.usage.lock().unwrap().admit(
            kind,
            resource,
            ratelimit::current(),
            chrono::Utc::now().timestamp(),
        )?;
        Ok(())
    }

    /// Records the response's headers on the counter they came from and
    /// returns what they reported, if anything. `repos` are the
    /// `owner/name` repos the request named.
    fn saw_headers(
        &self,
        resource: ApiResource,
        kind: &'static str,
        repos: &[String],
        headers: &header::HeaderMap,
    ) -> Option<LimitState> {
        let state = limit_from_headers(headers)?;
        let state = LimitState {
            seen: chrono::Utc::now().timestamp(),
            ..state
        };
        self.usage
            .lock()
            .unwrap()
            .saw(resource, kind, repos.to_vec(), state);
        Some(state)
    }

    /// Logs a request that was sent, `points` what it cost and `reset`
    /// which counter answered it where the response says.
    fn logged(
        &self,
        kind: &'static str,
        resource: ApiResource,
        points: Option<u32>,
        at: i64,
        reset: Option<i64>,
    ) {
        self.usage.lock().unwrap().log(ratelimit::Entry {
            at,
            kind,
            resource,
            priority: ratelimit::current(),
            points,
            deferred: false,
            reset,
        });
    }

    /// Fails with `RateLimited` when the response says the resource's
    /// limit is out: 403 or 429 with nothing left.
    fn check_exhausted(
        &self,
        resource: ApiResource,
        reported: Option<LimitState>,
        resp: reqwest::Response,
    ) -> Result<reqwest::Response> {
        let status = resp.status();
        if status != reqwest::StatusCode::FORBIDDEN
            && status != reqwest::StatusCode::TOO_MANY_REQUESTS
        {
            return Ok(resp);
        }
        let Some(state) = reported else {
            return Ok(resp);
        };
        if state.remaining != 0 {
            return Ok(resp);
        }
        Err(RateLimited {
            resource,
            until: state.reset,
        }
        .into())
    }

    /// Runs a GraphQL query, labelled `kind` in the usage log. Returns
    /// `data` and the `errors`, if any.
    async fn graphql(
        &self,
        kind: &'static str,
        repos: &[String],
        query: &str,
        variables: Value,
    ) -> Result<(Value, Vec<Value>)> {
        self.run_graphql(kind, repos, query, variables, true).await
    }

    /// Runs `query` with `rateLimit { cost }` added when `cost`, so
    /// responses report what queries spent.
    async fn run_graphql(
        &self,
        kind: &'static str,
        repos: &[String],
        query: &str,
        variables: Value,
        cost: bool,
    ) -> Result<(Value, Vec<Value>)> {
        self.admit(kind, ApiResource::GraphQl)?;
        let at = chrono::Utc::now().timestamp();
        let query = if cost {
            with_cost(query)
        } else {
            query.to_owned()
        };
        let resp = self
            .http
            .post(format!("{}/graphql", self.api))
            .json(&json!({ "query": query, "variables": variables }))
            .send()
            .await?;
        let reported = self.saw_headers(ApiResource::GraphQl, kind, repos, resp.headers());
        let reset = reported.map(|s| s.reset);
        // A refused or failed response still counts at GitHub, so it's
        // logged too.
        let resp = match self
            .check_exhausted(ApiResource::GraphQl, reported, resp)
            .and_then(|r| r.error_for_status().map_err(anyhow::Error::from))
        {
            Ok(resp) => resp,
            Err(e) => {
                self.logged(kind, ApiResource::GraphQl, None, at, reset);
                return Err(e);
            }
        };
        let resp: Value = resp.json().await?;
        let points = resp
            .pointer("/data/rateLimit/cost")
            .and_then(Value::as_u64)
            .map(|p| p as u32);
        self.logged(kind, ApiResource::GraphQl, points, at, reset);
        let errors = resp
            .get("errors")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if errors
            .iter()
            .any(|e| e["type"].as_str() == Some("RATE_LIMITED"))
        {
            let until = reset.unwrap_or(at + 3600);
            return Err(RateLimited {
                resource: ApiResource::GraphQl,
                until,
            }
            .into());
        }
        Ok((resp.get("data").cloned().unwrap_or(Value::Null), errors))
    }

    /// Runs a GraphQL mutation. Unlike a query's, any error fails it: a
    /// change must not half succeed silently.
    async fn mutate(&self, repos: &[String], query: &str, variables: Value) -> Result<Value> {
        let (data, errors) = self
            .run_graphql("mutation", repos, query, variables, false)
            .await?;
        if let Some(e) = errors.first() {
            bail!(
                "GitHub refused the change: {}",
                e["message"].as_str().unwrap_or("unknown error")
            );
        }
        Ok(data)
    }

    /// Looks up the PR's node with a query: its GraphQL `id`, which
    /// mutations on the PR itself need, and the GraphQL `fields` asked for
    /// besides, e.g. `viewerCanUpdate`, or none. Unlike `pr`, any error
    /// fails it.
    pub async fn pr_node(&self, key: &PrKey, fields: &str) -> Result<Value> {
        let (owner, name) = split_repo(&key.repo)?;
        let (data, errors) = self
            .graphql(
                "pr_node",
                std::slice::from_ref(&key.repo),
                &format!(
                    "query($owner: String!, $name: String!, $number: Int!) {{
                       repository(owner: $owner, name: $name) {{
                         pullRequest(number: $number) {{ id {fields} }}
                       }}
                     }}"
                ),
                json!({ "owner": owner, "name": name, "number": key.number }),
            )
            .await?;
        let pr = data.pointer("/repository/pullRequest").cloned();
        // GitHub reports a missing repository or PR as an error too.
        let Some(pr) = pr.filter(|pr| !str_at(pr, "/id").is_empty()) else {
            bail!("can't find {}#{} on GitHub", key.repo, key.number);
        };
        if let Some(e) = errors.first() {
            bail!(
                "can't look up {}#{} on GitHub: {}",
                key.repo,
                key.number,
                e["message"].as_str().unwrap_or("unknown error")
            );
        }
        Ok(pr)
    }

    /// The PR's GraphQL ID, which mutations on the PR itself need.
    pub async fn pr_id(&self, key: &PrKey) -> Result<String> {
        Ok(str_at(&self.pr_node(key, "").await?, "/id").to_owned())
    }

    /// The PR's GraphQL ID and the viewer's pending review on it, if any.
    pub async fn pending_review(&self, key: &PrKey) -> Result<PendingReview> {
        let pr = self
            .pr_node(
                key,
                "reviews(states: [PENDING], first: 1) {
                   nodes { id viewerDidAuthor comments { totalCount } }
                 }",
            )
            .await?;
        Ok(read_pending_review(&pr))
    }

    /// Adds `item` to the viewer's pending review on the PR, starting one
    /// if there's none. Callers hold `State::lock_review`, so that two
    /// additions don't both start a review.
    pub async fn add_to_review(&self, key: &PrKey, item: ReviewItem<'_>) -> Result<()> {
        let pending = self.pending_review(key).await?;
        if let Some(review) = &pending.review {
            return self.add_to(review, item, &key.repo).await;
        }
        let started = match item {
            // A line comment starts the review itself, so that if GitHub
            // refuses it, there's no empty review left behind.
            ReviewItem::Thread(t) if t.line.is_some() => self
                .start_review(&pending.pr_id, Some(t), &key.repo)
                .await
                .map(|_| None),
            // GitHub can't start a review with a file comment or a reply,
            // so these start an empty one, which is deleted again if the
            // comment fails.
            _ => self
                .start_review(&pending.pr_id, None, &key.repo)
                .await
                .map(Some),
        };
        match started {
            Ok(None) => Ok(()),
            Ok(Some(review)) => {
                let added = self.add_to(&review, item, &key.repo).await;
                if added.is_err()
                    && let Err(e) = self.delete_review(&review, &key.repo).await
                {
                    tracing::warn!("can't delete the review {review} again: {e:#}");
                }
                added
            }
            // Started elsewhere in the meantime, e.g. on github.com.
            Err(e) if format!("{e:#}").contains("one pending review") => {
                match self.pending_review(key).await?.review {
                    Some(review) => self.add_to(&review, item, &key.repo).await,
                    None => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }

    /// Starts a pending review on the PR `pr_id`, with `thread` as its
    /// first comment if given. Returns the review's ID.
    async fn start_review(
        &self,
        pr_id: &str,
        thread: Option<&NewThread>,
        repo: &str,
    ) -> Result<String> {
        let threads = thread.map(|t| {
            [json!({
                "path": t.path,
                "body": t.body,
                "line": t.line,
                "side": t.side.as_github(),
                "startLine": t.start_line,
                "startSide": t.start_line.map(|_| t.start_side.unwrap_or(t.side).as_github()),
            })]
        });
        let data = self
            .mutate(
                std::slice::from_ref(&repo.to_owned()),
                "mutation($pr: ID!, $threads: [DraftPullRequestReviewThread]) {
                   addPullRequestReview(input: { pullRequestId: $pr, threads: $threads }) {
                     pullRequestReview { id }
                   }
                 }",
                json!({ "pr": pr_id, "threads": threads }),
            )
            .await?;
        Some(str_at(&data, "/addPullRequestReview/pullRequestReview/id"))
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("GitHub didn't start a review"))
    }

    /// Adds `item` to the pending review `review`.
    async fn add_to(&self, review: &str, item: ReviewItem<'_>, repo: &str) -> Result<()> {
        match item {
            ReviewItem::Thread(t) => self.add_review_thread(review, t, repo).await,
            ReviewItem::Reply { thread, body } => {
                self.reply_to_thread(thread, body, Some(review)).await
            }
        }
    }

    /// Adds a reply to a review thread: to the pending review `review` if
    /// given, and otherwise posted right away.
    pub async fn reply_to_thread(
        &self,
        thread_id: &str,
        body: &str,
        review: Option<&str>,
    ) -> Result<()> {
        self.mutate(
            &[],
            "mutation($thread: ID!, $body: String!, $review: ID) {
               addPullRequestReviewThreadReply(input: {
                 pullRequestReviewThreadId: $thread, body: $body, pullRequestReviewId: $review
               }) {
                 clientMutationId
               }
             }",
            json!({ "thread": thread_id, "body": body, "review": review }),
        )
        .await?;
        Ok(())
    }

    /// Adds a thread to the pending review `review`.
    async fn add_review_thread(&self, review: &str, t: &NewThread, repo: &str) -> Result<()> {
        self.mutate(
            std::slice::from_ref(&repo.to_owned()),
            "mutation($review: ID!, $path: String!, $body: String!, $line: Int, $side: DiffSide,
                      $startLine: Int, $startSide: DiffSide,
                      $subject: PullRequestReviewThreadSubjectType) {
               addPullRequestReviewThread(input: {
                 pullRequestReviewId: $review, path: $path, body: $body, line: $line, side: $side,
                 startLine: $startLine, startSide: $startSide, subjectType: $subject
               }) {
                 clientMutationId
               }
             }",
            json!({
                "review": review,
                "path": t.path,
                "body": t.body,
                "line": t.line,
                "side": t.line.map(|_| t.side.as_github()),
                "startLine": t.start_line,
                "startSide": t.start_line.map(|_| t.start_side.unwrap_or(t.side).as_github()),
                "subject": if t.line.is_some() { "LINE" } else { "FILE" },
            }),
        )
        .await?;
        Ok(())
    }

    /// Edits a pending review comment by its GraphQL ID.
    pub async fn edit_review_comment(&self, comment: &str, body: &str) -> Result<()> {
        self.mutate(
            &[],
            "mutation($comment: ID!, $body: String!) {
               updatePullRequestReviewComment(input: { pullRequestReviewCommentId: $comment, body: $body }) {
                 clientMutationId
               }
             }",
            json!({ "comment": comment, "body": body }),
        )
        .await?;
        Ok(())
    }

    /// Deletes a pending review comment by its GraphQL ID.
    pub async fn delete_review_comment(&self, comment: &str) -> Result<()> {
        self.mutate(
            &[],
            "mutation($comment: ID!) {
               deletePullRequestReviewComment(input: { id: $comment }) { clientMutationId }
             }",
            json!({ "comment": comment }),
        )
        .await?;
        Ok(())
    }

    /// Submits the viewer's pending review, or, without one, reviews the PR
    /// with no comments.
    pub async fn submit_review(&self, pending: &PendingReview, s: &SubmitReview) -> Result<()> {
        let event = match s.event {
            ReviewEvent::Comment => "COMMENT",
            ReviewEvent::Approve => "APPROVE",
            ReviewEvent::RequestChanges => "REQUEST_CHANGES",
        };
        match &pending.review {
            Some(review) => {
                self.mutate(
                    &[],
                    "mutation($review: ID!, $event: PullRequestReviewEvent!, $body: String) {
                       submitPullRequestReview(input: { pullRequestReviewId: $review, event: $event, body: $body }) {
                         clientMutationId
                       }
                     }",
                    json!({ "review": review, "event": event, "body": s.body }),
                )
                .await?
            }
            None => {
                self.mutate(
                    &[],
                    "mutation($pr: ID!, $event: PullRequestReviewEvent!, $body: String) {
                       addPullRequestReview(input: { pullRequestId: $pr, event: $event, body: $body }) {
                         clientMutationId
                       }
                     }",
                    json!({ "pr": pending.pr_id, "event": event, "body": s.body }),
                )
                .await?
            }
        };
        Ok(())
    }

    /// Asks `users` and the teams `team_slugs` to review the PR.
    pub async fn request_reviewers(
        &self,
        key: &PrKey,
        users: &[String],
        team_slugs: &[String],
    ) -> Result<()> {
        self.reviewers_request(
            reqwest::Method::POST,
            key,
            users,
            team_slugs,
            "request_reviewers",
            "didn't request the reviewers",
        )
        .await
    }

    /// Takes back the review requests to `users` and `team_slugs`.
    pub async fn remove_review_requests(
        &self,
        key: &PrKey,
        users: &[String],
        team_slugs: &[String],
    ) -> Result<()> {
        self.reviewers_request(
            reqwest::Method::DELETE,
            key,
            users,
            team_slugs,
            "remove_review_requests",
            "didn't remove the review requests",
        )
        .await
    }

    /// The request that adds or removes the PR's review requests.
    async fn reviewers_request(
        &self,
        method: reqwest::Method,
        key: &PrKey,
        users: &[String],
        team_slugs: &[String],
        kind: &'static str,
        doing: &str,
    ) -> Result<()> {
        let url = format!(
            "{}/repos/{}/pulls/{}/requested_reviewers",
            self.api, key.repo, key.number
        );
        let req = json!({ "reviewers": users, "team_reviewers": team_slugs });
        let resp = self
            .stacks_send(kind, &key.repo, self.http.request(method, url).json(&req))
            .await?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or_default();
        if !status.is_success() {
            let reason = v["message"].as_str().unwrap_or("no reason given");
            bail!("GitHub {doing} ({status}): {reason}");
        }
        Ok(())
    }

    /// The people and teams the reviewer picker can offer on the PR:
    /// GitHub's suggested reviewers first, then the repository's
    /// assignable users and the owning organization's teams matching
    /// `query`, minus the PR's author. An organization that can't be
    /// read — the token may lack `read:org`, or the owner may not be
    /// one — only drops the teams.
    pub async fn reviewer_candidates(
        &self,
        key: &PrKey,
        query: &str,
    ) -> Result<ReviewerCandidates> {
        let (owner, name) = split_repo(&key.repo)?;
        let (data, errors) = self
            .graphql(
                "reviewer_candidates",
                std::slice::from_ref(&key.repo),
                "query($owner: String!, $name: String!, $number: Int!, $q: String!) {
                   repository(owner: $owner, name: $name) {
                     pullRequest(number: $number) {
                       author { login }
                       suggestedReviewers { reviewer { login name avatarUrl } }
                     }
                     assignableUsers(query: $q, first: 20) {
                       nodes { login name avatarUrl }
                     }
                   }
                   organization(login: $owner) {
                     teams(query: $q, first: 20) { nodes { name slug } }
                   }
                 }",
                json!({ "owner": owner, "name": name, "number": key.number, "q": query }),
            )
            .await?;
        if let Some(e) = errors
            .iter()
            .find(|e| e.pointer("/path/0").and_then(Value::as_str) != Some("organization"))
        {
            bail!(
                "can't read {}#{}'s reviewers: {}",
                key.repo,
                key.number,
                e["message"].as_str().unwrap_or("unknown error")
            );
        }
        let pr = &data["repository"]["pullRequest"];
        let author = str_at(pr, "/author/login").to_owned();
        let person = |v: &Value| person_at(v).filter(|p| p.login.as_deref() != Some(&*author));
        let suggested: Vec<Person> = nodes(pr, "/suggestedReviewers")
            .filter_map(|n| person(&n["reviewer"]))
            .collect();
        let suggested_logins: std::collections::BTreeSet<&str> = suggested
            .iter()
            .filter_map(|p| p.login.as_deref())
            .collect();
        let users = nodes(&data, "/repository/assignableUsers/nodes")
            .filter_map(person)
            .filter(|p| {
                !p.login
                    .as_deref()
                    .is_some_and(|l| suggested_logins.contains(l))
            })
            .collect();
        let teams = nodes(&data, "/organization/teams/nodes")
            .filter_map(|t| {
                let name = str_at(t, "/name");
                let slug = str_at(t, "/slug");
                (!name.is_empty() && !slug.is_empty()).then(|| TeamRef {
                    name: name.to_owned(),
                    slug: slug.to_owned(),
                })
            })
            .collect();
        Ok(ReviewerCandidates {
            suggested,
            users,
            teams,
        })
    }

    /// Starts merging the PR through GitHub's asynchronous merge API,
    /// which the open PRs below it in its GitHub stack go through with
    /// it. `action` is GitHub's `merge_action`: "direct_merge" merges, or
    /// queues, the stack atomically; "merge_queue" puts it in the base
    /// branch's merge queue. `commit` is the merge commit's title and
    /// body, which only a single-PR direct merge takes.
    pub async fn merge_async(
        &self,
        key: &PrKey,
        action: &str,
        method: Option<MergeMethod>,
        head_oid: &str,
        commit: Option<(&str, &str)>,
        bypass_rules: bool,
    ) -> Result<MergeAsync> {
        let url = format!(
            "{}/repos/{}/pulls/{}/merge-async",
            self.api, key.repo, key.number
        );
        let mut req = json!({
            "sha": head_oid,
            "merge_action": action,
            "bypass_rules": bypass_rules,
        });
        if let Some(method) = method {
            req["merge_method"] = method.as_github().to_lowercase().into();
        }
        if let Some((title, body)) = commit {
            req["commit_title"] = title.into();
            req["commit_message"] = body.into();
        }
        let resp = self
            .stacks_send(
                "merge_async",
                &key.repo,
                self.stacks_request(reqwest::Method::PUT, url).json(&req),
            )
            .await?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or_default();
        match status {
            // The request runs under `uuid`, or an earlier one for this
            // PR still does.
            reqwest::StatusCode::ACCEPTED | reqwest::StatusCode::CONFLICT => {
                let uuid = str_at(&v, "/details/uuid").to_owned();
                if uuid.is_empty() {
                    bail!("GitHub's response has no merge request ID");
                }
                Ok(MergeAsync::Pending(uuid))
            }
            reqwest::StatusCode::OK => Ok(MergeAsync::Done(merge_async_status(&v))),
            _ => {
                let reason = v["message"].as_str().unwrap_or("no reason given");
                bail!("GitHub didn't merge ({status}): {reason}");
            }
        }
    }

    /// Where the merge request `uuid` stands.
    pub async fn merge_progress(&self, key: &PrKey, uuid: &str) -> Result<MergeStatus> {
        let url = format!(
            "{}/repos/{}/pulls/{}/merge-async/{uuid}",
            self.api, key.repo, key.number
        );
        let resp = self
            .stacks_send(
                "merge_progress",
                &key.repo,
                self.stacks_request(reqwest::Method::GET, url),
            )
            .await?;
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or_default();
        if !status.is_success() {
            let reason = v["message"].as_str().unwrap_or("no reason given");
            bail!("GitHub didn't report the merge ({status}): {reason}");
        }
        Ok(merge_async_status(&v))
    }

    /// The head branches deleting the PR's after a merge takes along:
    /// its own and the open PRs' below it in its GitHub stack, bottom
    /// first, each as its branch name and its ref's GraphQL ID.
    pub async fn merge_refs(&self, key: &PrKey) -> Result<Vec<(String, String)>> {
        let pr = self
            .pr_node(
                key,
                "headRefName headRef { id }
                 stackEntry { position }
                 stack {
                   entries(first: 100) {
                     nodes {
                       position
                       pullRequest { headRefName state headRef { id } }
                     }
                   }
                 }",
            )
            .await?;
        let own = pr
            .pointer("/stackEntry/position")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        let mut refs: Vec<(u64, String, String)> = nodes(&pr, "/stack/entries/nodes")
            .filter_map(|e| {
                let position = e["position"].as_u64()?;
                let p = &e["pullRequest"];
                let id = str_at(p, "/headRef/id").to_owned();
                if position >= own || p["state"].as_str() != Some("OPEN") || id.is_empty() {
                    return None;
                }
                Some((position, str_at(p, "/headRefName").to_owned(), id))
            })
            .collect();
        refs.sort_by_key(|(position, _, _)| *position);
        let mut out = Vec::new();
        // The branch may be gone already, leaving nothing to delete.
        if !str_at(&pr, "/headRef/id").is_empty() {
            out.push((
                str_at(&pr, "/headRefName").to_owned(),
                str_at(&pr, "/headRef/id").to_owned(),
            ));
        }
        out.extend(refs.into_iter().map(|(_, name, id)| (name, id)));
        Ok(out)
    }

    /// Deletes the head branch `ref_id` names, after its PR merged.
    pub async fn delete_ref(&self, repo: &str, ref_id: &str) -> Result<()> {
        self.mutate(
            std::slice::from_ref(&repo.to_owned()),
            "mutation($ref: ID!) { deleteRef(input: { refId: $ref }) { clientMutationId } }",
            json!({ "ref": ref_id }),
        )
        .await?;
        Ok(())
    }

    /// The title and message GitHub squashes the PR with by default, when
    /// they are the PR's title and description and a merge request can
    /// replace them. It can't when open PRs below the PR in its GitHub
    /// stack merge with it.
    pub async fn squash_message(&self, key: &PrKey) -> Result<Option<(String, String)>> {
        let pr = self
            .pr_node(
                key,
                "title body
                 repository { squashMergeCommitTitle squashMergeCommitMessage }
                 stackEntry { position }
                 stack {
                   entries(first: 100) { nodes { position pullRequest { state } } }
                 }",
            )
            .await?;
        if str_at(&pr, "/repository/squashMergeCommitTitle") != "PR_TITLE"
            || str_at(&pr, "/repository/squashMergeCommitMessage") != "PR_BODY"
        {
            return Ok(None);
        }
        let own = pr.pointer("/stackEntry/position").and_then(Value::as_u64);
        let merges_others = nodes(&pr, "/stack/entries/nodes")
            .any(|e| e["position"].as_u64() < own && str_at(e, "/pullRequest/state") == "OPEN");
        if merges_others {
            return Ok(None);
        }
        Ok(Some((
            format!("{} (#{})", str_at(&pr, "/title"), key.number),
            str_at(&pr, "/body").replace("\r\n", "\n"),
        )))
    }

    /// Whether the PR is in a GitHub stack, which merging and queueing
    /// go through the merge-async API for.
    pub async fn in_stack(&self, key: &PrKey) -> Result<bool> {
        let pr = self.pr_node(key, "stackEntry { position }").await?;
        Ok(!pr["stackEntry"].is_null())
    }

    /// Adds the PR to its merge queue, ahead of the queued PRs when
    /// `e.jump`.
    pub async fn enqueue(&self, key: &PrKey, e: &Enqueue) -> Result<()> {
        self.mutate(
            std::slice::from_ref(&key.repo),
            "mutation($pr: ID!, $head: GitObjectID!, $jump: Boolean!) {
               enqueuePullRequest(input: {
                 pullRequestId: $pr, expectedHeadOid: $head, jump: $jump
               }) {
                 clientMutationId
               }
             }",
            json!({
                "pr": self.pr_id(key).await?,
                "head": e.head_oid,
                "jump": e.jump,
            }),
        )
        .await?;
        Ok(())
    }

    /// Takes the PR out of its merge queue.
    pub async fn dequeue(&self, key: &PrKey) -> Result<()> {
        self.mutate(
            std::slice::from_ref(&key.repo),
            "mutation($pr: ID!) {
               dequeuePullRequest(input: { id: $pr }) { clientMutationId }
             }",
            json!({ "pr": self.pr_id(key).await? }),
        )
        .await?;
        Ok(())
    }

    /// Re-runs the failed and cancelled jobs of the GitHub Actions
    /// workflow run `run` of `repo`, which replaces their checks on the
    /// commit. The jobs that passed keep their runs.
    pub async fn rerun_workflow(&self, repo: &str, run: u64) -> Result<()> {
        let url = format!(
            "{}/repos/{repo}/actions/runs/{run}/rerun-failed-jobs",
            self.api
        );
        let resp = self
            .stacks_send("rerun_workflow", repo, self.http.post(url))
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let v: Value = resp.json().await.unwrap_or_default();
            let reason = v["message"].as_str().unwrap_or("no reason given");
            bail!("GitHub didn't re-run the checks ({status}): {reason}");
        }
        Ok(())
    }

    /// Makes the PR join its merge queue once its requirements are met.
    /// The queue's configuration picks the method and the commit message,
    /// so neither is sent.
    pub async fn enable_auto_merge(&self, key: &PrKey, m: &AutoMerge) -> Result<()> {
        self.mutate(
            std::slice::from_ref(&key.repo),
            "mutation($pr: ID!, $head: GitObjectID!) {
               enablePullRequestAutoMerge(input: {
                 pullRequestId: $pr, expectedHeadOid: $head
               }) {
                 clientMutationId
               }
             }",
            json!({
                "pr": self.pr_id(key).await?,
                "head": m.head_oid,
            }),
        )
        .await?;
        Ok(())
    }

    /// Stops the PR joining its merge queue when ready.
    pub async fn disable_auto_merge(&self, key: &PrKey) -> Result<()> {
        self.mutate(
            std::slice::from_ref(&key.repo),
            "mutation($pr: ID!) {
               disablePullRequestAutoMerge(input: { pullRequestId: $pr }) {
                 clientMutationId
               }
             }",
            json!({ "pr": self.pr_id(key).await? }),
        )
        .await?;
        Ok(())
    }

    /// Retargets the PR at the base branch `base`.
    pub async fn set_pr_base(&self, key: &PrKey, base: &str) -> Result<()> {
        self.mutate(
            std::slice::from_ref(&key.repo),
            "mutation($pr: ID!, $base: String!) {
               updatePullRequest(input: { pullRequestId: $pr, baseRefName: $base }) {
                 clientMutationId
               }
             }",
            json!({ "pr": self.pr_id(key).await?, "base": base }),
        )
        .await?;
        Ok(())
    }

    /// Sets the PR's title or body. A `None` field is left out of the
    /// mutation's input so it's left alone rather than cleared.
    pub async fn update_pr_text(
        &self,
        key: &PrKey,
        title: Option<&str>,
        body: Option<&str>,
    ) -> Result<()> {
        let mut input = json!({ "pullRequestId": self.pr_id(key).await? });
        if let Some(title) = title {
            input["title"] = title.into();
        }
        if let Some(body) = body {
            input["body"] = body.into();
        }
        self.mutate(
            std::slice::from_ref(&key.repo),
            "mutation($input: UpdatePullRequestInput!) {
               updatePullRequest(input: $input) { clientMutationId }
             }",
            json!({ "input": input }),
        )
        .await?;
        Ok(())
    }

    /// Closes the PR without merging it.
    pub async fn close_pr(&self, key: &PrKey) -> Result<()> {
        self.mutate(
            std::slice::from_ref(&key.repo),
            "mutation($pr: ID!) {
               closePullRequest(input: { pullRequestId: $pr }) { clientMutationId }
             }",
            json!({ "pr": self.pr_id(key).await? }),
        )
        .await?;
        Ok(())
    }

    /// Discards the viewer's pending review and its comments.
    pub async fn discard_review(&self, key: &PrKey) -> Result<()> {
        match self.pending_review(key).await?.review {
            Some(review) => self.delete_review(&review, &key.repo).await,
            None => Ok(()),
        }
    }

    /// Deletes the pending review `review` and its comments.
    async fn delete_review(&self, review: &str, repo: &str) -> Result<()> {
        self.mutate(
            std::slice::from_ref(&repo.to_owned()),
            "mutation($review: ID!) {
               deletePullRequestReview(input: { pullRequestReviewId: $review }) { clientMutationId }
             }",
            json!({ "review": review }),
        )
        .await?;
        Ok(())
    }

    /// Resolves a review thread, or unresolves it.
    pub async fn set_thread_resolved(&self, thread_id: &str, resolved: bool) -> Result<()> {
        let field = if resolved {
            "resolveReviewThread"
        } else {
            "unresolveReviewThread"
        };
        self.mutate(
            &[],
            &format!(
                "mutation($thread: ID!) {{ {field}(input: {{ threadId: $thread }}) {{ clientMutationId }} }}"
            ),
            json!({ "thread": thread_id }),
        )
        .await?;
        Ok(())
    }

    /// Comments on a PR (or an issue) by its GraphQL ID.
    pub async fn add_comment(&self, subject_id: &str, body: &str) -> Result<()> {
        self.mutate(
            &[],
            "mutation($subject: ID!, $body: String!) {
               addComment(input: { subjectId: $subject, body: $body }) { clientMutationId }
             }",
            json!({ "subject": subject_id, "body": body }),
        )
        .await?;
        Ok(())
    }

    /// Runs several searches in one GraphQL request; each entry is a
    /// query, the cursor to continue it from if any, and whether the
    /// fact fields the local filters evaluate should be selected (they
    /// cost a lot, so searches that don't need them skip them). Returns
    /// the token owner's login plus, per search, either a page of PRs in
    /// GitHub's order or that search's error. `ISSUE_ADVANCED` is what
    /// makes AND, OR and parentheses work; plain `ISSUE` finds nothing
    /// for a query with parentheses.
    pub async fn search(
        &self,
        queries: &[(String, Option<String>, bool)],
    ) -> Result<(String, Vec<std::result::Result<SearchPage, String>>)> {
        if queries.is_empty() {
            return Ok((String::new(), Vec::new()));
        }
        let mut gql = String::from("query(");
        gql += &(0..queries.len())
            .map(|i| format!("$q{i}: String!, $a{i}: String"))
            .collect::<Vec<_>>()
            .join(", ");
        gql += ") {\n  viewer { login }\n";
        let mut vars = serde_json::Map::new();
        for (i, (q, after, with_facts)) in queries.iter().enumerate() {
            let (facts, archived) = match *with_facts {
                true => (SEARCH_FACT_FIELDS, " isArchived"),
                false => ("", ""),
            };
            gql += &format!(
                "s{i}: search(type: ISSUE_ADVANCED, query: $q{i}, first: {SEARCH_LIMIT}, after: $a{i}) {{
                   issueCount pageInfo {{ hasNextPage endCursor }}
                   nodes {{ ... on PullRequest {{ number title author {{ login }} state isDraft url updatedAt headRefOid repository {{ nameWithOwner{archived} }} {SEARCH_STATUS_FIELDS} {facts} }} }}
                 }}\n"
            );
            vars.insert(format!("q{i}"), json!(q));
            vars.insert(format!("a{i}"), json!(after));
        }
        gql += "}";
        let mut repos: Vec<String> = queries
            .iter()
            .flat_map(|(q, _, _)| search_repos(q))
            .collect();
        repos.sort();
        repos.dedup();
        let (data, errors) = self
            .graphql("search", &repos, &gql, Value::Object(vars))
            .await?;
        let viewer = str_at(&data, "/viewer/login").to_owned();
        let mut error_for: BTreeMap<String, String> = BTreeMap::new();
        for e in &errors {
            let alias = e
                .pointer("/path/0")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let msg = e
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            error_for
                .entry(alias.to_owned())
                .or_insert_with(|| msg.to_owned());
        }
        let pages = (0..queries.len())
            .map(|i| {
                let alias = format!("s{i}");
                let Some(found) = data
                    .pointer(&format!("/{alias}/nodes"))
                    .and_then(Value::as_array)
                else {
                    return Err(error_for
                        .get(&alias)
                        .or_else(|| error_for.get(""))
                        .cloned()
                        .unwrap_or_else(|| "search failed".to_owned()));
                };
                Ok(SearchPage {
                    issue_count: data
                        .pointer(&format!("/{alias}/issueCount"))
                        .and_then(Value::as_u64)
                        .unwrap_or_default(),
                    has_next_page: data
                        .pointer(&format!("/{alias}/pageInfo/hasNextPage"))
                        .and_then(Value::as_bool)
                        .unwrap_or_default(),
                    end_cursor: Some(str_at(&data, &format!("/{alias}/pageInfo/endCursor")))
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned),
                    hits: found
                        .iter()
                        .filter(|n| n.get("number").is_some())
                        .map(hit_from_node)
                        .collect(),
                })
            })
            .collect();
        Ok((viewer, pages))
    }

    /// The open and merged PRs of `repo` whose head (or base) branch is
    /// each of `refs`, all in one GraphQL request.
    pub async fn prs_by_ref(
        &self,
        repo: &str,
        field: RefField,
        refs: &[String],
    ) -> Result<Vec<Vec<RefPr>>> {
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        let (owner, name) = repo
            .split_once('/')
            .ok_or_else(|| anyhow!("bad repo {repo}"))?;
        let arg = match field {
            RefField::Head => "headRefName",
            RefField::Base => "baseRefName",
        };
        let mut gql = String::from("query($owner: String!, $name: String!");
        for i in 0..refs.len() {
            gql += &format!(", $r{i}: String!");
        }
        gql += ") {\n  repository(owner: $owner, name: $name) {\n";
        let mut vars = serde_json::Map::new();
        vars.insert("owner".into(), json!(owner));
        vars.insert("name".into(), json!(name));
        for (i, r) in refs.iter().enumerate() {
            gql += &format!(
                "    p{i}: pullRequests({arg}: $r{i}, states: [OPEN, MERGED], first: 100) {{
                       nodes {{ number title state isDraft isInMergeQueue url updatedAt mergedAt headRefOid
                                headRefName baseRefName isCrossRepository }}
                     }}\n"
            );
            vars.insert(format!("r{i}"), json!(r));
        }
        gql += "  }\n}";
        let (data, errors) = self
            .graphql(
                "prs_by_ref",
                std::slice::from_ref(&repo.to_owned()),
                &gql,
                Value::Object(vars),
            )
            .await?;
        (0..refs.len())
            .map(|i| {
                let nodes = data
                    .pointer(&format!("/repository/p{i}/nodes"))
                    .and_then(Value::as_array)
                    .ok_or_else(|| {
                        anyhow!(
                            "can't look up PRs by branch in {repo}: {}",
                            errors
                                .first()
                                .and_then(|e| e["message"].as_str())
                                .unwrap_or("no data")
                        )
                    })?;
                Ok(nodes
                    .iter()
                    .filter(|n| n.get("number").is_some())
                    .map(|n| RefPr {
                        pr: StackPr {
                            number: n["number"].as_u64().unwrap_or_default(),
                            title: str_at(n, "/title").to_owned(),
                            state: str_at(n, "/state").to_owned(),
                            is_draft: n["isDraft"].as_bool().unwrap_or_default(),
                            queued: n["isInMergeQueue"].as_bool().unwrap_or_default(),
                            url: str_at(n, "/url").to_owned(),
                            updated_at: str_at(n, "/updatedAt").to_owned(),
                            head_oid: str_at(n, "/headRefOid").to_owned(),
                            parent: None,
                        },
                        base_ref: str_at(n, "/baseRefName").to_owned(),
                        head_ref: str_at(n, "/headRefName").to_owned(),
                        cross_repo: n["isCrossRepository"].as_bool().unwrap_or_default(),
                        merged_at: Some(str_at(n, "/mergedAt"))
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned),
                    })
                    .collect())
            })
            .collect()
    }

    pub async fn pr(&self, key: &PrKey) -> Result<PrData> {
        let (owner, name) = split_repo(&key.repo)?;
        let (data, errors) = self
            .graphql(
                "pr",
                std::slice::from_ref(&key.repo),
                &format!("{PR_QUERY}{CHECKS_FRAGMENT}"),
                json!({ "owner": owner, "name": name, "number": key.number }),
            )
            .await?;
        let pr = data
            .pointer("/repository/pullRequest")
            .filter(|v| !v.is_null())
            .ok_or_else(|| {
                anyhow!(
                    "can't read {}#{}: {}",
                    key.repo,
                    key.number,
                    errors
                        .first()
                        .and_then(|e| e["message"].as_str())
                        .unwrap_or("not found")
                )
            })?;

        for e in &errors {
            tracing::warn!("{}#{}: GitHub reported {e}", key.repo, key.number);
        }
        let review_error = review_error(&errors);

        let mut force_pushes = Vec::new();
        for n in nodes(pr, "/timelineItems/nodes") {
            let after = str_at(n, "/afterCommit/oid");
            if after.is_empty() {
                continue;
            }
            force_pushes.push(ForcePush {
                timestamp: unix(str_at(n, "/createdAt"))?,
                before: Some(str_at(n, "/beforeCommit/oid"))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                after: after.to_owned(),
                actor: n.get("actor").and_then(person_at),
            });
        }
        let commits = nodes(pr, "/commits/nodes")
            .map(|n| {
                let first_suite = nodes(n, "/commit/checkSuites/nodes")
                    .filter_map(|s| unix(str_at(s, "/createdAt")).ok())
                    .min();
                (str_at(n, "/commit/oid").to_owned(), first_suite)
            })
            .collect();

        let (review, pending) = match review_error {
            Some(_) => (None, Vec::new()),
            None => {
                let review = review_info(&data, pr);
                let (pending_review, pending) = pending_review(pr, &review.viewer);
                (
                    Some(ReviewInfo {
                        pending_review,
                        ..review
                    }),
                    pending,
                )
            }
        };
        Ok(PrData {
            title: str_at(pr, "/title").to_owned(),
            body: str_at(pr, "/body").to_owned(),
            author: author_login(pr).to_owned(),
            state: str_at(pr, "/state").to_owned(),
            is_draft: pr["isDraft"].as_bool().unwrap_or(false),
            queued: pr["isInMergeQueue"].as_bool().unwrap_or(false),
            url: str_at(pr, "/url").to_owned(),
            created_at: str_at(pr, "/createdAt").to_owned(),
            updated_at: str_at(pr, "/updatedAt").to_owned(),
            base_ref: str_at(pr, "/baseRefName").to_owned(),
            base_oid: str_at(pr, "/baseRefOid").to_owned(),
            // Its own alias, so that an error in the base's rules, which
            // nulls `baseRef`, doesn't look like a deleted branch.
            base_deleted: pr["baseBranch"].is_null(),
            head_ref: str_at(pr, "/headRefName").to_owned(),
            head_oid: str_at(pr, "/headRefOid").to_owned(),
            head_repo: Some(str_at(pr, "/headRepository/nameWithOwner"))
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            force_pushes,
            commits,
            ci: ci_status(str_at(pr, "/head/nodes/0/commit/statusCheckRollup/state")),
            review,
            review_error,
            pending,
        })
    }

    /// Opens a pull request from `head` into `base`, both branches of
    /// `repo`. Returns its number and URL.
    pub async fn create_pr(
        &self,
        repo: &str,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<(u64, String)> {
        self.admit("create_pr", ApiResource::Rest)?;
        let at = chrono::Utc::now().timestamp();
        let url = format!("{}/repos/{repo}/pulls", self.api);
        let resp = self
            .http
            .post(url.clone())
            .json(&json!({ "head": head, "base": base, "title": title, "body": body }))
            .send()
            .await?;
        let reported = self.saw_headers(
            ApiResource::Rest,
            "create_pr",
            &url_repos(&url),
            resp.headers(),
        );
        let reset = reported.map(|s| s.reset);
        let resp = match self.check_exhausted(ApiResource::Rest, reported, resp) {
            Ok(resp) => resp,
            Err(e) => {
                self.logged("create_pr", ApiResource::Rest, None, at, reset);
                return Err(e);
            }
        };
        self.logged("create_pr", ApiResource::Rest, None, at, reset);
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or_default();
        if !status.is_success() {
            let reason = v["errors"][0]["message"]
                .as_str()
                .or(v["message"].as_str())
                .unwrap_or("no reason given");
            bail!("GitHub didn't open the PR ({status}): {reason}");
        }
        let number = v["number"]
            .as_u64()
            .ok_or_else(|| anyhow!("GitHub's response has no PR number"))?;
        Ok((number, str_at(&v, "/html_url").to_owned()))
    }

    /// A request to the endpoints on the 2026-03-10 API version, which
    /// the client otherwise predates.
    fn stacks_request(&self, method: reqwest::Method, url: String) -> reqwest::RequestBuilder {
        self.http
            .request(method, url)
            .header("X-GitHub-Api-Version", "2026-03-10")
    }

    /// Sends `req` to one of those endpoints, counted as REST like
    /// `get_all`.
    async fn stacks_send(
        &self,
        kind: &'static str,
        repo: &str,
        req: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        self.admit(kind, ApiResource::Rest)?;
        let at = chrono::Utc::now().timestamp();
        let resp = req.send().await?;
        let reported = self.saw_headers(
            ApiResource::Rest,
            kind,
            std::slice::from_ref(&repo.to_owned()),
            resp.headers(),
        );
        let reset = reported.map(|s| s.reset);
        let resp = match self.check_exhausted(ApiResource::Rest, reported, resp) {
            Ok(resp) => resp,
            Err(e) => {
                self.logged(kind, ApiResource::Rest, None, at, reset);
                return Err(e);
            }
        };
        self.logged(kind, ApiResource::Rest, None, at, reset);
        Ok(resp)
    }

    /// The stacks `pr` is in: `Off` when the repository has stacked PRs
    /// turned off, `None` when it has none, else `Found` of each stack's
    /// number and its open, unmerged PRs, bottom first.
    pub async fn stack_of(&self, repo: &str, pr: u64) -> Result<StackLookup> {
        let url = format!("{}/repos/{repo}/stacks?pull_request={pr}", self.api);
        let resp = self
            .stacks_send(
                "stack_of",
                repo,
                self.stacks_request(reqwest::Method::GET, url),
            )
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(StackLookup::Off);
        }
        let v: Value = resp.error_for_status()?.json().await.unwrap_or_default();
        let mut out = Vec::new();
        for stack in v.as_array().into_iter().flatten() {
            let open = stack["pull_requests"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|pr| pr["state"].as_str() == Some("open") && pr["merged_at"].is_null())
                .filter_map(|pr| pr["number"].as_u64())
                .collect();
            out.push(GhStack {
                number: stack["number"].as_u64().unwrap_or_default(),
                open,
            });
        }
        match out.is_empty() {
            true => Ok(StackLookup::None),
            false => Ok(StackLookup::Found(out.swap_remove(0))),
        }
    }

    /// Reads a stacks API response's error message or its stack number.
    async fn stack_result(&self, resp: reqwest::Response, doing: &str) -> Result<Option<u64>> {
        let status = resp.status();
        let v: Value = resp.json().await.unwrap_or_default();
        if !status.is_success() {
            let reason = v["message"].as_str().unwrap_or("no reason given");
            bail!("GitHub {doing} ({status}): {reason}");
        }
        Ok(v["number"].as_u64())
    }

    /// Creates a stack of `prs`, bottom first, and returns its number.
    pub async fn create_stack(&self, repo: &str, prs: &[u64]) -> Result<u64> {
        let url = format!("{}/repos/{repo}/stacks", self.api);
        let resp = self
            .stacks_send(
                "create_stack",
                repo,
                self.stacks_request(reqwest::Method::POST, url)
                    .json(&json!({ "pull_requests": prs })),
            )
            .await?;
        self.stack_result(resp, "didn't create the stack")
            .await?
            .ok_or_else(|| anyhow!("GitHub's response has no stack number"))
    }

    /// Appends `prs` on top of `stack`.
    pub async fn add_to_stack(&self, repo: &str, stack: u64, prs: &[u64]) -> Result<()> {
        let url = format!("{}/repos/{repo}/stacks/{stack}/add", self.api);
        let resp = self
            .stacks_send(
                "add_to_stack",
                repo,
                self.stacks_request(reqwest::Method::POST, url)
                    .json(&json!({ "pull_requests": prs })),
            )
            .await?;
        self.stack_result(resp, "didn't extend the stack").await?;
        Ok(())
    }

    /// Removes all of the stack's unmerged PRs; the stack may or may not
    /// be dissolved by it.
    pub async fn unstack(&self, repo: &str, stack: u64) -> Result<()> {
        let url = format!("{}/repos/{repo}/stacks/{stack}/unstack", self.api);
        let resp = self
            .stacks_send(
                "unstack",
                repo,
                self.stacks_request(reqwest::Method::POST, url),
            )
            .await?;
        self.stack_result(resp, "didn't unstack").await?;
        Ok(())
    }

    /// GETs every page of a REST list, labelled `kind` in the usage log.
    async fn get_all<T: serde::de::DeserializeOwned>(
        &self,
        kind: &'static str,
        url: String,
    ) -> Result<Vec<T>> {
        let mut out = Vec::new();
        let mut next = Some(url);
        while let Some(url) = next.take() {
            self.admit(kind, ApiResource::Rest)?;
            let at = chrono::Utc::now().timestamp();
            let resp = self.http.get(&url).send().await?;
            let reported =
                self.saw_headers(ApiResource::Rest, kind, &url_repos(&url), resp.headers());
            let reset = reported.map(|s| s.reset);
            let resp = match self
                .check_exhausted(ApiResource::Rest, reported, resp)
                .and_then(|r| r.error_for_status().map_err(anyhow::Error::from))
            {
                Ok(resp) => resp,
                Err(e) => {
                    self.logged(kind, ApiResource::Rest, None, at, reset);
                    return Err(e);
                }
            };
            next = next_link(resp.headers());
            out.extend(resp.json::<Vec<T>>().await?);
            self.logged(kind, ApiResource::Rest, None, at, reset);
        }
        Ok(out)
    }

    /// The activity log of a branch, oldest first. Empty when GitHub has no
    /// log for it, e.g. because the repository is gone.
    pub async fn activity(&self, repo: &str, branch: &str) -> Result<Vec<Activity>> {
        let url = format!(
            "{}/repos/{repo}/activity?ref=refs/heads/{branch}&direction=asc&per_page=100",
            self.api
        );
        let raw: Vec<RestActivity> = match self.get_all("activity", url).await {
            Ok(raw) => raw,
            Err(e)
                if e.downcast_ref::<reqwest::Error>()
                    .and_then(reqwest::Error::status)
                    == Some(reqwest::StatusCode::NOT_FOUND) =>
            {
                return Ok(Vec::new());
            }
            Err(e) => return Err(e),
        };
        let mut out = raw
            .into_iter()
            .map(|a| {
                Ok(Activity {
                    timestamp: unix(&a.timestamp)?,
                    kind: match a.activity_type.as_str() {
                        "push" => ActivityKind::Push,
                        "force_push" => ActivityKind::ForcePush,
                        "branch_creation" => ActivityKind::BranchCreation,
                        "branch_deletion" => ActivityKind::BranchDeletion,
                        _ => ActivityKind::Other,
                    },
                    before: a.before,
                    after: a.after,
                    actor: a.actor.map(|u| Person {
                        login: Some(u.login),
                        name: None,
                        avatar_url: u.avatar_url,
                    }),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        // `direction=asc` should already give this order; don't rely on it.
        out.sort_by_key(|a| a.timestamp);
        Ok(out)
    }

    pub async fn review_comments(&self, key: &PrKey) -> Result<Vec<ReviewComment>> {
        let url = format!(
            "{}/repos/{}/pulls/{}/comments?per_page=100",
            self.api, key.repo, key.number
        );
        let raw: Vec<RestComment> = self.get_all("review_comments", url).await?;
        Ok(raw
            .into_iter()
            .map(|c| ReviewComment {
                id: c.id,
                in_reply_to: c.in_reply_to_id,
                author: c
                    .user
                    .map(|u| u.login)
                    .unwrap_or_else(|| "ghost".to_owned()),
                body: c.body,
                path: c.path,
                original_commit: c.original_commit_id,
                original_line: c.original_line,
                original_start_line: c.original_start_line,
                line: c.line,
                start_line: c.start_line,
                start_side: c.start_side.map(|s| Side::from_github(&s)),
                side: Side::from_github(c.side.as_deref().unwrap_or_default()),
                on_file: c.subject_type.as_deref() == Some("file"),
                created_at: c.created_at,
                url: c.html_url,
                resolved: false,
                resolved_by: None,
                thread_id: None,
                can_resolve: false,
                pending: false,
                node_id: None,
            })
            .collect())
    }

    /// The PR's review threads, keyed by the ID of each one's first comment.
    pub async fn review_threads(&self, key: &PrKey) -> Result<BTreeMap<u64, ThreadState>> {
        let (owner, name) = split_repo(&key.repo)?;
        let mut out = BTreeMap::new();
        let mut after: Option<String> = None;
        loop {
            let (data, errors) = self
                .graphql(
                    "review_threads",
                    std::slice::from_ref(&key.repo),
                    THREADS_QUERY,
                    json!({ "owner": owner, "name": name, "number": key.number, "after": after }),
                )
                .await?;
            let threads = data
                .pointer("/repository/pullRequest/reviewThreads")
                .filter(|v| !v.is_null())
                .ok_or_else(|| {
                    anyhow!(
                        "can't read the review threads of {}#{}: {}",
                        key.repo,
                        key.number,
                        errors
                            .first()
                            .and_then(|e| e["message"].as_str())
                            .unwrap_or("not found")
                    )
                })?;
            out.extend(nodes(threads, "/nodes").filter_map(|t| {
                let id = t.pointer("/comments/nodes/0/databaseId")?.as_u64()?;
                let resolved = t["isResolved"].as_bool() == Some(true);
                let can = if resolved {
                    "viewerCanUnresolve"
                } else {
                    "viewerCanResolve"
                };
                Some((
                    id,
                    ThreadState {
                        id: str_at(t, "/id").to_owned(),
                        resolved,
                        resolved_by: resolved.then(|| person_at(&t["resolvedBy"])).flatten(),
                        can_resolve: t[can].as_bool() == Some(true),
                        side: Side::from_github(str_at(t, "/diffSide")),
                        start_side: t["startDiffSide"].as_str().map(Side::from_github),
                    },
                ))
            }));
            if threads
                .pointer("/pageInfo/hasNextPage")
                .and_then(Value::as_bool)
                != Some(true)
            {
                return Ok(out);
            }
            after = Some(str_at(threads, "/pageInfo/endCursor").to_owned());
        }
    }

    /// Looks up users by login. Logins GitHub doesn't know as a user, e.g.
    /// bots, are missing from the result.
    pub async fn users(&self, logins: &[String]) -> Result<BTreeMap<String, Person>> {
        let mut out = BTreeMap::new();
        for chunk in logins.chunks(LOOKUP_BATCH) {
            let params = (0..chunk.len())
                .map(|i| format!("$l{i}: String!"))
                .collect::<Vec<_>>()
                .join(", ");
            let fields: String = (0..chunk.len())
                .map(|i| format!("u{i}: user(login: $l{i}) {{ login name avatarUrl }}\n"))
                .collect();
            let vars: serde_json::Map<String, Value> = chunk
                .iter()
                .enumerate()
                .map(|(i, l)| (format!("l{i}"), json!(l)))
                .collect();
            // A login that isn't a user is an error for its alias only.
            let (data, _) = self
                .graphql(
                    "users",
                    &[],
                    &format!("query({params}) {{\n{fields}}}"),
                    Value::Object(vars),
                )
                .await?;
            for (i, login) in chunk.iter().enumerate() {
                if let Some(p) = data.get(format!("u{i}")).and_then(person_at) {
                    out.insert(login.clone(), p);
                }
            }
        }
        Ok(out)
    }

    /// The login of the user the token belongs to.
    pub async fn viewer_login(&self) -> Result<String> {
        let (data, _) = self
            .graphql("viewer", &[], "query { viewer { login } }", json!({}))
            .await?;
        match data["viewer"]["login"].as_str() {
            Some(login) if !login.is_empty() => Ok(login.to_owned()),
            _ => bail!("GitHub didn't say who the viewer is"),
        }
    }

    /// The states of PRs and whether they conflict with their bases. PRs
    /// GitHub can't find, e.g. in a repository the token can't see, are
    /// missing from the result.
    pub async fn pr_statuses(&self, keys: &[PrKey]) -> Result<BTreeMap<PrKey, PrStatus>> {
        let mut out = BTreeMap::new();
        for chunk in keys.chunks(LOOKUP_BATCH) {
            let params = (0..chunk.len())
                .map(|i| format!("$o{i}: String!, $n{i}: String!, $x{i}: Int!"))
                .collect::<Vec<_>>()
                .join(", ");
            let fields: String = (0..chunk.len())
                .map(|i| {
                    format!(
                        "p{i}: repository(owner: $o{i}, name: $n{i}) {{ pullRequest(number: $x{i}) {{ state isInMergeQueue mergeable title baseRefName headRefOid commits(last: 1) {{ nodes {{ commit {{ statusCheckRollup {{ ...Checks }} }} }} }} }} }}\n"
                    )
                })
                .collect();
            let mut vars = serde_json::Map::new();
            for (i, key) in chunk.iter().enumerate() {
                let (owner, name) = split_repo(&key.repo)?;
                vars.insert(format!("o{i}"), json!(owner));
                vars.insert(format!("n{i}"), json!(name));
                vars.insert(format!("x{i}"), json!(key.number));
            }
            // A PR that can't be found is an error for its alias only.
            let mut repos: Vec<String> = chunk.iter().map(|k| k.repo.clone()).collect();
            repos.sort();
            repos.dedup();
            let (data, _) = self
                .graphql(
                    "pr_statuses",
                    &repos,
                    &format!("query({params}) {{\n{fields}}}{CHECKS_FRAGMENT}"),
                    Value::Object(vars),
                )
                .await?;
            for (i, key) in chunk.iter().enumerate() {
                if let Some(status) = data
                    .pointer(&format!("/p{i}/pullRequest"))
                    .and_then(pr_status)
                {
                    out.insert(key.clone(), status);
                }
            }
        }
        Ok(out)
    }

    /// The authors of commits by SHA. A commit whose author isn't linked to
    /// a GitHub user gets the name from the commit and no login. Commits
    /// GitHub doesn't have are missing from the result.
    pub async fn commit_authors(
        &self,
        repo: &str,
        shas: &[String],
    ) -> Result<BTreeMap<String, Person>> {
        let (owner, name) = split_repo(repo)?;
        let mut out = BTreeMap::new();
        for chunk in shas.chunks(LOOKUP_BATCH) {
            let mut params = vec!["$owner: String!".to_owned(), "$name: String!".to_owned()];
            params.extend((0..chunk.len()).map(|i| format!("$o{i}: GitObjectID!")));
            let fields: String = (0..chunk.len())
                .map(|i| {
                    format!(
                        "c{i}: object(oid: $o{i}) {{ ... on Commit {{ author {{ name user {{ login name avatarUrl }} }} }} }}\n"
                    )
                })
                .collect();
            let mut vars = serde_json::Map::new();
            vars.insert("owner".into(), json!(owner));
            vars.insert("name".into(), json!(name));
            for (i, sha) in chunk.iter().enumerate() {
                vars.insert(format!("o{i}"), json!(sha));
            }
            let (data, _) = self
                .graphql(
                    "commit_authors",
                    std::slice::from_ref(&repo.to_owned()),
                    &format!(
                        "query({}) {{\nrepository(owner: $owner, name: $name) {{\n{fields}}}\n}}",
                        params.join(", ")
                    ),
                    Value::Object(vars),
                )
                .await?;
            for (i, sha) in chunk.iter().enumerate() {
                let Some(author) = data
                    .pointer(&format!("/repository/c{i}/author"))
                    .filter(|v| !v.is_null())
                else {
                    continue;
                };
                let person = author.get("user").and_then(person_at).or_else(|| {
                    Some(str_at(author, "/name"))
                        .filter(|s| !s.is_empty())
                        .map(|n| Person {
                            login: None,
                            name: Some(n.to_owned()),
                            avatar_url: None,
                        })
                });
                if let Some(p) = person {
                    out.insert(sha.clone(), p);
                }
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_are_scoped_to_the_repos() {
        assert_eq!(
            search_query(" is:open author:@me ", &["a/b".into(), "c/d".into()]),
            "is:pr (is:open author:@me) (repo:a/b OR repo:c/d)"
        );
        // An OR in the filter stays inside its parentheses; `sort:`
        // tokens move to the end, in order.
        assert_eq!(
            search_query(
                "author:@me (x:y OR z:w) sort:updated-desc sort:comments",
                &["a/b".into(), "c/d".into()]
            ),
            "is:pr (author:@me (x:y OR z:w)) (repo:a/b OR repo:c/d) sort:updated-desc sort:comments"
        );
        assert_eq!(
            search_query("is:open", &["a/b".into()]),
            "is:pr (is:open) (repo:a/b)"
        );
        assert_eq!(search_query("is:open", &[]), "is:pr (is:open)");
        assert_eq!(search_query(" ", &["a/b".into()]), "is:pr (repo:a/b)");
        assert_eq!(search_query("", &[]), "is:pr");
    }

    #[test]
    fn with_cost_joins_the_operation() {
        let q = "query($x: Int!) { viewer { login } }";
        assert_eq!(
            with_cost(q),
            "query($x: Int!) { rateLimit { cost }\n viewer { login } }"
        );
        // The PR query trails a fragment; the cost must land in the
        // operation's selection set, not the fragment's.
        let q = with_cost(&format!("{PR_QUERY}{CHECKS_FRAGMENT}"));
        assert!(q.find("rateLimit { cost }").unwrap() < q.find("fragment Checks").unwrap());
    }

    #[test]
    fn search_repos_finds_the_named_repos() {
        assert_eq!(
            search_repos("is:pr repo:a/b (repo:c/d OR repo:e/f) author:@me"),
            ["a/b", "c/d", "e/f"]
        );
        assert_eq!(
            search_repos("org:my-org user:someone sort:updated-desc"),
            ["my-org/*", "someone/*"]
        );
        assert_eq!(search_repos("is:open author:@me"), Vec::<String>::new());
    }

    #[test]
    fn url_repos_finds_the_named_repo() {
        assert_eq!(
            url_repos("https://api.github.com/repos/o/n/pulls/3/comments?per_page=100"),
            ["o/n"]
        );
        assert_eq!(url_repos("https://api.github.com/repos/o/n"), ["o/n"]);
        assert_eq!(
            url_repos("https://api.github.com/user/issues?per_page=100"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn rate_limit_headers_make_a_state() {
        let mut h = header::HeaderMap::new();
        for (name, value) in [
            ("x-ratelimit-limit", "5000"),
            ("x-ratelimit-remaining", "4999"),
            ("x-ratelimit-used", "1"),
            ("x-ratelimit-reset", "1767229200"),
        ] {
            h.insert(name, header::HeaderValue::from_static(value));
        }
        assert_eq!(
            limit_from_headers(&h),
            Some(LimitState {
                limit: 5000,
                remaining: 4999,
                used: 1,
                reset: 1767229200,
                seen: 0,
            })
        );
        h.clear();
        assert_eq!(limit_from_headers(&h), None);
        h.insert(
            "x-ratelimit-limit",
            header::HeaderValue::from_static("5000"),
        );
        assert_eq!(limit_from_headers(&h), None);
    }

    #[test]
    fn parses_link_headers() {
        let mut h = header::HeaderMap::new();
        h.insert(
            header::LINK,
            header::HeaderValue::from_static(
                r#"<https://x/?page=2>; rel="next", <https://x/?page=5>; rel="last""#,
            ),
        );
        assert_eq!(next_link(&h).as_deref(), Some("https://x/?page=2"));
        h.insert(
            header::LINK,
            header::HeaderValue::from_static(r#"<https://x/?page=1>; rel="prev""#),
        );
        assert_eq!(next_link(&h), None);
    }

    #[test]
    fn ci_states() {
        assert_eq!(ci_status("SUCCESS"), Some(CiStatus::Passing));
        assert_eq!(ci_status("FAILURE"), Some(CiStatus::Failing));
        assert_eq!(ci_status("ERROR"), Some(CiStatus::Failing));
        assert_eq!(ci_status("PENDING"), Some(CiStatus::Running));
        assert_eq!(ci_status("EXPECTED"), Some(CiStatus::Running));
        assert_eq!(ci_status(""), None);
    }

    #[test]
    fn review_decisions() {
        assert_eq!(review_decision(""), None);
        assert_eq!(review_decision("APPROVED"), Some(ReviewDecision::Approved));
        assert_eq!(
            review_decision("CHANGES_REQUESTED"),
            Some(ReviewDecision::ChangesRequested)
        );
        assert_eq!(
            review_decision("REVIEW_REQUIRED"),
            Some(ReviewDecision::ReviewRequired)
        );
        assert_eq!(review_decision("NEW"), Some(ReviewDecision::Unknown));
    }

    #[test]
    fn search_hits() {
        let mut node = json!({
            "number": 7,
            "title": "Fix it",
            "author": { "login": "alice" },
            "state": "OPEN",
            "isDraft": false,
            "isInMergeQueue": true,
            "url": "https://github.com/o/r/pull/7",
            "updatedAt": "2026-01-01T00:00:00Z",
            "headRefOid": "abc",
            "repository": { "nameWithOwner": "o/r" },
            "reviewDecision": "CHANGES_REQUESTED",
            "reviewThreads": {
                "totalCount": 3,
                "nodes": [{ "isResolved": true }, { "isResolved": false }, { "isResolved": true }]
            },
            "commits": { "nodes": [{ "commit": { "statusCheckRollup": { "state": "SUCCESS" } } }] }
        });
        node["reviews"] = json!({
            "nodes": [
                { "author": { "__typename": "Bot", "login": "x" }, "state": "COMMENTED" },
                { "author": { "__typename": "User", "login": "y" }, "state": "APPROVED" },
            ]
        });
        let hit = hit_from_node(&node);
        assert_eq!(
            hit.key,
            PrKey {
                repo: "o/r".into(),
                number: 7
            }
        );
        assert_eq!(
            hit.facts
                .reviews
                .iter()
                .map(|r| (r.author.as_str(), r.bot))
                .collect::<Vec<_>>(),
            [("x", true), ("y", false)]
        );
        assert_eq!(hit.author, "alice");
        assert_eq!(
            hit.threads,
            ThreadCounts {
                resolved: 2,
                total: 3
            }
        );
        assert_eq!(hit.ci, Some(CiStatus::Passing));
        assert_eq!(hit.review_decision, Some(ReviewDecision::ChangesRequested));
        assert!(hit.queued);
        assert!(hit.facts.queued);

        // GitHub has no decision for a PR nobody needs to review.
        node["reviewDecision"] = Value::Null;
        node["commits"]["nodes"][0]["commit"]["statusCheckRollup"] = Value::Null;
        let hit = hit_from_node(&node);
        assert_eq!(hit.review_decision, None);
        assert_eq!(hit.ci, None);
    }

    /// Every query that reads a PR's state fetches `isInMergeQueue` too:
    /// joining a queue doesn't change `updatedAt`, so a sync that never
    /// fetched it would call a queued PR open.
    #[test]
    fn every_pr_query_fetches_the_merge_queue_flag() {
        assert!(PR_QUERY.contains("isInMergeQueue"));
        assert!(SEARCH_STATUS_FIELDS.contains("isInMergeQueue"));
        // It would be selected twice in a search with local facts.
        assert!(!SEARCH_FACT_FIELDS.contains("isInMergeQueue"));
    }

    #[test]
    fn merge_states() {
        for (s, state) in [
            ("BEHIND", MergeState::Behind),
            ("BLOCKED", MergeState::Blocked),
            ("CLEAN", MergeState::Clean),
            ("DIRTY", MergeState::Dirty),
            ("DRAFT", MergeState::Draft),
            ("HAS_HOOKS", MergeState::HasHooks),
            ("UNSTABLE", MergeState::Unstable),
            ("UNKNOWN", MergeState::Unknown),
            ("NEW", MergeState::Unknown),
            ("", MergeState::Unknown),
        ] {
            assert_eq!(merge_state(s), state, "{s}");
        }
    }

    #[test]
    fn new_github_values_read_as_unknown() {
        let decision: ReviewDecision = serde_json::from_value(json!("Whatever")).unwrap();
        assert_eq!(decision, ReviewDecision::Unknown);
        let state: MergeState = serde_json::from_value(json!("Whatever")).unwrap();
        assert_eq!(state, MergeState::Unknown);
    }

    #[test]
    fn errors_in_review_fields_are_review_errors() {
        let error = |path: Value| json!({ "message": "FORBIDDEN", "path": path });
        assert_eq!(review_error(&[]), None);
        // Errors elsewhere in the query don't touch the reviews.
        assert_eq!(
            review_error(&[
                error(json!(["repository", "pullRequest", "timelineItems"])),
                json!({ "message": "no path" }),
            ]),
            None
        );
        assert_eq!(
            review_error(&[error(json!([
                "repository",
                "pullRequest",
                "reviewRequests",
                "nodes",
                0,
                "requestedReviewer"
            ]))])
            .as_deref(),
            Some("FORBIDDEN")
        );
        assert_eq!(
            review_error(&[error(json!(["viewer", "login"]))]).as_deref(),
            Some("FORBIDDEN")
        );
        assert_eq!(
            review_error(&[json!({ "path": ["repository", "pullRequest", "head"] })]).as_deref(),
            Some("unknown error")
        );
        // `baseRef` isn't a review field: a token that can't read its
        // rules must not fail the sync.
        assert_eq!(
            review_error(&[error(json!([
                "repository",
                "pullRequest",
                "baseRef",
                "rules"
            ]))]),
            None
        );
    }

    #[test]
    fn reads_reviews_checks_and_the_merge_state() {
        let contexts = json!([
            { "name": "lint", "status": "COMPLETED", "conclusion": "SUCCESS",
              "detailsUrl": "d" },
            // Superseded by the run below that started later.
            { "name": "test", "status": "COMPLETED", "conclusion": "CANCELLED",
              "startedAt": "2026-01-01T00:00:00Z",
              "checkSuite": { "workflowRun": { "workflow": { "name": "CI" } } } },
            { "name": "test", "status": "IN_PROGRESS", "conclusion": null,
              "startedAt": "2026-01-01T00:00:05Z",
              "checkSuite": { "workflowRun": { "workflow": { "name": "CI" } } } },
            // The same name in another workflow is another check.
            { "name": "test", "status": "COMPLETED", "conclusion": "SUCCESS",
              "startedAt": "2026-01-01T00:00:01Z",
              "checkSuite": { "workflowRun": { "workflow": { "name": "Nightly" } } } },
            // Superseded by the run below that hasn't started yet.
            { "name": "e2e", "status": "COMPLETED", "conclusion": "FAILURE",
              "startedAt": "2026-01-01T00:00:02Z" },
            { "name": "e2e", "status": "QUEUED", "conclusion": null },
            { "name": "docs", "status": "COMPLETED", "conclusion": "SKIPPED" },
            { "context": "ci/legacy", "state": "SUCCESS", "targetUrl": null },
        ]);
        let data = json!({
            "viewer": { "login": "me" },
            "repository": {
                "mergeCommitAllowed": false,
                "squashMergeAllowed": true,
                "rebaseMergeAllowed": true,
                "viewerDefaultMergeMethod": "REBASE",
                "deleteBranchOnMerge": true,
                "pullRequest": {
                    "isInMergeQueue": true,
                    "reviewDecision": "REVIEW_REQUIRED",
                    "mergeable": "UNKNOWN",
                    "mergeStateStatus": "BLOCKED",
                    "viewerCanMergeAsAdmin": true,
                    "viewerCanUpdate": true,
                    "isMergeQueueEnabled": true,
                    "mergeQueue": { "configuration": { "mergeMethod": "SQUASH" } },
                    "mergeQueueEntry": { "position": 3, "state": "AWAITING_CHECKS",
                                       "jump": false },
                    "autoMergeRequest": { "enabledAt": "t0" },
                    "viewerCanEnableAutoMerge": false,
                    "viewerCanDisableAutoMerge": true,
                    "baseRef": {
                        "refUpdateRule": { "requiresConversationResolution": true },
                        "rules": { "nodes": [] },
                    },
                    "reviews": { "nodes": [
                        { "state": "PENDING", "body": "", "submittedAt": null, "url": "u0",
                          "author": { "login": "me" } },
                        { "state": "CHANGES_REQUESTED", "body": "No", "submittedAt": "t1",
                          "url": "u1", "commit": { "oid": "abc" }, "author": null },
                    ] },
                    "reviewRequests": { "nodes": [
                        { "requestedReviewer": { "__typename": "User", "login": "a",
                          "name": "A Person", "avatarUrl": "av" } },
                        { "requestedReviewer": { "__typename": "Team", "teamName": "team",
                          "slug": "team-slug" } },
                        { "requestedReviewer": { "__typename": "Bot", "login": "copilot" } },
                        { "requestedReviewer": {} },
                        { "requestedReviewer": null },
                    ] },
                    "comments": { "nodes": [
                        { "body": "hi", "createdAt": "t2", "url": "u2",
                          "author": { "login": "b", "name": "B", "avatarUrl": "av" } },
                    ] },
                    "head": { "nodes": [ { "commit": { "statusCheckRollup": {
                        // GitHub counts the superseded runs too.
                        "state": "FAILURE",
                        "contexts": { "nodes": contexts },
                    } } } ] },
                },
            },
        });
        let info = review_info(&data, &data["repository"]["pullRequest"]);
        assert_eq!(info.viewer, "me");
        assert_eq!(info.decision, Some(ReviewDecision::ReviewRequired));
        assert!(info.can_edit_reviewers);
        let [review] = &info.reviews[..] else {
            panic!("{:?}", info.reviews)
        };
        assert_eq!(review.state, ReviewState::ChangesRequested);
        assert_eq!(review.commit.as_deref(), Some("abc"));
        assert_eq!(review.author.login.as_deref(), Some("ghost"));
        assert_eq!(
            info.requested,
            [
                RequestedReviewer::Person(Person {
                    login: Some("a".into()),
                    name: Some("A Person".into()),
                    avatar_url: Some("av".into()),
                }),
                RequestedReviewer::Team(TeamRef {
                    name: "team".into(),
                    slug: "team-slug".into(),
                }),
                RequestedReviewer::Person(Person {
                    login: Some("copilot".into()),
                    name: None,
                    avatar_url: None,
                }),
            ]
        );
        assert_eq!(info.comments[0].author.name.as_deref(), Some("B"));
        let checks: Vec<_> = info
            .checks
            .iter()
            .map(|c| (c.name.as_str(), c.status, c.url.as_deref()))
            .collect();
        assert_eq!(
            checks,
            [
                ("lint", Some(CiStatus::Passing), Some("d")),
                ("test", Some(CiStatus::Running), None),
                ("test", Some(CiStatus::Passing), None),
                ("e2e", Some(CiStatus::Running), None),
                ("docs", None, None),
                ("ci/legacy", Some(CiStatus::Passing), None),
            ]
        );
        assert_eq!(info.ci, Some(CiStatus::Running));
        assert_eq!(
            info.merge,
            MergeInfo {
                conflicting: None,
                state: MergeState::Blocked,
                methods: vec![MergeMethod::Squash, MergeMethod::Rebase],
                default_method: Some(MergeMethod::Rebase),
                delete_branch_on_merge: true,
                can_merge_as_admin: true,
                requires_conversation_resolution: true,
                stale_runs: vec![],
                queue: Some(MergeQueueInfo {
                    method: Some(MergeMethod::Squash),
                    entry: Some(QueueEntry {
                        position: 3,
                        state: QueueState::AwaitingChecks,
                    }),
                    auto_merge: true,
                    can_enable_auto_merge: false,
                    can_disable_auto_merge: true,
                }),
                stack: None,
            }
        );
    }

    #[test]
    fn reads_the_conversation_resolution_rule() {
        let info = |base_ref: Value| {
            let data = json!({
                "viewer": { "login": "me" },
                "repository": { "pullRequest": { "baseRef": base_ref } },
            });
            review_info(&data, &data["repository"]["pullRequest"])
                .merge
                .requires_conversation_resolution
        };
        // Branch protection reports the rule, rulesets report a rule with
        // `requiredReviewThreadResolution` among its parameters.
        assert!(info(json!({
            "refUpdateRule": { "requiresConversationResolution": true },
            "rules": { "nodes": [] },
        })));
        assert!(info(json!({
            "refUpdateRule": null,
            "rules": { "nodes": [
                { "parameters": { "requiredReviewThreadResolution": true } },
            ] },
        })));
        assert!(!info(json!({
            "refUpdateRule": { "requiresConversationResolution": false },
            "rules": { "nodes": [
                { "parameters": { "requiredReviewThreadResolution": false } },
                { "parameters": null },
            ] },
        })));
        // The base branch is gone.
        assert!(!info(Value::Null));
    }

    #[test]
    fn reads_the_pending_review() {
        let pr = json!({
            "pending": { "nodes": [
                // Someone else's, which GitHub doesn't show the viewer
                // anyway.
                { "id": "R0", "viewerDidAuthor": false, "comments": { "nodes": [] } },
                { "id": "R1", "viewerDidAuthor": true, "comments": { "nodes": [
                    { "id": "C1", "databaseId": 11, "body": "nit", "path": "a.rs",
                      "line": 3, "startLine": null, "originalLine": 2,
                      "originalStartLine": null, "subjectType": "LINE", "createdAt": "t",
                      "url": "u", "replyTo": null, "originalCommit": { "oid": "c" } },
                    { "id": "C2", "databaseId": 12, "body": "file", "path": "b.rs",
                      "line": null, "subjectType": "FILE", "replyTo": { "databaseId": 5 },
                      "originalCommit": { "oid": "c" } },
                    // Not yet given a database ID: skipped.
                    { "id": "C3", "databaseId": null, "body": "?" },
                ] } },
            ] },
        });
        let (review, comments) = pending_review(&pr, "me");
        assert_eq!(review.as_deref(), Some("R1"));
        let read: Vec<_> = comments
            .iter()
            .map(|c| {
                (
                    c.id,
                    c.node_id.as_deref(),
                    c.in_reply_to,
                    c.author.as_str(),
                    c.path.as_str(),
                    c.line,
                    c.original_line,
                    c.on_file,
                    c.pending,
                )
            })
            .collect();
        assert_eq!(
            read,
            [
                (
                    11,
                    Some("C1"),
                    None,
                    "me",
                    "a.rs",
                    Some(3),
                    Some(2),
                    false,
                    true
                ),
                (
                    12,
                    Some("C2"),
                    Some(5),
                    "me",
                    "b.rs",
                    None,
                    None,
                    true,
                    true
                ),
            ]
        );
        assert_eq!(comments[0].original_commit, "c");

        assert_eq!(pending_review(&json!({}), "me"), (None, Vec::new()));
        let others =
            json!({ "pending": { "nodes": [ { "id": "R0", "viewerDidAuthor": false } ] } });
        assert_eq!(pending_review(&others, "me"), (None, Vec::new()));
    }

    #[test]
    fn reads_the_pending_review_lookup() {
        let pr = json!({
            "id": "PR",
            "reviews": { "nodes": [
                { "id": "R1", "viewerDidAuthor": true, "comments": { "totalCount": 2 } },
            ] },
        });
        assert_eq!(
            read_pending_review(&pr),
            PendingReview {
                pr_id: "PR".into(),
                review: Some("R1".into()),
                comments: 2,
            }
        );
        assert_eq!(
            read_pending_review(&json!({ "id": "PR", "reviews": { "nodes": [] } })),
            PendingReview {
                pr_id: "PR".into(),
                review: None,
                comments: 0,
            }
        );
    }

    #[test]
    fn timestamps() {
        assert_eq!(unix("1970-01-01T00:01:00Z").unwrap(), 60);
        assert!(unix("nope").is_err());
    }

    #[test]
    fn status_from_pr_data() {
        let data = PrData {
            title: "Fix it".into(),
            body: String::new(),
            author: "alice".into(),
            state: "MERGED".into(),
            is_draft: false,
            queued: true,
            url: "https://github.com/o/r/pull/7".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-02T00:00:00Z".into(),
            base_ref: "main".into(),
            base_oid: "def".into(),
            base_deleted: false,
            head_ref: "branch".into(),
            head_oid: "abc".into(),
            head_repo: Some("o/r".into()),
            force_pushes: vec![],
            commits: vec![],
            // GitHub's own state, failed by a superseded run.
            ci: Some(CiStatus::Failing),
            review: Some(ReviewInfo {
                viewer: "me".into(),
                decision: None,
                reviews: vec![],
                requested: vec![],
                can_edit_reviewers: false,
                comments: vec![],
                checks: vec![],
                ci: Some(CiStatus::Passing),
                merge: MergeInfo {
                    conflicting: Some(true),
                    state: MergeState::Dirty,
                    methods: vec![],
                    default_method: None,
                    delete_branch_on_merge: false,
                    can_merge_as_admin: false,
                    requires_conversation_resolution: false,
                    stale_runs: vec![],
                    queue: None,
                    stack: None,
                },
                pending_review: None,
                can_update: true,
            }),
            review_error: None,
            pending: vec![],
        };
        assert_eq!(
            PrStatus::from(&data),
            PrStatus {
                state: "MERGED".into(),
                queued: true,
                conflicting: Some(true),
                title: "Fix it".into(),
                base_ref: "main".into(),
                head_oid: "abc".into(),
                ci: Some(CiStatus::Passing),
            }
        );
        // Without a review there's no merge state to report.
        let data = PrData {
            review: None,
            ..data
        };
        // Nor the checks the PR page reads, so GitHub's state stands in.
        assert_eq!(PrStatus::from(&data).conflicting, None);
        assert_eq!(PrStatus::from(&data).ci, Some(CiStatus::Failing));
    }

    fn status_node(rollup: Value) -> Value {
        json!({
            "state": "OPEN",
            "isInMergeQueue": false,
            "mergeable": "MERGEABLE",
            "title": "Fix it",
            "baseRefName": "main",
            "headRefOid": "abc",
            "commits": { "nodes": [{ "commit": { "statusCheckRollup": rollup } }] },
        })
    }

    fn check_run(name: &str, conclusion: &str, started: &str) -> Value {
        json!({
            "name": name, "status": "COMPLETED", "conclusion": conclusion,
            "detailsUrl": null, "startedAt": started,
            "checkSuite": { "workflowRun": { "workflow": { "name": name } } },
        })
    }

    #[test]
    fn pr_status_reads_the_lookup() {
        assert_eq!(
            pr_status(&status_node(Value::Null)),
            Some(PrStatus {
                state: "OPEN".into(),
                queued: false,
                conflicting: Some(false),
                title: "Fix it".into(),
                base_ref: "main".into(),
                head_oid: "abc".into(),
                ci: None,
            })
        );
        // A PR GitHub can't find.
        assert_eq!(pr_status(&json!(null)), None);
    }

    #[test]
    fn pr_status_ignores_superseded_runs() {
        // A concurrency group cancelled the first run of `test`, which
        // fails GitHub's own state, but the run that replaced it passed.
        let rollup = json!({
            "state": "FAILURE",
            "contexts": { "nodes": [
                check_run("test", "CANCELLED", "2026-01-01T00:00:00Z"),
                check_run("test", "SUCCESS", "2026-01-01T00:00:02Z"),
            ] },
        });
        assert_eq!(
            pr_status(&status_node(rollup)).unwrap().ci,
            Some(CiStatus::Passing)
        );
        // The latest run failing still fails it.
        let rollup = json!({
            "state": "FAILURE",
            "contexts": { "nodes": [
                check_run("test", "SUCCESS", "2026-01-01T00:00:00Z"),
                check_run("test", "FAILURE", "2026-01-01T00:00:02Z"),
            ] },
        });
        assert_eq!(
            pr_status(&status_node(rollup)).unwrap().ci,
            Some(CiStatus::Failing)
        );
    }

    #[test]
    fn stale_runs_are_the_replaced_runs_github_still_counts() {
        let run = |conclusion: &str, started: &str, id: Option<u64>| {
            let mut run = check_run("test", conclusion, started);
            run["detailsUrl"] = json!(format!("https://ci.example/{started}"));
            run["checkSuite"]["workflowRun"]["databaseId"] = json!(id);
            run
        };
        let rollup = |state: &str, runs: Vec<Value>| {
            let rollup = json!({ "state": state, "contexts": { "nodes": runs } });
            stale_runs(Some(&rollup))
        };
        let cancelled = run("CANCELLED", "2026-01-01T00:00:00Z", Some(7));
        let passed = run("SUCCESS", "2026-01-01T00:00:02Z", Some(8));
        // GitHub counts the cancelled run though a later one passed.
        assert_eq!(
            rollup("FAILURE", vec![cancelled.clone(), passed.clone()]),
            [StaleRun {
                name: "test".into(),
                url: Some("https://ci.example/2026-01-01T00:00:00Z".into()),
                run_id: Some(7),
            }]
        );
        // Another app's check has no workflow run to re-run.
        let other = run("CANCELLED", "2026-01-01T00:00:00Z", None);
        assert_eq!(
            rollup("FAILURE", vec![other, passed.clone()])[0].run_id,
            None
        );
        // GitHub doesn't count it: nothing is stale.
        assert_eq!(
            rollup("SUCCESS", vec![cancelled.clone(), passed.clone()]),
            []
        );
        // The run that counts failed, which is the reason then.
        let failed = run("FAILURE", "2026-01-01T00:00:02Z", Some(8));
        assert_eq!(rollup("FAILURE", vec![cancelled.clone(), failed]), []);
        // A check still runs, maybe the re-run.
        let mut running = run("", "2026-01-01T00:00:02Z", Some(8));
        running["status"] = json!("IN_PROGRESS");
        assert_eq!(rollup("FAILURE", vec![cancelled.clone(), running]), []);
        // A replaced run that passed isn't what fails the checks.
        let lint = json!({ "context": "lint", "state": "FAILURE" });
        assert_eq!(
            rollup("FAILURE", vec![passed.clone(), passed.clone(), lint]),
            []
        );
        // More contexts than were read: one of the rest may fail.
        let truncated = json!({
            "state": "FAILURE",
            "contexts": {
                "pageInfo": { "hasNextPage": true },
                "nodes": [cancelled, passed],
            },
        });
        assert_eq!(stale_runs(Some(&truncated)), []);
        assert_eq!(stale_runs(None), []);
    }

    #[test]
    fn merge_async_status_maps_the_states() {
        assert_eq!(
            merge_async_status(&json!({ "status": "merged" })),
            MergeStatus::Merged
        );
        assert_eq!(
            merge_async_status(&json!({ "status": "enqueued" })),
            MergeStatus::Enqueued
        );
        assert_eq!(
            merge_async_status(&json!({ "status": "failed", "details": { "message": "nope" } })),
            MergeStatus::Failed("nope".into())
        );
        assert_eq!(
            merge_async_status(&json!({ "status": "pending" })),
            MergeStatus::Pending
        );
    }

    #[test]
    fn stack_merge_reads_the_open_prs_below() {
        // PR 12's first `test` run was cancelled, which fails GitHub's own
        // state, but the run that superseded it passed.
        let rollup = |number: u64| {
            let runs = match number {
                12 => vec![
                    check_run("test", "CANCELLED", "2026-01-01T00:00:00Z"),
                    check_run("test", "SUCCESS", "2026-01-01T00:00:02Z"),
                ],
                _ => vec![check_run("test", "SUCCESS", "2026-01-01T00:00:00Z")],
            };
            let state = if number == 12 { "FAILURE" } else { "SUCCESS" };
            json!({ "state": state, "contexts": { "nodes": runs } })
        };
        let pr = |number: u64, position: u64| {
            json!({
                "position": position,
                "pullRequest": {
                    "number": number,
                    "title": format!("PR {number}"),
                    "headRefName": format!("dev/{number}"),
                    "state": "OPEN",
                    "isDraft": number == 10,
                    "mergeable": if number == 12 { "CONFLICTING" } else { "MERGEABLE" },
                    "mergeStateStatus": if number == 12 { "DIRTY" } else { "CLEAN" },
                    "reviewDecision": if number == 12 { "REVIEW_REQUIRED" } else { "APPROVED" },
                    "commits": {
                        "nodes": [{ "commit": { "statusCheckRollup": rollup(number) } }]
                    },
                },
            })
        };
        let merged = json!({
            "position": 2,
            "pullRequest": { "number": 11, "state": "MERGED" },
        });
        let data = json!({
            "stack": {
                "baseRefName": "main",
                "entries": { "nodes": [pr(10, 1), merged, pr(12, 3), pr(14, 4)] },
            },
            "stackEntry": { "position": 4 },
        });
        assert_eq!(
            stack_merge(&data),
            Some(StackMerge {
                base_ref: "main".into(),
                below: vec![
                    StackMergePr {
                        number: 10,
                        title: "PR 10".into(),
                        head_ref: "dev/10".into(),
                        is_draft: true,
                        conflicting: Some(false),
                        state: MergeState::Clean,
                        ci: Some(CiStatus::Passing),
                        stale_runs: vec![],
                        decision: Some(ReviewDecision::Approved),
                    },
                    StackMergePr {
                        number: 12,
                        title: "PR 12".into(),
                        head_ref: "dev/12".into(),
                        is_draft: false,
                        conflicting: Some(true),
                        state: MergeState::Dirty,
                        ci: Some(CiStatus::Passing),
                        stale_runs: vec![StaleRun {
                            name: "test".into(),
                            url: None,
                            run_id: None,
                        }],
                        decision: Some(ReviewDecision::ReviewRequired),
                    },
                ],
            })
        );
    }

    #[test]
    fn stack_merge_is_none_without_a_stack() {
        assert_eq!(stack_merge(&json!({ "stack": null })), None);
        // The bottom PR is in a stack but has nothing below it.
        let data = json!({
            "stack": { "baseRefName": "main", "entries": { "nodes": [] } },
            "stackEntry": { "position": 1 },
        });
        assert_eq!(
            stack_merge(&data),
            Some(StackMerge {
                base_ref: "main".into(),
                below: vec![],
            })
        );
    }
}
