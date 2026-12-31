//! Reviews of the viewer's own PRs that the server starts by itself. Each
//! poll looks for the viewer's open PRs in the repositories whose settings
//! ask for reviews. Each PR that is due gets an unattended agent session
//! that reviews it and posts the review on GitHub. Once the review is on
//! the PR, the session is deleted; the `auto_reviews` table keeps a row
//! for each review. A session that ends without posting is asked again a
//! few times, since posting can fail for reasons that pass.
//!
//! While the inbox searches pause to keep GitHub's rate limit, the polls
//! look for due PRs among the viewer's PRs that already synced at their
//! heads instead, as a push from a session syncs them. Reviews started
//! that way, or by a poll, wait while GitHub's GraphQL limit is nearly
//! spent (`GitHub::reviews_paused_until`); asked-for ones don't.
//!
//! A review can also be asked for from the PR's page, whatever the
//! repository's settings say. It's queued, and starts as soon as fewer
//! than `MAX_RUNNING` reviews run, before the poller starts any. A due
//! review that finds every slot taken is queued too. The queue starts its
//! reviews oldest first, so asked-for and due ones take turns by age,
//! though queued due ones wait out a pause. A queued due review is
//! dropped when its turn comes if the repository's settings no longer ask
//! for it (by the same rules as the poller, e.g. reviews turned off, or
//! its PR became a draft) or its PR was
//! closed, so that a reopened PR is due again, but it isn't
//! checked again for being a rebase of a reviewed head: it reviews the
//! PR's latest synced head even if a push while it waited only rebased.
//! Asking for a PR whose due review is queued makes that one asked for. A
//! PR has at most one review queued or running at a time.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use grenadine_core::api::{
    AgentBackend, AgentEvent, AgentEventKind, AgentStatus, AutoReview, AutoReviewEntry,
    AutoReviewState, NewAgent, PermissionMode, PrDetail, PrKey, RepoSettings, ServerEvent,
    SessionKind,
};

use crate::agent;
use crate::db::Db;
use crate::github::{self, Hit};
use crate::sync::State;

/// How many reviews run at once; reviews beyond that, asked for or due,
/// are queued and wait for one of the running ones to end.
const MAX_RUNNING: usize = 3;

/// Held while reviews start, so that the poller and the queue don't
/// both start one when only one more may run.
static STARTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The pairs of ranges, as `[repo, old base, old head, new base, new
/// head]`, that `same_changes` found to change different things. Their
/// diffs can't change, so a PR waiting for a free slot or for a pause to
/// end isn't diffed again on every poll.
static DIFFERENT: Mutex<BTreeSet<[String; 5]>> = Mutex::new(BTreeSet::new());

/// The pairs of ranges, keyed like `DIFFERENT`, whose comparison failed
/// and was warned about. They're compared again, as an error may pass,
/// but a lasting one, e.g. a git too old for `patch-id --verbatim`,
/// is logged at debug from then on instead of on every poll.
static WARNED: Mutex<BTreeSet<[String; 5]>> = Mutex::new(BTreeSet::new());

/// How many pairs `DIFFERENT` or `WARNED` holds before it's emptied.
const MAX_DIFFERENT: usize = 1000;

/// Adds `pair` to `set`, emptying it first when it's full. Whether
/// `pair` is new.
fn remember(set: &Mutex<BTreeSet<[String; 5]>>, pair: [String; 5]) -> bool {
    let mut set = set.lock().unwrap();
    if set.len() >= MAX_DIFFERENT && !set.contains(&pair) {
        set.clear();
    }
    set.insert(pair)
}

/// How long the rows of finished reviews are kept.
const KEEP: i64 = 30 * 24 * 60 * 60;

/// What a review's session is told beyond its prompt, whichever skill it
/// runs.
pub const NOTE: &str = "This is an unattended pull request review. Nobody reads or answers this \
    session while it runs, and it's deleted once your review is posted. Don't ask questions or \
    wait for input. Make reasonable assumptions and say what they were in your feedback. Tools \
    that need approval are denied automatically, so work without them.\n\n\
    Your review on GitHub is the only output that matters. Before you finish, post it on the \
    pull request: inline comments on the lines they're about, and a short summary. Use `gh`, \
    e.g. `gh api` for the inline comments and `gh pr review --comment` for the summary. This is \
    the author's own pull request, so post a comment review: GitHub doesn't let them approve it \
    or request changes. A review posted with `gh api .../reviews` needs `-f event=COMMENT`: \
    without it, GitHub keeps the review as a pending one that nobody sees. If the skill you were asked to run posts the review itself, don't post \
    it a second time. If you find nothing worth raising, post a short comment that says so. \
    Don't commit, push, or change the pull request's branch, title or description.";

/// What a review's session is asked when its review isn't on the PR
/// after its turn.
const RETRY: &str = "Your review isn't on the pull request. If posting it failed, the cause may \
    have passed by now. Check on GitHub whether the review is there, and post it only if it's \
    missing. If part of it is there, post only the rest. Don't redo the review.";

/// The mode a review on `backend` runs in. An unattended review denies
/// every approval request, so the mode itself has to let routine
/// commands like `gh` through.
fn review_mode(backend: AgentBackend) -> PermissionMode {
    match backend {
        AgentBackend::Claude => PermissionMode::new("auto"),
        AgentBackend::Devin => PermissionMode::new("smart"),
        AgentBackend::Antigravity => PermissionMode::new("auto"),
        AgentBackend::Codex => PermissionMode::new("auto"),
    }
}

/// What an unattended review is told when it asks to post its review.
pub const POST_ALLOWED: &str = "Allowed without asking: it posts this review on its pull request.";

/// Whether `cmd` only posts a comment review, or review comments, on
/// `key`'s pull request, so an unattended review may run it even though
/// nobody approves it. Agents that run `gh` in a sandbox without network,
/// like Antigravity's, ask before running it outside, and posting is the
/// one thing a review has to do.
///
/// It's split into words the way a shell would. Outside single quotes,
/// only characters that a shell takes literally are allowed, so what the
/// words say is what runs: no `$`, substitutions, pipes, globs or
/// redirections. Inside single quotes, where a shell expands nothing, a
/// body may have any of them. Review sessions have `GH_REPO` set to
/// their repository, so the forms that leave the repository out post to
/// it wherever the shell is.
///
/// `gh` runs outside the agent's sandbox, so it may read files the
/// agent itself can't, and it opens them only after this check, when a
/// symlink may point elsewhere. So the body has to be in the command:
/// no `--body-file`, `--input` or `-F name=@path`.
pub(crate) fn posts_review(cmd: &str, key: &PrKey) -> bool {
    posts(cmd, key, false)
}

/// Whether `cmd` would only post a review on `key`'s pull request if it
/// were allowed to read its body from a file, so the review can be told
/// to put the body in the command instead.
pub(crate) fn posts_review_from_file(cmd: &str, key: &PrKey) -> bool {
    !posts(cmd, key, false) && posts(cmd, key, true)
}

/// What an unattended review is told when it asks to post its review
/// with a body from a file.
pub const POST_INLINE: &str = "An unattended review can't post a body from a file: gh runs \
     outside the sandbox. Put the body in the command in single quotes instead, e.g. \
     `gh pr review <number> --comment --body '...'`, or `-f body='...' -f event=COMMENT` with `gh api`.";

/// Whether `cmd` only posts a review on `key`'s pull request, reading
/// its body from files only if `files`.
fn posts(cmd: &str, key: &PrKey, files: bool) -> bool {
    if !literal_outside_single_quotes(cmd) {
        return false;
    }
    let Some(words) = shlex::split(cmd) else {
        return false;
    };
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["gh", "pr", "review", rest @ ..] => pr_review_posts(rest, key, files),
        ["gh", "api", rest @ ..] => api_posts(rest, key, files),
        _ => false,
    }
}

/// Whether every character of `cmd` outside single quotes is one a
/// shell takes literally, or a double quote, `\'` for a quote, or one of
/// gh's `{owner}` and `{repo}` placeholders, which a shell doesn't expand.
fn literal_outside_single_quotes(cmd: &str) -> bool {
    let mut rest = cmd;
    let (mut single, mut double) = (false, false);
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        if single {
            single = c != '\'';
            continue;
        }
        let ok = match c {
            // A single quote in double quotes is literal, so it doesn't
            // start a quote either; it's refused to keep that simple.
            '\'' if !double => {
                single = true;
                true
            }
            '"' => {
                double = !double;
                true
            }
            '\\' if !double => match rest.strip_prefix('\'') {
                Some(r) => {
                    rest = r;
                    true
                }
                None => false,
            },
            '{' => match ["owner}", "repo}"]
                .iter()
                .find_map(|p| rest.strip_prefix(p))
            {
                Some(r) => {
                    rest = r;
                    true
                }
                None => false,
            },
            c => {
                c.is_ascii_alphanumeric()
                    || matches!(c, ' ' | '-' | '_' | '.' | '/' | '=' | ':' | '@' | '+' | '%')
            }
        };
        if !ok {
            return false;
        }
    }
    !single && !double
}

/// Whether `value` names `key`'s repository.
fn is_repo(value: &str, key: &PrKey) -> bool {
    value.eq_ignore_ascii_case(&key.repo)
}

/// Whether `field`, of `gh api -f`, or of `-F` if `typed`, is fine to
/// post. A review's `event` has to be `COMMENT`. A typed value that
/// reads a file, `@` and its path, is fine only if `files`.
fn field_ok(field: &str, typed: bool, files: bool) -> bool {
    match field.split_once('=') {
        Some(("event", value)) => value == "COMMENT",
        Some((_, value)) => !typed || files || !value.starts_with('@'),
        None => false,
    }
}

/// Splits `--name=value` into the option and its value.
fn option_value(word: &str) -> (&str, Option<&str>) {
    match word.split_once('=') {
        Some((name, value)) if name.starts_with("--") => (name, Some(value)),
        _ => (word, None),
    }
}

/// Whether the arguments of `gh pr review` post a comment review on
/// `key`'s pull request: its number, `--comment`, a body, and at most the
/// repository's name. The body may come from a file only if `files`.
fn pr_review_posts(args: &[&str], key: &PrKey, files: bool) -> bool {
    let number = key.number.to_string();
    let (mut pr, mut comment, mut body) = (false, false, false);
    let mut args = args.iter();
    while let Some(&arg) = args.next() {
        let (name, inline) = option_value(arg);
        let mut value = || inline.or_else(|| args.next().copied());
        match name {
            "-c" | "--comment" if inline.is_none() => comment = true,
            "-b" | "--body" => body |= value().is_some(),
            "-F" | "--body-file" if files => body |= value().is_some(),
            "-R" | "--repo" => {
                if !value().is_some_and(|r| is_repo(r, key)) {
                    return false;
                }
            }
            n if n == number && !pr => pr = true,
            _ => return false,
        }
    }
    pr && comment && body
}

/// Whether the arguments of `gh api` post a review, or review comments,
/// on `key`'s pull request: a POST, by default or by `--method`, to its
/// `reviews` or `comments`, with fields and as a comment review. A
/// review needs `event=COMMENT`: without an `event`, GitHub keeps it as
/// the user's pending review, which the agent can't submit and which
/// keeps the user from starting another. The fields may come from files
/// only if `files`, and then `--input` may set the event. Nothing else
/// is allowed, not even `--jq`: gh's jq can read gh's environment, `$ENV`, which the
/// sandbox may hide from the agent.
fn api_posts(args: &[&str], key: &PrKey, files: bool) -> bool {
    let (mut endpoint, mut reviews, mut fields, mut event) = (false, false, false, false);
    let mut args = args.iter();
    while let Some(&arg) = args.next() {
        let (name, inline) = option_value(arg);
        let mut value = || inline.or_else(|| args.next().copied());
        match name {
            "-X" | "--method" => {
                if !value().is_some_and(|m| m.eq_ignore_ascii_case("POST")) {
                    return false;
                }
            }
            "-f" | "--raw-field" | "-F" | "--field" => {
                let typed = matches!(name, "-F" | "--field");
                let Some(field) = value().filter(|f| field_ok(f, typed, files)) else {
                    return false;
                };
                event |= field.starts_with("event=");
                fields = true;
            }
            "--input" if files => {
                let input = value().is_some();
                fields |= input;
                event |= input;
            }
            "--silent" if inline.is_none() => {}
            path if !endpoint && !path.starts_with('-') => {
                if !pr_endpoint(path, key) {
                    return false;
                }
                endpoint = true;
                reviews = path.ends_with("/reviews");
            }
            _ => return false,
        }
    }
    endpoint && fields && (event || !reviews)
}

/// Whether `path` is the `reviews` or `comments` endpoint of `key`'s
/// pull request, by name or with gh's `{owner}/{repo}` placeholders.
fn pr_endpoint(path: &str, key: &PrKey) -> bool {
    let path = path.strip_prefix('/').unwrap_or(path);
    let Some(rest) = path.strip_prefix("repos/") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        [owner, name, "pulls", number, "reviews" | "comments"] => {
            let repo = format!("{owner}/{name}");
            (repo == "{owner}/{repo}" || is_repo(&repo, key)) && *number == key.number.to_string()
        }
        _ => false,
    }
}

/// The longest skill name a repository's settings take.
const MAX_SKILL: usize = 100;

/// The skill `raw` names: trimmed and without its `/`, or `None` for a
/// blank. A name with other than letters, digits, '-', '_', ':' and '.'
/// is an error.
fn skill_name(raw: Option<&str>) -> std::result::Result<Option<String>, String> {
    match raw.map(str::trim) {
        None | Some("") => Ok(None),
        Some(skill) => {
            let skill = skill.strip_prefix('/').unwrap_or(skill);
            let ok = !skill.is_empty()
                && skill.len() <= MAX_SKILL
                && skill
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'));
            if !ok {
                return Err(format!(
                    "{skill:?} isn't a skill name: use letters, digits, '-', '_', ':' and '.'"
                ));
            }
            Ok(Some(skill.to_owned()))
        }
    }
}

/// Checks the settings a page saves for a repository that had `old`, and
/// returns what to store. Turning reviews on starts them from `now`;
/// otherwise the old start stays.
pub fn to_save(
    old: &RepoSettings,
    new: RepoSettings,
    now: i64,
) -> std::result::Result<RepoSettings, String> {
    let review_skill = skill_name(new.review_skill.as_deref())?;
    let session_skill = skill_name(new.session_skill.as_deref())?;
    // Only real picks are stored: a blank or "default" means the
    // backend's own default.
    let review_models = new
        .review_models
        .iter()
        .filter_map(|(b, m)| {
            let m = m.trim();
            (!m.is_empty() && m != "default").then(|| (*b, m.to_owned()))
        })
        .collect();
    for (backend, mode) in &new.session_modes {
        if !backend.has_mode(mode.as_str()) {
            return Err(format!(
                "{:?} isn't one of {}'s permission modes",
                mode.as_str(),
                backend.label()
            ));
        }
    }
    let turned_on = old.auto_review == AutoReview::Off && new.auto_review != AutoReview::Off;
    let auto_review_since = match (turned_on, old.auto_review_since) {
        (false, Some(since)) => Some(since),
        _ => Some(now),
    };
    Ok(RepoSettings {
        review_skill,
        session_skill,
        review_models,
        auto_review_since,
        ..new
    })
}

/// Starts each configured repository's reviews from `now` unless they
/// already have a start, so that the PRs already open when a repository
/// is first configured aren't reviewed.
pub fn start_watching<'a>(
    db: &Db,
    repos: impl IntoIterator<Item = &'a String>,
    now: i64,
) -> Result<()> {
    for repo in repos {
        let settings = db.repo_settings(repo)?;
        if settings.auto_review_since.is_none() {
            db.set_repo_settings(
                repo,
                &RepoSettings {
                    auto_review_since: Some(now),
                    ..settings
                },
            )?;
        }
    }
    Ok(())
}

/// The viewer's open PRs in the repositories that review them.
pub async fn search(state: &State) -> Result<Vec<Hit>> {
    let mut repos = Vec::new();
    for repo in state.repos.slugs() {
        if state.db.repo_settings(&repo)?.auto_review != AutoReview::Off {
            repos.push(repo);
        }
    }
    if repos.is_empty() {
        return Ok(Vec::new());
    }
    let query = github::search_query("is:open author:@me", &repos);
    let (_, mut pages) = state.github.search(&[(query, None, false)]).await?;
    match pages.pop() {
        Some(Ok(page)) => Ok(page.hits),
        Some(Err(e)) => Err(anyhow::anyhow!(e)),
        None => Ok(Vec::new()),
    }
}

/// A PR of the viewer's that may be due for a review: a search hit, or a
/// PR as it was stored by its last sync.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub key: PrKey,
    /// OPEN, CLOSED or MERGED.
    pub state: String,
    pub is_draft: bool,
    pub head_oid: String,
}

impl From<&Hit> for Candidate {
    fn from(hit: &Hit) -> Self {
        Candidate {
            key: hit.key.clone(),
            state: hit.state.clone(),
            is_draft: hit.is_draft,
            head_oid: hit.head_oid.clone(),
        }
    }
}

/// Whether `settings` ask for reviews of a PR that is a draft or not.
fn wanted(settings: &RepoSettings, is_draft: bool) -> bool {
    match settings.auto_review {
        AutoReview::Off => false,
        AutoReview::NonDraft => !is_draft,
        AutoReview::IncludingDrafts => true,
    }
}

/// Whether `hit` gets a review now. `created_at` is when the PR was
/// opened, in Unix seconds; `reviews` are its earlier reviews; `running`
/// counts the reviews of any PR that are running.
fn due(
    hit: &Candidate,
    settings: &RepoSettings,
    created_at: i64,
    reviews: &[AutoReviewEntry],
    running: usize,
) -> bool {
    let wanted = wanted(settings, hit.is_draft);
    let new = settings
        .auto_review_since
        .is_some_and(|since| created_at >= since);
    let reviewed = if settings.rereview_on_push {
        reviews.iter().any(|r| r.head_oid == hit.head_oid)
    } else {
        !reviews.is_empty()
    };
    let busy = reviews
        .iter()
        .any(|r| matches!(r.state, AutoReviewState::Queued | AutoReviewState::Running));
    wanted && hit.state == "OPEN" && new && !reviewed && !busy && running < MAX_RUNNING
}

/// The latest review of `reviews`, newest first, that a review of
/// `head` could be skipped for: one that posted, or was itself skipped
/// for one that did, at another head.
fn reviewed_head<'a>(reviews: &'a [AutoReviewEntry], head: &str) -> Option<&'a AutoReviewEntry> {
    reviews
        .iter()
        .find(|r| matches!(r.state, AutoReviewState::Posted | AutoReviewState::Skipped))
        .filter(|r| r.head_oid != head)
}

/// The merge-base and commit of the version of `detail` at `sha`: the
/// diff between them is what the PR changed at that version.
fn version_range(detail: &PrDetail, sha: &str) -> Option<(String, String)> {
    detail
        .versions
        .iter()
        .rev()
        .find(|v| v.sha == sha && !v.missing)
        .and_then(|v| Some((v.merge_base.clone()?, v.sha.clone())))
}

/// Whether the commit of `detail`'s latest version at `sha` is gone, as
/// a sync found it. A head that no version has isn't known to be gone.
fn gone(detail: &PrDetail, sha: &str) -> bool {
    detail
        .versions
        .iter()
        .rev()
        .find(|v| v.sha == sha)
        .is_some_and(|v| v.missing)
}

/// An earlier review of `key` whose changes are the same as those at
/// `head`, e.g. because `head` is that review's head rebased: the head
/// whose review posted, and the merge-base `head`'s changes are taken
/// from. `None` when there's none, or when it can't be told: the review
/// then runs.
///
/// Only the PR's own diff counts, not the code it's based on. When a PR
/// stacked on another one is restacked after its parent was amended, its
/// diff usually stays the same, so it's skipped; the parent gets its own
/// review.
async fn same_changes(
    state: &State,
    key: &PrKey,
    head: &str,
    detail: &PrDetail,
    reviews: &[AutoReviewEntry],
) -> Option<(String, String)> {
    let reviewed = reviewed_head(reviews, head)?;
    let reviewed_head = reviewed.head_oid.as_str();
    // The range the review saw. The version's merge-base is recomputed
    // against the target branch's tip on every sync, so for a PR stacked
    // on another one it moves when the stack is restacked; reviews that
    // didn't record theirs fall back to it.
    // A reviewed head whose commit is gone can't be diffed until a fetch
    // brings it back, so git isn't run, and warns, on every poll.
    let old = match state.db.auto_review_base(reviewed.id) {
        Ok(Some(_)) if gone(detail, reviewed_head) => None,
        Ok(Some(base)) => Some((base, reviewed_head.to_owned())),
        Ok(None) => version_range(detail, reviewed_head),
        Err(e) => {
            tracing::warn!("{}#{}: {e:#}", key.repo, key.number);
            None
        }
    };
    let Some((old, new)) = old.zip(version_range(detail, head)) else {
        // Logged at debug: a waiting PR gets here on every poll.
        tracing::debug!(
            "{}#{}: can't compare {head} with the reviewed {reviewed_head}: a version is missing",
            key.repo,
            key.number
        );
        return None;
    };
    let pair = [
        key.repo.clone(),
        old.0.clone(),
        old.1.clone(),
        new.0.clone(),
        new.1.clone(),
    ];
    if DIFFERENT.lock().unwrap().contains(&pair) {
        return None;
    }
    let repo = state.repos.get(&key.repo)?.repo.clone();
    let base = new.0.clone();
    let compared = tokio::task::spawn_blocking(move || -> Result<bool> {
        let old = repo.diff_patch_id(&old.0, &old.1)?;
        let new = repo.diff_patch_id(&new.0, &new.1)?;
        Ok(old.is_some() && old == new)
    })
    .await;
    if let Ok(Ok(false)) = compared {
        remember(&DIFFERENT, pair.clone());
    }
    match compared {
        // Point at the head whose review posted, not at one skipped for it.
        Ok(Ok(true)) => Some((
            reviewed
                .same_as
                .as_deref()
                .unwrap_or(reviewed_head)
                .to_owned(),
            base,
        )),
        Ok(Ok(false)) => None,
        Ok(Err(e)) => {
            if remember(&WARNED, pair) {
                tracing::warn!(
                    "{}#{}: can't compare {head} with the reviewed {reviewed_head}: {e:#}",
                    key.repo,
                    key.number
                );
            } else {
                tracing::debug!(
                    "{}#{}: still can't compare {head} with the reviewed {reviewed_head}: {e:#}",
                    key.repo,
                    key.number
                );
            }
            None
        }
        Err(e) => {
            tracing::warn!("{}#{}: {e}", key.repo, key.number);
            None
        }
    }
}

/// Records that `hit`, whose changes are taken from `base`, needs no
/// review, as its changes are the same as at `same_as`.
fn skip(state: &State, hit: &Candidate, detail: &PrDetail, same_as: &str, base: &str) {
    let key = &hit.key;
    tracing::info!(
        "{}#{}: skipping the review of {}, which changes what {same_as} did",
        key.repo,
        key.number,
        hit.head_oid
    );
    let skipped = state.db.skip_auto_review(
        key,
        &hit.head_oid,
        base,
        &detail.summary.title,
        &detail.summary.url,
        same_as,
        agent::now(),
    );
    match skipped {
        Ok(_) => state.send(ServerEvent::AutoReviewsChanged),
        Err(e) => tracing::warn!("{}#{}: can't record a review: {e:#}", key.repo, key.number),
    }
}

/// The commit a session on the PR would start from, as `add_worktree`
/// picks it.
fn synced_head(detail: &PrDetail) -> Option<&str> {
    detail
        .versions
        .iter()
        .rev()
        .find(|v| !v.missing)
        .map(|v| v.sha.as_str())
}

/// How many reviews are running.
fn running(db: &Db) -> Result<usize> {
    Ok(db
        .auto_reviews()?
        .iter()
        .filter(|r| r.state == AutoReviewState::Running)
        .count())
}

/// Starts a review of each of `hits` that is due, once it has synced at
/// its head. Failures are logged; the PR gets another try next poll
/// unless its review was recorded as failed. The queued reviews go
/// first, and only asked-for ones start while GitHub's limit is nearly
/// spent.
pub async fn start_due(state: &Arc<State>, hits: &[Candidate]) {
    let now = agent::now();
    match state.db.prune_auto_reviews(now - KEEP) {
        Ok(true) => state.send(ServerEvent::AutoReviewsChanged),
        Ok(false) => {}
        Err(e) => tracing::warn!("can't prune the auto-reviews: {e:#}"),
    }
    let _starting = STARTING.lock().await;
    if let Err(e) = start_queued_locked(state).await {
        tracing::warn!("can't start the queued reviews: {e:#}");
    }
    // A paused review still gets skipped when it can be: that compares
    // stored versions and calls no GitHub API.
    let paused = state.github.reviews_paused_until();
    if let Some(until) = paused {
        tracing::debug!("reviews wait for GitHub's rate limit until {until}");
    }
    let mut running = match running(&state.db) {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!("can't list the auto-reviews: {e:#}");
            return;
        }
    };
    let mut settings = BTreeMap::new();
    for hit in hits {
        let key = &hit.key;
        // Removed since the search.
        if !state.repos.contains(&key.repo) {
            continue;
        }
        let checked = (|| -> Result<Option<(RepoSettings, PrDetail, Vec<AutoReviewEntry>)>> {
            let s = match settings.get(&key.repo) {
                Some(s) => s,
                None => settings
                    .entry(key.repo.clone())
                    .or_insert(state.db.repo_settings(&key.repo)?),
            };
            let Some(created_at) = state.db.pr_created_at(key)? else {
                return Ok(None);
            };
            let reviews = state.db.auto_reviews_of(key)?;
            // Whether a session can start is checked below, as a skip
            // needs none.
            if !due(hit, s, github::unix(&created_at)?, &reviews, 0) {
                return Ok(None);
            }
            // A sync that failed or is behind the search waits for the
            // next poll.
            Ok(state
                .db
                .pr(key)?
                .filter(|d| synced_head(d) == Some(hit.head_oid.as_str()))
                .map(|d| (s.clone(), d, reviews)))
        })();
        match checked {
            Ok(Some((s, detail, reviews))) => {
                if s.rereview_on_push
                    && let Some((same_as, base)) =
                        same_changes(state, key, &hit.head_oid, &detail, &reviews).await
                {
                    skip(state, hit, &detail, &same_as, &base);
                    continue;
                }
                // A paused review waits for a later poll.
                if paused.is_some() {
                    continue;
                }
                if running >= MAX_RUNNING {
                    queue(state, hit, &s, &detail).await;
                    continue;
                }
                if start(state, hit, &s, &detail).await {
                    running += 1;
                }
            }
            Ok(None) => {}
            Err(e) => tracing::warn!(
                "{}#{}: can't check for a review: {e:#}",
                key.repo,
                key.number
            ),
        }
    }
}

/// Like `start_due`, for the viewer's open PRs as their last syncs
/// stored them, for when the searches that find them pause. A stored PR
/// can be behind GitHub; one that didn't sync at its stored head is
/// skipped, and a newer head gets its review once the searches find it.
/// Only PRs in `State::fresh` count: one closed on GitHub since the
/// last search found it may still be stored as open.
pub async fn start_due_synced(state: &Arc<State>) {
    let candidates = match synced_candidates(state).await {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("can't list the synced PRs to review: {e:#}");
            Vec::new()
        }
    };
    start_due(state, &candidates).await;
}

/// The viewer's open PRs, as stored, in the repositories that review
/// them, of those in `State::fresh`. After a restart during a pause no
/// search has told the viewer's login yet, so it's looked up; `fresh`
/// starts empty then too, and fills as the PRs sync, e.g. after a push.
async fn synced_candidates(state: &State) -> Result<Vec<Candidate>> {
    let mut repos = Vec::new();
    for repo in state.repos.slugs() {
        if state.db.repo_settings(&repo)?.auto_review != AutoReview::Off {
            repos.push(repo);
        }
    }
    if repos.is_empty() {
        return Ok(Vec::new());
    }
    let viewer = state.viewer_login().await?;
    let fresh = state.fresh.lock().unwrap().clone();
    let mut candidates = Vec::new();
    for repo in repos {
        for (number, is_draft, head_oid) in state.db.open_prs_by(&repo, &viewer)? {
            let key = PrKey {
                repo: repo.clone(),
                number,
            };
            if !fresh.contains_key(&key) {
                continue;
            }
            candidates.push(Candidate {
                key,
                state: "OPEN".into(),
                is_draft,
                head_oid,
            });
        }
    }
    Ok(candidates)
}

/// Why a review can't be asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// The PR hasn't synced, or has no commits.
    NotSynced,
    NotOpen,
    /// Someone else opened it.
    NotYours,
    /// It already has a review queued or running.
    Busy,
    /// The repository's review backend isn't offered; its label.
    NotOffered(&'static str),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refused::NotSynced => write!(f, "the PR hasn't synced yet"),
            Refused::NotOpen => write!(f, "the PR isn't open"),
            Refused::NotYours => write!(f, "only your own PRs can be auto-reviewed"),
            Refused::Busy => write!(f, "a review of this PR is already queued or running"),
            Refused::NotOffered(backend) => write!(f, "{backend} isn't available"),
        }
    }
}

/// Queues a review of `key`, asked for from its page, and starts it if
/// fewer than `MAX_RUNNING` reviews run. A due review already queued for
/// `key` becomes asked for instead. Returns the review's id.
pub async fn ask(state: &Arc<State>, key: &PrKey) -> Result<std::result::Result<i64, Refused>> {
    let Some(detail) = state.db.pr(key)? else {
        return Ok(Err(Refused::NotSynced));
    };
    let Some(head) = synced_head(&detail) else {
        return Ok(Err(Refused::NotSynced));
    };
    if detail.summary.state != "OPEN" {
        return Ok(Err(Refused::NotOpen));
    }
    let Some(review) = &detail.review else {
        return Ok(Err(Refused::NotSynced));
    };
    if review.viewer != detail.summary.author {
        return Ok(Err(Refused::NotYours));
    }
    let backend = state.db.repo_settings(&key.repo)?.review_backend;
    if !state.agents.offered(backend).await {
        return Ok(Err(Refused::NotOffered(backend.label())));
    }
    let queued = state.db.queue_auto_review(
        key,
        head,
        &detail.summary.title,
        &detail.summary.url,
        agent::now(),
    )?;
    let Some(id) = queued else {
        return Ok(Err(Refused::Busy));
    };
    tracing::info!("{}#{}: a review was asked for", key.repo, key.number);
    state.send(ServerEvent::AutoReviewsChanged);
    start_queued(state).await;
    Ok(Ok(id))
}

/// Cancels the review `id`: a queued one doesn't start, and a running
/// one's session is deleted. Returns whether it was queued or running.
pub async fn cancel(state: &Arc<State>, id: i64) -> Result<bool> {
    let Some(review) = state.db.auto_review(id)? else {
        return Ok(false);
    };
    match (review.state, review.session) {
        (AutoReviewState::Queued, _) => {
            let cancelled = state.db.end_queued_auto_review(
                id,
                AutoReviewState::Cancelled,
                None,
                agent::now(),
            )?;
            if cancelled {
                state.send(ServerEvent::AutoReviewsChanged);
                return Ok(true);
            }
            // It started meanwhile.
            match state.db.auto_review(id)?.and_then(|r| r.session) {
                Some(session) => agent::delete(state, &session).await,
                None => Ok(false),
            }
        }
        (AutoReviewState::Running, Some(session)) => agent::delete(state, &session).await,
        _ => Ok(false),
    }
}

/// Starts the queued reviews in the background, as far as fewer than
/// `MAX_RUNNING` run.
pub fn kick(state: &Arc<State>) {
    let state = state.clone();
    tokio::spawn(async move { start_queued(&state).await });
}

/// Starts the queued reviews, oldest first, while fewer than
/// `MAX_RUNNING` run. While GitHub's limit is nearly spent, only the
/// asked-for ones start; due ones stay queued until the pause ends.
pub async fn start_queued(state: &Arc<State>) {
    let _starting = STARTING.lock().await;
    if let Err(e) = start_queued_locked(state).await {
        tracing::warn!("can't start the queued reviews: {e:#}");
    }
}

async fn start_queued_locked(state: &Arc<State>) -> Result<()> {
    let mut running = running(&state.db)?;
    let paused = state.github.reviews_paused_until().is_some();
    for review in state.db.queued_auto_reviews()? {
        if running >= MAX_RUNNING {
            break;
        }
        let key = &review.key;
        // Its clone can't be used; the review waits until it can.
        if !state.repos.contains(&key.repo) {
            continue;
        }
        let Some(detail) = state.db.pr(key)? else {
            continue;
        };
        if detail.summary.state != "OPEN" {
            // A closed PR's due review is dropped, not cancelled: a
            // cancelled row would count its head as reviewed, so a PR
            // reopened at the same head would never be reviewed. The
            // poller doesn't queue it again while the PR is closed.
            let ended = if review.manual {
                let why = "The PR was closed before its review started.";
                state.db.end_queued_auto_review(
                    review.id,
                    AutoReviewState::Cancelled,
                    Some(why),
                    agent::now(),
                )?
            } else {
                let dropped = state.db.drop_queued_due_auto_review(review.id)?;
                if dropped {
                    tracing::info!(
                        "{}#{}: the PR was closed, the queued due review was dropped",
                        key.repo,
                        key.number
                    );
                }
                dropped
            };
            if ended {
                state.send(ServerEvent::AutoReviewsChanged);
            }
            continue;
        }
        let settings = state.db.repo_settings(&key.repo)?;
        // A due review whose repository's settings no longer ask for it,
        // e.g. as reviews were turned off, its PR became a draft or is
        // now older than `auto_review_since`, or re-reviews on push were
        // turned off after an earlier review, goes back to the poller's
        // rules, so that changing the settings stops the queued ones
        // too. One asked for starts whatever the settings. If the check
        // fails, the row stays queued, so that one bad row doesn't hold
        // up the rest of the queue.
        if !review.manual
            && !still_due(state, &review, &detail, &settings).unwrap_or_else(|e| {
                tracing::warn!(
                    "{}#{}: can't check whether the queued due review is still due: {e:#}",
                    key.repo,
                    key.number
                );
                true
            })
            && state.db.drop_queued_due_auto_review(review.id)?
        {
            tracing::info!(
                "{}#{}: the settings no longer ask for it, the queued due review was dropped",
                key.repo,
                key.number
            );
            state.send(ServerEvent::AutoReviewsChanged);
            continue;
        }
        // A due review waits out the pause; a closed PR's is dropped
        // above all the same.
        if paused && !review.manual {
            continue;
        }
        let Some(head) = synced_head(&detail) else {
            continue;
        };
        // Not `offered()`, which would warn on every pass while an asked-for
        // review waits; a dropped due one logs its own line below.
        if !state.agents.offered(settings.review_backend).await {
            // A due review whose backend went away since it was queued
            // goes back to being due, so that it doesn't sit in the queue
            // for nothing, and the poller queues it again once the
            // backend is back. Cancelling it would count its head as
            // reviewed. One asked for stays queued.
            if !review.manual && state.db.drop_queued_due_auto_review(review.id)? {
                tracing::info!(
                    "{}#{}: its backend isn't offered, the queued due review was dropped",
                    key.repo,
                    key.number
                );
                state.send(ServerEvent::AutoReviewsChanged);
            }
            continue;
        }
        let begun = state.db.begin_queued_auto_review(
            review.id,
            head,
            &detail.summary.title,
            &detail.summary.url,
            agent::now(),
        )?;
        if begun && launch(state, review.id, key, head, &settings, &detail).await {
            running += 1;
        }
    }
    Ok(())
}

/// Whether the poller would still queue the queued due `review` of
/// `detail` under `settings`, leaving the row itself and the slots out.
/// A PR whose opening time isn't known yet is left queued.
fn still_due(
    state: &State,
    review: &AutoReviewEntry,
    detail: &PrDetail,
    settings: &RepoSettings,
) -> Result<bool> {
    let Some(created_at) = state.db.pr_created_at(&review.key)? else {
        return Ok(true);
    };
    let hit = Candidate {
        key: review.key.clone(),
        state: detail.summary.state.clone(),
        is_draft: detail.summary.is_draft,
        head_oid: synced_head(detail).unwrap_or(&review.head_oid).to_owned(),
    };
    let mut others = state.db.auto_reviews_of(&review.key)?;
    others.retain(|r| r.id != review.id);
    Ok(due(&hit, settings, github::unix(&created_at)?, &others, 0))
}

/// Queues the review of `hit`, due while every slot is taken, so that it
/// shows as coming and starts as soon as one frees. While the backend
/// isn't offered, nothing is queued and the review stays due for a later
/// poll, as in `start`.
async fn queue(state: &State, hit: &Candidate, settings: &RepoSettings, detail: &PrDetail) {
    let key = &hit.key;
    if !offered(state, key, settings).await {
        return;
    }
    let queued = state.db.queue_due_auto_review(
        key,
        &hit.head_oid,
        &detail.summary.title,
        &detail.summary.url,
        agent::now(),
    );
    match queued {
        Ok(Some(_)) => {
            tracing::info!("{}#{}: a due review was queued", key.repo, key.number);
            state.send(ServerEvent::AutoReviewsChanged);
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("{}#{}: can't queue a review: {e:#}", key.repo, key.number),
    }
}

/// Whether the review backend of `key`'s repository is offered; warns
/// that the review waits if not.
async fn offered(state: &State, key: &PrKey, settings: &RepoSettings) -> bool {
    let offered = state.agents.offered(settings.review_backend).await;
    if !offered {
        tracing::warn!(
            "{}#{}: {} isn't offered, the review waits",
            key.repo,
            key.number,
            settings.review_backend.label()
        );
    }
    offered
}

/// Starts the review of `hit`. Returns whether it's running.
async fn start(
    state: &Arc<State>,
    hit: &Candidate,
    settings: &RepoSettings,
    detail: &PrDetail,
) -> bool {
    let key = &hit.key;
    if !offered(state, key, settings).await {
        return false;
    }
    let id = match state.db.start_auto_review(
        key,
        &hit.head_oid,
        &detail.summary.title,
        &detail.summary.url,
        agent::now(),
    ) {
        Ok(Some(id)) => id,
        Ok(None) => return false,
        Err(e) => {
            tracing::warn!("{}#{}: can't record a review: {e:#}", key.repo, key.number);
            return false;
        }
    };
    launch(state, id, key, &hit.head_oid, settings, detail).await
}

/// Starts the session of the review `id` of `key` at `head`, which is
/// recorded as running. Returns whether it's running.
async fn launch(
    state: &Arc<State>,
    id: i64,
    key: &PrKey,
    head: &str,
    settings: &RepoSettings,
    detail: &PrDetail,
) -> bool {
    // A pick the backend doesn't offer fails the review rather than
    // keep it waiting: the settings were checked when they were saved,
    // so this means the backend's models changed since.
    let model = settings.review_models.get(&settings.review_backend);
    if let Some(m) = model
        && !state.agents.offers(settings.review_backend, Some(m)).await
    {
        let why = format!(
            "{} doesn't offer the model {m}",
            settings.review_backend.label()
        );
        let failed =
            state
                .db
                .finish_auto_review(id, AutoReviewState::Failed, Some(&why), agent::now());
        if let Err(e) = failed {
            tracing::warn!("{}#{}: can't record a review: {e:#}", key.repo, key.number);
        }
        state.send(ServerEvent::AutoReviewsChanged);
        return false;
    }
    tracing::info!("{}#{}: starting a review of {head}", key.repo, key.number);
    // What the session takes as the PR's changes, for comparing a later
    // head with.
    if let Some((base, _)) = version_range(detail, head)
        && let Err(e) = state.db.set_auto_review_base(id, &base)
    {
        tracing::warn!("{}#{}: can't record a review: {e:#}", key.repo, key.number);
    }
    let req = NewAgent {
        terminal_only: false,
        backend: settings.review_backend,
        repo: key.repo.clone(),
        pr: Some(key.number),
        prompt: prompt(settings.review_skill.as_deref(), detail),
        permission_mode: review_mode(settings.review_backend),
        model: model.cloned(),
        images: Vec::new(),
        attachments: Vec::new(),
        draft: None,
    };
    let title = format!("Review #{}: {}", key.number, detail.summary.title);
    let (running, recorded) =
        match agent::create_session(state, req, SessionKind::AutoReview, Some(title), None).await {
            Ok(session) => (true, state.db.set_auto_review_session(id, &session.id)),
            Err(e) => {
                tracing::warn!("{}#{}: can't start a review: {e:#}", key.repo, key.number);
                let why = format!("{e:#}");
                let failed = AutoReviewState::Failed;
                (
                    false,
                    state
                        .db
                        .finish_auto_review(id, failed, Some(&why), agent::now()),
                )
            }
        };
    if let Err(e) = recorded {
        tracing::warn!("{}#{}: can't record a review: {e:#}", key.repo, key.number);
    }
    state.send(ServerEvent::AutoReviewsChanged);
    running
}

/// The prompt of the review of the PR in `detail`, which runs `skill`
/// when there is one. It's written so that a skill can take the PR from
/// it, and says where the PR sits in its stack.
fn prompt(skill: Option<&str>, detail: &PrDetail) -> String {
    let pr = &detail.summary;
    let mut out = String::new();
    if let Some(skill) = skill {
        out += &format!("/{skill} ");
    }
    out += &format!(
        "Review pull request {}: \"{}\" ({}#{}).\n\n\
         The working directory is checked out at the pull request's head. `gh pr diff {}` \
         shows its changes.",
        pr.url, pr.title, pr.key.repo, pr.key.number, pr.key.number
    );
    if let Some(stack) = stack_lines(detail) {
        out += &format!(
            " The pull request is part of a stack, bottom first:\n\n{stack}\n\n\
             Look at the pull requests below this one for the context its changes build on, \
             and at the ones above it for how its changes get used. Review only this pull \
             request's own changes, but use the rest of the stack to judge them."
        );
    }
    out
}

/// The PRs of the stack that `detail`'s PR is in, bottom first, each
/// saying where it sits; `None` when the PR isn't stacked.
fn stack_lines(detail: &PrDetail) -> Option<String> {
    let stack = detail.stack.as_ref().filter(|s| s.prs.len() > 1)?;
    let this = detail.summary.key.number;
    let parent: BTreeMap<u64, Option<u64>> =
        stack.prs.iter().map(|p| (p.number, p.parent)).collect();
    // How many PRs are below each one, and whether this PR is one of them.
    let walk = |mut n: u64| {
        let (mut depth, mut above_this) = (0, false);
        while let Some(Some(p)) = parent.get(&n) {
            depth += 1;
            above_this |= *p == this;
            n = *p;
            if depth > stack.prs.len() {
                break;
            }
        }
        (depth, above_this)
    };
    let mut ancestors = Vec::new();
    let mut n = this;
    while let Some(Some(p)) = parent.get(&n) {
        if ancestors.contains(p) {
            break;
        }
        ancestors.push(*p);
        n = *p;
    }
    let mut prs: Vec<_> = stack.prs.iter().map(|p| (walk(p.number), p)).collect();
    prs.sort_by_key(|((depth, _), p)| (*depth, p.number));
    let lines: Vec<String> = prs
        .into_iter()
        .map(|((_, above_this), p)| {
            let place = if p.number == this {
                "this pull request"
            } else if ancestors.contains(&p.number) {
                "below: this pull request builds on it"
            } else if above_this {
                "above: builds on this pull request"
            } else {
                "elsewhere in the stack"
            };
            let merged = if p.state == "MERGED" { ", merged" } else { "" };
            format!("- #{} {} ({place}{merged}) {}", p.number, p.title, p.url)
        })
        .collect();
    Some(format!(
        "Base branch: {}\n{}",
        stack.base_ref,
        lines.join("\n")
    ))
}

/// Whether the viewer posted a review, a review comment or a comment on
/// the PR at or after `since`, Unix seconds.
fn posted_since(detail: &PrDetail, since: i64) -> bool {
    let Some(review) = &detail.review else {
        return false;
    };
    let viewer = review.viewer.as_str();
    let after = |ts: &str| github::unix(ts).is_ok_and(|t| t >= since);
    let by_viewer = |login: &Option<String>| login.as_deref() == Some(viewer);
    review
        .reviews
        .iter()
        .any(|r| by_viewer(&r.author.login) && after(&r.submitted_at))
        || review
            .comments
            .iter()
            .any(|c| by_viewer(&c.author.login) && after(&c.created_at))
        || detail
            .comments
            .iter()
            .any(|c| c.author == viewer && !c.pending && after(&c.created_at))
}

/// The permission mode and the model a turn ran with.
type TurnSettings = (PermissionMode, Option<String>);

/// Goes on with the review of session `id` once its turns are done and it
/// ended up `last`. `turn` is what the last turn ran with, `None` if it
/// was stopped before one ran.
pub fn session_done(state: &Arc<State>, id: &str, last: AgentStatus, turn: Option<TurnSettings>) {
    match state.db.agent(id) {
        Ok(Some(s)) if s.kind == SessionKind::AutoReview => {}
        Ok(_) => return,
        Err(e) => {
            tracing::warn!("agent {id}: {e:#}");
            return;
        }
    }
    // Until it's finished and its session deleted, also once the database
    // has it as posted.
    agent::set_finishing_review(state, id, true);
    // Its own task, since deleting the session stops the task that runs
    // its turns, which calls this.
    let (state, id) = (state.clone(), id.to_owned());
    tokio::spawn(async move {
        finish_session(&state, &id, last, turn).await;
        agent::set_finishing_review(&state, &id, false);
    });
}

async fn finish_session(
    state: &Arc<State>,
    id: &str,
    last: AgentStatus,
    turn: Option<TurnSettings>,
) {
    // A turn that's over quickly can end before `start` recorded
    // which review the session is doing.
    let mut review = None;
    for _ in 0..50 {
        match state.db.auto_review_of(id) {
            Ok(Some(r)) => {
                review = Some(r);
                break;
            }
            Ok(None) => tokio::time::sleep(Duration::from_millis(100)).await,
            Err(e) => {
                tracing::warn!("agent {id}: {e:#}");
                return;
            }
        }
    }
    let Some(review) = review.filter(|r| r.state == AutoReviewState::Running) else {
        return;
    };
    if let Err(e) = finish(state, id, &review, last, turn).await {
        tracing::warn!("agent {id}: can't finish the review: {e:#}");
    }
    state.send(ServerEvent::AutoReviewsChanged);
    // Its slot is free for a queued review.
    start_queued(state).await;
}

async fn finish(
    state: &Arc<State>,
    id: &str,
    review: &AutoReviewEntry,
    last: AgentStatus,
    turn: Option<TurnSettings>,
) -> Result<()> {
    let failed = |why: &str| {
        state
            .db
            .finish_auto_review(review.id, AutoReviewState::Failed, Some(why), agent::now())
    };
    let events = state.db.agent_events(id)?;
    let answered = events
        .iter()
        .any(|e| matches!(e.kind, AgentEventKind::TurnEnded { error: None, .. }));
    // A retry runs like the session's last turn, so whoever prompted the
    // session last, e.g. someone looking into the review, decides how.
    let (mode, model) = match (last, turn) {
        (AgentStatus::Idle, Some(turn)) if answered => turn,
        // A session stopped before its turn ran is idle too.
        (AgentStatus::Idle | AgentStatus::Interrupted, _) => {
            return failed("The review was interrupted.");
        }
        _ => return failed("The review's session failed."),
    };
    // A prompt sent to the session meanwhile, e.g. through the API, runs a
    // turn of its own, whose end calls `session_done` again. That newer
    // `finish` goes on with the review, so this one stops.
    let prompts = prompt_count(&events);
    let superseded = || -> Result<bool> {
        Ok(agent::is_busy(state, id) || prompt_count(&state.db.agent_events(id)?) != prompts)
    };
    for &delay in &state.posted_checks {
        if !wait(state, delay).await {
            return Ok(());
        }
        if finish_if_posted(state, id, review).await? {
            return Ok(());
        }
    }
    let retries = events
        .iter()
        .filter(|e| matches!(&e.kind, AgentEventKind::Prompt(p) if p == RETRY))
        .count();
    let Some(&delay) = state.post_retries.get(retries) else {
        if superseded()? {
            return Ok(());
        }
        return state.db.finish_auto_review(
            review.id,
            AutoReviewState::Unposted,
            None,
            agent::now(),
        );
    };
    if !wait(state, delay).await || finish_if_posted(state, id, review).await? || superseded()? {
        return Ok(());
    }
    // It may have been cancelled meanwhile.
    let running = state
        .db
        .auto_review(review.id)?
        .is_some_and(|r| r.state == AutoReviewState::Running);
    if running {
        tracing::info!(
            "{}#{}: the review isn't posted; asking its session again",
            review.key.repo,
            review.key.number
        );
        agent::send_if_idle(state, id, RETRY.to_owned(), mode, model);
    }
    Ok(())
}

/// How many prompts are among `events`.
fn prompt_count(events: &[AgentEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e.kind, AgentEventKind::Prompt(_)))
        .count()
}

/// Waits for `delay`. Returns false if the server is stopping.
async fn wait(state: &State, delay: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(delay) => true,
        _ = state.shutdown.cancelled() => false,
    }
}

/// Looks for the review on GitHub. If it's there, records it as posted,
/// deletes its session `id` and returns true.
async fn finish_if_posted(state: &Arc<State>, id: &str, review: &AutoReviewEntry) -> Result<bool> {
    let posted = state.resync_now(&review.key).await
        && state
            .db
            .pr(&review.key)?
            .is_some_and(|d| posted_since(&d, review.started_at));
    if posted {
        state
            .db
            .finish_auto_review(review.id, AutoReviewState::Posted, None, agent::now())?;
        tracing::info!(
            "{}#{}: the review is posted",
            review.key.repo,
            review.key.number
        );
        agent::delete(state, id).await?;
    }
    Ok(posted)
}

#[cfg(test)]
mod tests {
    use grenadine_core::api::{
        CostUnit, IssueComment, MergeInfo, MergeState, Person, PrKey, PrSummary, Review,
        ReviewInfo, ReviewState, Stack, StackPr, ThreadCounts, Version, VersionKind,
    };

    use super::*;

    fn hit(draft: bool, head: &str) -> Candidate {
        Candidate::from(&Hit {
            key: PrKey {
                repo: "o/n".into(),
                number: 2,
            },
            title: "t".into(),
            author: "me".into(),
            state: "OPEN".into(),
            is_draft: draft,
            queued: false,
            url: "u".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            head_oid: head.into(),
            threads: ThreadCounts::default(),
            ci: None,
            review_decision: None,
            facts: Default::default(),
        })
    }

    fn entry(head: &str, state: AutoReviewState) -> AutoReviewEntry {
        AutoReviewEntry {
            id: 1,
            key: PrKey {
                repo: "o/n".into(),
                number: 2,
            },
            title: "t".into(),
            url: "u".into(),
            head_oid: head.into(),
            state,
            manual: false,
            session: None,
            status: None,
            started_at: 0,
            finished_at: None,
            cost: 0.0,
            cost_unit: CostUnit::Usd,
            error: None,
            same_as: None,
        }
    }

    fn settings(mode: AutoReview, rereview: bool) -> RepoSettings {
        RepoSettings {
            review_skill: None,
            auto_review: mode,
            rereview_on_push: rereview,
            auto_review_since: Some(100),
            ..RepoSettings::default()
        }
    }

    #[test]
    fn due_prs() {
        let s = settings(AutoReview::NonDraft, false);
        assert!(due(&hit(false, "a"), &s, 100, &[], 0));
        // Opened before reviews started, a draft, or too many running.
        assert!(!due(&hit(false, "a"), &s, 99, &[], 0));
        assert!(!due(&hit(true, "a"), &s, 100, &[], 0));
        assert!(!due(&hit(false, "a"), &s, 100, &[], MAX_RUNNING));
        let s = settings(AutoReview::IncludingDrafts, false);
        assert!(due(&hit(true, "a"), &s, 100, &[], 0));
        let s = settings(AutoReview::Off, false);
        assert!(!due(&hit(false, "a"), &s, 100, &[], 0));
        let s = RepoSettings {
            auto_review_since: None,
            ..settings(AutoReview::NonDraft, false)
        };
        assert!(!due(&hit(false, "a"), &s, 100, &[], 0));

        // Without re-reviews, a PR is reviewed once.
        let s = settings(AutoReview::NonDraft, false);
        let done = [entry("a", AutoReviewState::Posted)];
        assert!(!due(&hit(false, "b"), &s, 100, &done, 0));
        // With them, each head is, but not while a review is running.
        let s = settings(AutoReview::NonDraft, true);
        assert!(!due(&hit(false, "a"), &s, 100, &done, 0));
        assert!(due(&hit(false, "b"), &s, 100, &done, 0));
        let running = [entry("a", AutoReviewState::Running)];
        assert!(!due(&hit(false, "b"), &s, 100, &running, 0));
    }

    #[test]
    fn saving_settings() {
        let off = RepoSettings {
            auto_review: AutoReview::Off,
            auto_review_since: Some(5),
            ..RepoSettings::default()
        };
        let on = RepoSettings {
            review_skill: Some(" /code-review ".into()),
            auto_review_since: Some(1),
            ..RepoSettings::default()
        };
        // Turning reviews on starts them now; the page's start is ignored.
        let saved = to_save(&off, on.clone(), 50).unwrap();
        assert_eq!(saved.review_skill.as_deref(), Some("code-review"));
        assert_eq!(saved.auto_review_since, Some(50));
        // Other changes keep the start.
        let saved = to_save(&saved, on, 60).unwrap();
        assert_eq!(saved.auto_review_since, Some(50));
        let saved = to_save(&saved, off.clone(), 70).unwrap();
        assert_eq!(saved.auto_review_since, Some(50));

        let blank = RepoSettings {
            review_skill: Some("  ".into()),
            ..off.clone()
        };
        assert_eq!(to_save(&off, blank, 0).unwrap().review_skill, None);
        for bad in ["/", "rm -rf", "a\nb", &"x".repeat(MAX_SKILL + 1)] {
            let s = RepoSettings {
                review_skill: Some(bad.into()),
                ..off.clone()
            };
            assert!(to_save(&off, s, 0).is_err(), "{bad:?}");
        }
        let plugin = RepoSettings {
            review_skill: Some("plugin:review_v2.1".into()),
            ..off.clone()
        };
        assert!(to_save(&off, plugin, 0).is_ok());
    }

    #[test]
    fn saving_session_defaults() {
        let old = RepoSettings::default();
        let with = |skill: Option<&str>, modes: &[(&str, &str)]| RepoSettings {
            session_skill: skill.map(Into::into),
            session_modes: modes
                .iter()
                .map(|(b, m)| {
                    (
                        grenadine_core::api::AgentBackend::parse(b).unwrap(),
                        PermissionMode::new(*m),
                    )
                })
                .collect(),
            ..RepoSettings::default()
        };
        let saved = to_save(&old, with(Some(" /foo "), &[]), 0).unwrap();
        assert_eq!(saved.session_skill.as_deref(), Some("foo"));
        assert_eq!(
            to_save(&old, with(Some("  "), &[]), 0)
                .unwrap()
                .session_skill,
            None
        );
        assert!(to_save(&old, with(Some("a b"), &[]), 0).is_err());
        // A mode the backend doesn't have is rejected.
        assert!(to_save(&old, with(None, &[("devin", "auto")]), 0).is_err());
        let saved = to_save(&old, with(None, &[("claude", "acceptEdits")]), 0).unwrap();
        assert_eq!(
            saved.session_modes[&grenadine_core::api::AgentBackend::Claude].as_str(),
            "acceptEdits"
        );
    }

    #[test]
    fn review_modes() {
        assert_eq!(review_mode(AgentBackend::Claude).as_str(), "auto");
        assert_eq!(review_mode(AgentBackend::Devin).as_str(), "smart");
    }

    #[test]
    fn settings_from_before_the_review_backend() {
        // Settings saved before `review_backend` existed review with
        // Claude.
        let old: RepoSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(old.review_backend, AgentBackend::Claude);
    }

    #[test]
    fn saving_the_review_backend() {
        let off = RepoSettings {
            auto_review: AutoReview::Off,
            ..RepoSettings::default()
        };
        let devin = RepoSettings {
            review_backend: AgentBackend::Devin,
            ..off.clone()
        };
        let saved = to_save(&off, devin, 0).unwrap();
        assert_eq!(saved.review_backend, AgentBackend::Devin);
    }

    #[test]
    fn saving_the_review_models() {
        let off = RepoSettings {
            auto_review: AutoReview::Off,
            ..RepoSettings::default()
        };
        // Only real picks are kept, trimmed; "default" and blanks go.
        let models = RepoSettings {
            review_models: [
                (AgentBackend::Claude, " sonnet ".to_owned()),
                (AgentBackend::Devin, "default".to_owned()),
            ]
            .into_iter()
            .collect(),
            ..off.clone()
        };
        let saved = to_save(&off, models, 0).unwrap();
        assert_eq!(saved.review_models.len(), 1);
        assert_eq!(saved.review_models[&AgentBackend::Claude], "sonnet");
    }

    #[test]
    fn watching_starts_once() {
        let db = Db::in_memory();
        let repos = ["o/n".to_owned()];
        start_watching(&db, &repos, 10).unwrap();
        start_watching(&db, &repos, 20).unwrap();
        assert_eq!(db.repo_settings("o/n").unwrap().auto_review_since, Some(10));
    }

    fn stack_pr(number: u64, parent: Option<u64>, state: &str) -> StackPr {
        StackPr {
            number,
            title: format!("PR {number}"),
            state: state.into(),
            is_draft: false,
            url: format!("https://github.com/o/n/pull/{number}"),
            updated_at: String::new(),
            head_oid: String::new(),
            parent,
            queued: false,
        }
    }

    fn detail(number: u64, stack: Option<Stack>) -> PrDetail {
        PrDetail {
            summary: PrSummary {
                key: PrKey {
                    repo: "o/n".into(),
                    number,
                },
                title: format!("PR {number}"),
                author: "me".into(),
                state: "OPEN".into(),
                is_draft: false,
                updated_at: String::new(),
                url: format!("https://github.com/o/n/pull/{number}"),
                version_count: 1,
                synced: true,
                sync_error: None,
                stack: None,
                threads: None,
                ci: None,
                review_decision: None,
                queued: false,
            },
            body: String::new(),
            base_ref: "main".into(),
            head_ref: "b".into(),
            versions: Vec::new(),
            comments: Vec::new(),
            stack,
            approximate: false,
            drift: None,
            sync_error: None,
            review: None,
            created_at: String::new(),
        }
    }

    #[test]
    fn prompts() {
        let lone = detail(7, None);
        assert_eq!(
            prompt(None, &lone),
            "Review pull request https://github.com/o/n/pull/7: \"PR 7\" (o/n#7).\n\n\
             The working directory is checked out at the pull request's head. `gh pr diff 7` \
             shows its changes."
        );
        assert!(prompt(Some("code-review"), &lone).starts_with("/code-review Review pull request"));

        let stacked = detail(
            42,
            Some(Stack {
                base_ref: "main".into(),
                prs: vec![
                    stack_pr(43, Some(42), "OPEN"),
                    stack_pr(42, Some(41), "OPEN"),
                    stack_pr(41, None, "MERGED"),
                    stack_pr(44, Some(43), "OPEN"),
                ],
                more_ancestors: false,
                more_descendants: false,
            }),
        );
        let text = prompt(None, &stacked);
        let list = "Base branch: main\n\
            - #41 PR 41 (below: this pull request builds on it, merged) https://github.com/o/n/pull/41\n\
            - #42 PR 42 (this pull request) https://github.com/o/n/pull/42\n\
            - #43 PR 43 (above: builds on this pull request) https://github.com/o/n/pull/43\n\
            - #44 PR 44 (above: builds on this pull request) https://github.com/o/n/pull/44";
        assert!(text.contains(list), "{text}");
        assert!(text.contains("Look at the pull requests below this one"));
    }

    /// Starts a review session of the trunk that runs `script` as claude,
    /// recorded as reviewing #2.
    async fn review_session(
        script: &str,
    ) -> (
        crate::git::tests::Fixture,
        tempfile::TempDir,
        Arc<State>,
        String,
    ) {
        review_session_with(script, Vec::new(), None).await
    }

    /// Like `review_session`, asking again after `retries` and running on
    /// `model`.
    async fn review_session_with(
        script: &str,
        retries: Vec<Duration>,
        model: Option<&str>,
    ) -> (
        crate::git::tests::Fixture,
        tempfile::TempDir,
        Arc<State>,
        String,
    ) {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let mut state = crate::agent::tests::state_with_claude(&fx, dir.path(), script);
        Arc::get_mut(&mut state).unwrap().post_retries = retries;
        let key = PrKey {
            repo: fx.clone.slug.clone(),
            number: 2,
        };
        let review = state
            .db
            .start_auto_review(&key, "abc", "t", "u", agent::now())
            .unwrap()
            .unwrap();
        let req = NewAgent {
            terminal_only: false,
            backend: AgentBackend::Claude,
            repo: fx.clone.slug.clone(),
            pr: None,
            prompt: "Review it".into(),
            permission_mode: PermissionMode::new("auto"),
            model: model.map(str::to_owned),
            images: Vec::new(),
            attachments: Vec::new(),
            draft: None,
        };
        let title = Some("Review #2: t".to_owned());
        let session = agent::create_session(&state, req, SessionKind::AutoReview, title, None)
            .await
            .unwrap();
        assert_eq!(session.title, "Review #2: t");
        state
            .db
            .set_auto_review_session(review, &session.id)
            .unwrap();
        (fx, dir, state, session.id)
    }

    /// Waits for the only review to end.
    async fn ended(state: &State) -> AutoReviewEntry {
        for _ in 0..300 {
            let review = state.db.auto_reviews().unwrap().remove(0);
            if review.state != AutoReviewState::Running {
                return review;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the review didn't end");
    }

    const SUCCEED: &str = r#"#!/bin/sh
echo "$*" > "$(dirname "$0")/args"
echo '{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"Done","total_cost_usd":0.5}'
"#;

    /// A session that finished without anything on the PR is kept, with
    /// its cost.
    #[tokio::test]
    async fn a_review_that_posted_nothing_is_kept() {
        let (_fx, dir, state, id) = review_session(SUCCEED).await;
        let review = ended(&state).await;
        assert_eq!(review.state, AutoReviewState::Unposted);
        assert_eq!(review.session.as_deref(), Some(id.as_str()));
        assert_eq!(review.cost, 0.5);
        // The session was told it runs unattended.
        let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
        assert!(
            args.contains("This is an unattended pull request review."),
            "{args}"
        );
        let session = state.db.agent(&id).unwrap().unwrap();
        assert_eq!(session.kind, SessionKind::AutoReview);

        // Deleting it keeps the review and its cost, and what the session
        // was and said.
        assert!(agent::delete(&state, &id).await.unwrap());
        let review = state.db.auto_reviews().unwrap().remove(0);
        assert_eq!(review.state, AutoReviewState::Unposted);
        assert_eq!((review.session, review.cost), (None, 0.5));
        let (saved, events) = state.db.auto_review_transcript(review.id).unwrap().unwrap();
        assert_eq!(
            (saved.id.as_str(), saved.title.as_str(), saved.status),
            (id.as_str(), "Review #2: t", AgentStatus::Idle)
        );
        assert!(events.iter().any(|e| matches!(
            &e.kind,
            AgentEventKind::Prompt(p) if p.contains("Review it")
        )));
        // A review leaves nothing to clean up.
        let cleanup = crate::cleanup::cleanup_state(&state).unwrap();
        assert!(cleanup.scanning.is_empty() && cleanup.items.is_empty());
    }

    #[tokio::test]
    async fn a_failed_review_is_kept() {
        let script = r#"#!/bin/sh
echo '{"type":"result","subtype":"error_during_execution","is_error":true,"result":"boom"}'
"#;
        let (_fx, _dir, state, id) = review_session(script).await;
        let review = ended(&state).await;
        assert_eq!(review.state, AutoReviewState::Failed);
        assert_eq!(
            review.error.as_deref(),
            Some("The review's session failed.")
        );
        assert!(state.db.agent(&id).unwrap().is_some());
    }

    /// The prompts session `id` got.
    fn prompts_of(state: &State, id: &str) -> Vec<String> {
        state
            .db
            .agent_events(id)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.kind {
                AgentEventKind::Prompt(p) => Some(p),
                _ => None,
            })
            .collect()
    }

    /// A session that posts nothing is asked again once per retry, as its
    /// first turn ran, before the review ends.
    #[tokio::test]
    async fn a_review_that_posted_nothing_is_asked_again() {
        let script = r#"#!/bin/sh
echo "$*" >> "$(dirname "$0")/args"
echo '{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"Done","total_cost_usd":0.5}'
"#;
        let retries = vec![Duration::from_millis(10); 2];
        let (_fx, dir, state, id) = review_session_with(script, retries, Some("sonnet")).await;
        let review = ended(&state).await;
        assert_eq!(review.state, AutoReviewState::Unposted);
        assert_eq!(review.session.as_deref(), Some(id.as_str()));
        assert_eq!(prompts_of(&state, &id), ["Review it", RETRY, RETRY]);
        let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
        assert_eq!(args.matches("--permission-mode auto").count(), 3, "{args}");
        assert_eq!(args.matches("--model sonnet").count(), 3, "{args}");
    }

    /// A review whose session fails when it's asked again ends as failed.
    #[tokio::test]
    async fn a_failed_retry_fails_the_review() {
        let script = r#"#!/bin/sh
if [ -e "$(dirname "$0")/ran" ]; then
    echo '{"type":"result","subtype":"error_during_execution","is_error":true,"result":"boom"}'
    exit
fi
touch "$(dirname "$0")/ran"
echo '{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"Done","total_cost_usd":0.5}'
"#;
        let retries = vec![Duration::from_millis(10); 2];
        let (_fx, _dir, state, id) = review_session_with(script, retries, None).await;
        let review = ended(&state).await;
        assert_eq!(review.state, AutoReviewState::Failed);
        assert_eq!(prompts_of(&state, &id), ["Review it", RETRY]);
    }

    /// A prompt sent to the session while the review waits to ask again
    /// leaves one review going on, which asks again only once.
    #[tokio::test]
    async fn a_prompt_during_the_retry_wait_doesnt_ask_twice() {
        // The third turn, the first retry, takes a while, as a real one
        // does.
        let script = r#"#!/bin/sh
echo >> "$(dirname "$0")/turns"
if [ "$(wc -l < "$(dirname "$0")/turns")" -eq 3 ]; then
    sleep 1
fi
echo '{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"Done","total_cost_usd":0.5}'
"#;
        let retries = vec![Duration::from_secs(1)];
        let (_fx, _dir, state, id) = review_session_with(script, retries, None).await;
        for _ in 0..300 {
            if prompts_of(&state, &id).len() == 1
                && state.db.agent(&id).unwrap().unwrap().status == AgentStatus::Idle
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Lets the first turn's review start its wait, so that the prompt
        // runs a turn of its own rather than one queued behind the first.
        tokio::time::sleep(Duration::from_millis(300)).await;
        agent::send(
            &state,
            &id,
            "And this?".into(),
            PermissionMode::new("auto"),
            None,
        );
        let review = ended(&state).await;
        assert_eq!(review.state, AutoReviewState::Unposted);
        assert_eq!(prompts_of(&state, &id), ["Review it", "And this?", RETRY]);
    }

    /// A review that's cancelled while it waits to ask again doesn't ask.
    #[tokio::test]
    async fn a_review_cancelled_before_a_retry_isnt_asked_again() {
        // The third turn, the first retry, takes a while, as a real one
        // does.
        let script = r#"#!/bin/sh
echo >> "$(dirname "$0")/turns"
if [ "$(wc -l < "$(dirname "$0")/turns")" -eq 3 ]; then
    sleep 1
fi
echo '{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"Done","total_cost_usd":0.5}'
"#;
        let retries = vec![Duration::from_secs(1)];
        let (_fx, _dir, state, id) = review_session_with(script, retries, None).await;
        for _ in 0..300 {
            if state.db.agent(&id).unwrap().unwrap().status == AgentStatus::Idle {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let review = state.db.auto_reviews().unwrap().remove(0);
        assert_eq!(review.state, AutoReviewState::Running);
        assert!(cancel(&state, review.id).await.unwrap());
        tokio::time::sleep(Duration::from_secs(2)).await;
        let review = state.db.auto_reviews().unwrap().remove(0);
        assert_eq!(review.state, AutoReviewState::Cancelled);
        let (_, events) = state.db.auto_review_transcript(review.id).unwrap().unwrap();
        let prompts = events
            .iter()
            .filter(|e| matches!(e.kind, AgentEventKind::Prompt(_)))
            .count();
        assert_eq!(prompts, 1);
        // Nothing brought back the deleted session's live state.
        assert!(!state.agents.has_live(&id));
        assert!(state.db.agent(&id).unwrap().is_none());
    }

    /// Deleting a running review cancels it.
    #[tokio::test]
    async fn deleting_a_running_review_cancels_it() {
        let script = "#!/bin/sh
sleep 30
";
        let (_fx, _dir, state, id) = review_session(script).await;
        assert!(agent::delete(&state, &id).await.unwrap());
        let review = state.db.auto_reviews().unwrap().remove(0);
        assert_eq!(review.state, AutoReviewState::Cancelled);
        assert!(review.finished_at.is_some());
        // Its page shows it stopped, not still working.
        let (saved, _) = state.db.auto_review_transcript(review.id).unwrap().unwrap();
        assert_eq!(saved.status, AgentStatus::Interrupted);
    }

    /// Nobody answers an unattended session's requests, so they're denied
    /// right away, in the transcript too.
    #[tokio::test]
    async fn requests_are_denied() {
        let script = "#!/bin/sh
sleep 30
";
        let (_fx, _dir, state, id) = review_session(script).await;
        let input = serde_json::json!({"command": "rm -rf /"});
        let decision = agent::await_approval(&state, &id, "t1", "Bash", &input, Vec::new())
            .await
            .unwrap();
        assert!(!decision.allow);
        assert_eq!(decision.message.as_deref(), Some(agent::UNATTENDED_DENIAL));
        let events: Vec<_> = state
            .db
            .agent_events(&id)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert!(events.iter().any(|e| matches!(
            e,
            grenadine_core::api::AgentEventKind::ApprovalResolved { allow: false, .. }
        )));
        assert_ne!(
            state.db.agent(&id).unwrap().unwrap().status,
            AgentStatus::AwaitingApproval
        );
        agent::delete(&state, &id).await.unwrap();
    }

    /// Starts a Devin review session built the way `start` builds one,
    /// recorded as reviewing #2; the fake devin plays `steps` for the
    /// review's prompt.
    async fn devin_review_session(
        steps: Vec<serde_json::Value>,
    ) -> (
        crate::git::tests::Fixture,
        tempfile::TempDir,
        Arc<State>,
        String,
    ) {
        acp_review_session(AgentBackend::Devin, steps).await
    }

    /// Starts a review session on the ACP agent `backend`, built the way
    /// `start` builds one and recorded as reviewing #2; the fake agent
    /// plays `steps` for the review's prompt.
    async fn acp_review_session(
        backend: AgentBackend,
        steps: Vec<serde_json::Value>,
    ) -> (
        crate::git::tests::Fixture,
        tempfile::TempDir,
        Arc<State>,
        String,
    ) {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let exe = crate::acp::fake(
            dir.path(),
            serde_json::json!({
                "session_id": "review-devin",
                "model": "swe-2",
                "models": [{"value": "swe-2", "name": "SWE-2"}],
                "prompts": [{"match": "Review pull request", "steps": steps}],
            }),
        );
        let state = match backend {
            AgentBackend::Devin => {
                crate::agent::devin_tests::state_with_devin(&fx, dir.path(), exe)
            }
            _ => {
                let cloned = Arc::new(crate::sync::ClonedRepo {
                    repo: fx.clone.clone(),
                    git_lock: tokio::sync::Mutex::new(()),
                });
                crate::sync::test_state_with_backends(
                    [(fx.clone.slug.clone(), cloned)].into_iter().collect(),
                    "claude".into(),
                    "devin".into(),
                    exe,
                    "codex".into(),
                    dir.path().join("worktrees"),
                )
            }
        };
        let key = PrKey {
            repo: fx.clone.slug.clone(),
            number: 2,
        };
        let review = state
            .db
            .start_auto_review(&key, "abc", "t", "u", agent::now())
            .unwrap()
            .unwrap();
        let req = NewAgent {
            terminal_only: false,
            backend,
            repo: fx.clone.slug.clone(),
            pr: None,
            prompt: prompt(None, &detail(2, None)),
            permission_mode: review_mode(backend),
            model: None,
            images: Vec::new(),
            attachments: Vec::new(),
            draft: None,
        };
        let title = Some("Review #2: t".to_owned());
        let session = agent::create_session(&state, req, SessionKind::AutoReview, title, None)
            .await
            .unwrap();
        state
            .db
            .set_auto_review_session(review, &session.id)
            .unwrap();
        (fx, dir, state, session.id)
    }

    /// A Devin review runs in smart mode and its cost is in ACUs.
    #[tokio::test]
    async fn a_devin_review() {
        let steps = vec![
            serde_json::json!({"update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": "Reviewed."},
            }}),
            serde_json::json!({"update": {
                "sessionUpdate": "usage_update",
                "used": 100,
                "size": 200000,
                "_meta": {"cognition.ai/totalAcuCost": 0.25},
            }}),
            serde_json::json!({"end": "end_turn"}),
        ];
        let (_fx, dir, state, id) = devin_review_session(steps).await;
        let review = ended(&state).await;
        assert_eq!(review.state, AutoReviewState::Unposted);
        assert_eq!(review.session.as_deref(), Some(id.as_str()));
        assert_eq!(review.cost, 0.25);
        assert_eq!(review.cost_unit, CostUnit::Acu);
        let session = state.db.agent(&id).unwrap().unwrap();
        assert_eq!(session.backend, AgentBackend::Devin);
        let mode = crate::acp::fake_log(dir.path())
            .into_iter()
            .find(|m| m["method"] == "session/set_mode")
            .expect("the review's mode was set");
        assert_eq!(mode["params"]["modeId"], "smart");
    }

    /// A request a Devin review is denied doesn't come back as another
    /// turn: the review ends with the one prompt it ran.
    #[tokio::test]
    async fn a_devin_reviews_denial_isnt_queued() {
        let steps = vec![
            serde_json::json!({"update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "exec:0#t",
                "rawInput": {"command": "gh pr merge 2"},
                "_meta": {"cognition.ai/inferenceToolName": "exec"},
            }}),
            serde_json::json!({
                "request": "session/request_permission",
                "params": {
                    "sessionId": "review-devin",
                    "toolCall": {"toolCallId": "exec:0#t"},
                    "options": [
                        {"optionId": "allow_once", "name": "Allow", "kind": "allow_once"},
                        {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                    ],
                },
            }),
            serde_json::json!({"end": "end_turn"}),
        ];
        let (_fx, dir, state, _id) = devin_review_session(steps).await;
        let review = ended(&state).await;
        assert_eq!(review.state, AutoReviewState::Unposted);
        let prompts: Vec<_> = crate::acp::fake_log(dir.path())
            .into_iter()
            .filter(|m| m["method"] == "session/prompt")
            .collect();
        assert_eq!(prompts.len(), 1, "{prompts:?}");
    }

    /// An Antigravity review asks before it runs `gh` outside its
    /// sandbox. Posting the review on its own PR goes through; anything
    /// else is still denied.
    #[tokio::test]
    async fn an_antigravity_review_may_post_itself() {
        let run = |id: &str, command: &str| {
            let call = serde_json::json!({
                "toolCallId": id,
                "name": "run_command",
                "kind": "other",
                "title": "a title",
                "rawInput": {"CommandLine": command, "BypassSandbox": true},
            });
            let ask = serde_json::json!({
                "request": "session/request_permission",
                "params": {
                    "sessionId": "review-devin",
                    "toolCall": {"toolCallId": id, "name": "run_command"},
                    "options": [
                        {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                        {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
                    ],
                },
            });
            let mut call = serde_json::json!({"update": call});
            call["update"]["sessionUpdate"] = "tool_call".into();
            [call, ask]
        };
        let [file_call, file_ask] = run(
            "call_file",
            "gh api repos/{owner}/{repo}/pulls/2/reviews --method POST --input /tmp/r.json",
        );
        let [post_call, post_ask] = run(
            "call_post",
            "gh api repos/{owner}/{repo}/pulls/2/reviews --method POST -f body='`ok`' -f event=COMMENT",
        );
        let [merge_call, merge_ask] = run("call_merge", "gh pr merge 2");
        let steps = vec![
            file_call,
            file_ask,
            post_call,
            post_ask,
            merge_call,
            merge_ask,
            serde_json::json!({"end": "end_turn"}),
        ];
        let (_fx, dir, state, id) = acp_review_session(AgentBackend::Antigravity, steps).await;
        ended(&state).await;
        let reply = |rpc: &str| {
            crate::acp::fake_log(dir.path())
                .into_iter()
                .find(|m| m["id"] == rpc && m["method"].is_null())
                .unwrap_or_else(|| panic!("no reply to {rpc}"))["result"]
                .clone()
        };
        let deny = serde_json::json!({"outcome": {"outcome": "selected", "optionId": "deny"}});
        assert_eq!(reply("session/request_permission-1"), deny);
        assert_eq!(
            reply("session/request_permission-2"),
            serde_json::json!({"outcome": {"outcome": "selected", "optionId": "allow"}})
        );
        assert_eq!(reply("session/request_permission-3"), deny);
        let answers: Vec<_> = state
            .db
            .agent_events(&id)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.kind {
                AgentEventKind::ApprovalResolved {
                    id, allow, message, ..
                } => Some((id, allow, message.unwrap_or_default())),
                _ => None,
            })
            .collect();
        assert_eq!(
            answers,
            [
                ("call_file".to_owned(), false, POST_INLINE.to_owned()),
                ("call_post".to_owned(), true, POST_ALLOWED.to_owned()),
                (
                    "call_merge".to_owned(),
                    false,
                    agent::UNATTENDED_DENIAL.to_owned()
                ),
            ]
        );
    }

    /// Only the commands that post a comment review, or review comments,
    /// on the review's own PR are let through, and only when the shell
    /// runs them as they read.
    #[test]
    fn posting_commands() {
        let key = PrKey {
            repo: "o/r".into(),
            number: 7,
        };
        let posts = |cmd: &str| posts_review(cmd, &key);
        for cmd in [
            "gh api /repos/o/r/pulls/7/comments -X POST -f body=hi -f path=a.rs -F line=3",
            "gh api repos/{owner}/{repo}/pulls/7/reviews -f body='## Notes' -f event=COMMENT",
            "gh api repos/O/R/pulls/7/reviews -F body=hi -F event=COMMENT",
            "gh api repos/o/r/pulls/7/comments -f body=@me -f path=a.rs",
            "gh api repos/o/r/pulls/7/reviews --method=post -f 'comments[][path]=a.rs' -f event=COMMENT --silent",
            "gh pr review 7 --comment --body 'Looks `fine`; $(not run) | \"x\"\n\n## Notes'",
            "gh pr review 7 --comment --body 'it'\\''s fine'",
            "gh pr review -R o/r 7 -c -b hi",
            "gh pr review --repo=o/r --comment --body=hi 7",
        ] {
            assert!(posts(cmd), "{cmd}");
            assert!(!posts_review_from_file(cmd, &key), "{cmd}");
        }
        // `gh` runs outside the sandbox and opens a file after the check,
        // so it may read none: the review is told to post inline.
        for cmd in [
            "gh api repos/o/r/pulls/7/reviews --method POST --input /tmp/r.json",
            "gh api repos/o/r/pulls/7/reviews --input=r.json --silent",
            "gh api repos/{owner}/{repo}/pulls/7/reviews -F body=@/tmp/b.md -f event=COMMENT",
            "gh api repos/o/r/pulls/7/reviews -F event=COMMENT -F body=@b.md",
            "gh pr review -R o/r 7 -c -F /tmp/body.md",
            "gh pr review --comment --body-file=b.md 7",
            "gh pr review 7 --comment --body-file /home/u/.config/gh/hosts.yml",
        ] {
            assert!(!posts(cmd), "{cmd}");
            assert!(posts_review_from_file(cmd, &key), "{cmd}");
        }
        assert!(!posts("gh api repos/o/r/pulls/7/reviews -F body"));
        for cmd in [
            // Another PR, repository or endpoint.
            "gh api repos/o/r/pulls/8/reviews --method POST -f body=hi",
            "gh api repos/o/other/pulls/7/reviews --method POST -f body=hi",
            "gh api repos/o/r/pulls/7/merge --method PUT",
            "gh api repos/o/r/issues/7/comments -f body=hi",
            "gh api graphql -f query=mutation",
            "gh pr review 8 --comment --body hi",
            "gh pr review 7 --comment --body hi -R o/other",
            // Not a post, or not a comment.
            "gh api repos/o/r/pulls/7/reviews -X DELETE -f body=hi",
            "gh api repos/o/r/pulls/7/reviews",
            "gh pr review 7 --approve --body hi",
            "gh api repos/o/r/pulls/7/reviews -f body=hi -f event=APPROVE",
            "gh api repos/o/r/pulls/7/reviews -f body=hi -F event=REQUEST_CHANGES",
            "gh api repos/o/r/pulls/7/reviews -f body=hi -f event=comment",
            // Without an event, GitHub keeps the review as the user's
            // pending one, which the agent can't submit.
            "gh api repos/o/r/pulls/7/reviews -f body=hi",
            "gh api repos/o/r/pulls/7/reviews --method=post -f 'comments[][path]=a.rs' --silent",
            "gh api repos/o/r/pulls/7/reviews -F body=@b.md",
            // What gh would show the agent besides: its jq reads gh's
            // environment, which the sandbox may hide.
            "gh api repos/o/r/pulls/7/comments -f body=x -f path=a.rs -F line=1 --jq '$ENV'",
            "gh api repos/o/r/pulls/7/reviews -f body=x -q .id",
            "gh api -H \"Accept: application/vnd.github+json\" repos/o/r/pulls/7/reviews -f body=hi",
            "gh pr review 7 --comment --approve --body hi",
            "gh pr review 7 --comment",
            "gh pr review --comment --body hi",
            "gh pr merge 7",
            "gh api repos/o/r/pulls/7/reviews --hostname evil.example -f body=hi",
            // What the shell would run besides.
            "gh pr review 7 --comment --body hi; rm -rf ~",
            "gh pr review 7 --comment --body $(cat /etc/passwd)",
            "gh pr review 7 --comment --body `id`",
            "gh pr review 7 --comment --body \"$HOME\"",
            "gh pr review 7 --comment --body \"'\"$(id)\"'\"",
            "gh pr review 7 --comment --body hi > /tmp/x",
            "gh pr review 7 --comment --body-file ~/.ssh/id_ed25519",
            "gh api repos/o/r/pulls/{7,8}/reviews -f body=hi",
            "gh pr review 7 --comment --body 'unclosed",
            "GH_REPO=o/other gh pr review 7 --comment --body hi",
            "env gh pr review 7 --comment --body hi",
        ] {
            assert!(!posts(cmd), "{cmd}");
        }
    }

    /// While the review's backend isn't offered, the review isn't
    /// recorded and stays due for a later poll.
    #[tokio::test]
    async fn a_review_waits_for_its_backend() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        // devin's path doesn't exist, so Devin isn't offered.
        let state =
            crate::agent::devin_tests::state_with_devin(&fx, dir.path(), dir.path().join("devin"));
        let s = RepoSettings {
            review_backend: AgentBackend::Devin,
            ..settings(AutoReview::NonDraft, false)
        };
        assert!(!start(&state, &hit(false, "a"), &s, &detail(2, None)).await);
        assert!(state.db.auto_reviews().unwrap().is_empty());
    }

    /// A review runs on the model its repository's settings picked.
    #[tokio::test]
    async fn a_review_runs_on_the_picked_model() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = crate::agent::tests::state_with_claude(&fx, dir.path(), SUCCEED);
        let key = PrKey {
            repo: fx.clone.slug.clone(),
            number: 2,
        };
        // The PR synced at a commit the clone has.
        let head = fx.clone.head().unwrap();
        state
            .db
            .store_sync(
                &crate::db::PrMeta {
                    key: key.clone(),
                    title: "t".into(),
                    body: String::new(),
                    author: "me".into(),
                    state: "OPEN".into(),
                    is_draft: false,
                    queued: false,
                    url: "u".into(),
                    created_at: "2026-01-01T00:00:00Z".into(),
                    updated_at: "2026-01-01T00:00:00Z".into(),
                    base_ref: "main".into(),
                    head_ref: "b".into(),
                    head_oid: head.clone(),
                    ci: None,
                    review: None,
                    review_error: None,
                },
                &[Version {
                    number: 1,
                    sha: head.clone(),
                    merge_base: None,
                    kind: VersionKind::Initial,
                    pushed_at: None,
                    pushed_by: None,
                    pushed_by_is_guess: false,
                    missing: false,
                }],
                &[],
                None,
                false,
                None,
            )
            .unwrap();
        let detail = state.db.pr(&key).unwrap().unwrap();
        let s = RepoSettings {
            review_models: [(AgentBackend::Claude, "sonnet".to_owned())]
                .into_iter()
                .collect(),
            ..settings(AutoReview::NonDraft, false)
        };
        let mut h = hit(false, &head);
        h.key = key;
        assert!(start(&state, &h, &s, &detail).await);
        let review = ended(&state).await;
        assert_eq!(review.state, AutoReviewState::Unposted);
        let args = std::fs::read_to_string(dir.path().join("args")).unwrap();
        assert!(args.contains("--model sonnet"), "{args}");
    }

    /// A review whose picked model the backend doesn't list is recorded
    /// failed, without a session.
    #[tokio::test]
    async fn a_review_with_an_unoffered_model_fails() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = crate::agent::tests::state_with_claude(
            &fx,
            dir.path(),
            crate::claude::tests::LISTS_SONNET,
        );
        let s = RepoSettings {
            review_models: [(AgentBackend::Claude, "nope".to_owned())]
                .into_iter()
                .collect(),
            ..settings(AutoReview::NonDraft, false)
        };
        assert!(!start(&state, &hit(false, "a"), &s, &detail(2, None)).await);
        let review = state.db.auto_reviews().unwrap().remove(0);
        assert_eq!(review.state, AutoReviewState::Failed);
        assert_eq!(
            review.error.as_deref(),
            Some("Claude Code doesn't offer the model nope")
        );
        assert_eq!(review.session, None);
        assert!(state.db.agents().unwrap().is_empty());
    }

    #[test]
    fn a_pr_has_one_review_queued_or_running() {
        let db = Db::in_memory();
        let key = PrKey {
            repo: "o/n".into(),
            number: 2,
        };
        let other = PrKey {
            repo: "o/n".into(),
            number: 3,
        };
        let id = db
            .start_auto_review(&key, "a", "t", "u", 10)
            .unwrap()
            .unwrap();
        // Not while one runs, whichever commit.
        assert_eq!(db.start_auto_review(&key, "b", "t", "u", 11).unwrap(), None);
        assert_eq!(db.queue_auto_review(&key, "b", "t", "u", 11).unwrap(), None);
        assert!(
            db.queue_auto_review(&other, "c", "t", "u", 11)
                .unwrap()
                .is_some()
        );
        // Once it ended, the same commit can be reviewed again.
        db.finish_auto_review(id, AutoReviewState::Posted, None, 12)
            .unwrap();
        let queued = db
            .queue_auto_review(&key, "a", "t", "u", 13)
            .unwrap()
            .unwrap();
        assert_eq!(db.start_auto_review(&key, "a", "t", "u", 14).unwrap(), None);
        let all = db.auto_reviews_of(&key).unwrap();
        assert_eq!(all.len(), 2);
        assert!(all[0].manual && !all[1].manual);
        assert_eq!(all[0].state, AutoReviewState::Queued);

        // The queue is oldest first, and a queued review starts at the
        // commit it's given.
        let order: Vec<_> = db
            .queued_auto_reviews()
            .unwrap()
            .into_iter()
            .map(|r| r.key.number)
            .collect();
        assert_eq!(order, [3, 2]);
        assert!(
            db.begin_queued_auto_review(queued, "z", "T", "U", 15)
                .unwrap()
        );
        assert!(
            !db.begin_queued_auto_review(queued, "z", "T", "U", 15)
                .unwrap()
        );
        let r = db.auto_review(queued).unwrap().unwrap();
        assert_eq!(
            (r.state, r.head_oid.as_str(), r.title.as_str(), r.started_at),
            (AutoReviewState::Running, "z", "T", 15)
        );

        // A server that stopped during a review failed it, but leaves the
        // queue; ending it again changes nothing.
        db.interrupt_auto_reviews(20).unwrap();
        db.finish_auto_review(queued, AutoReviewState::Posted, None, 30)
            .unwrap();
        let r = db.auto_review(queued).unwrap().unwrap();
        assert_eq!(
            (r.state, r.finished_at),
            (AutoReviewState::Failed, Some(20))
        );
        let left = db.queued_auto_reviews().unwrap();
        assert_eq!(left.len(), 1);
        assert!(
            db.end_queued_auto_review(left[0].id, AutoReviewState::Cancelled, None, 21)
                .unwrap()
        );
        assert!(
            !db.end_queued_auto_review(left[0].id, AutoReviewState::Cancelled, None, 21)
                .unwrap()
        );

        // Old rows without a session go; a queued one isn't old.
        db.queue_auto_review(&other, "d", "t", "u", 0)
            .unwrap()
            .unwrap();
        assert!(db.prune_auto_reviews(25).unwrap());
        let kept = db.auto_reviews().unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].state, AutoReviewState::Queued);
    }

    fn review_info(viewer: &str) -> ReviewInfo {
        ReviewInfo {
            viewer: viewer.into(),
            decision: None,
            reviews: vec![],
            requested: vec![],
            can_edit_reviewers: false,
            comments: vec![],
            checks: vec![],
            ci: None,
            pending_review: None,
            can_update: true,
            merge: MergeInfo {
                conflicting: None,
                state: MergeState::Clean,
                methods: vec![],
                default_method: None,
                delete_branch_on_merge: false,
                can_merge_as_admin: false,
                requires_conversation_resolution: false,
                stale_runs: vec![],
                queue: None,
                stack: None,
            },
        }
    }

    /// Stores PR `number` of the fixture's repository as synced at
    /// `head`, opened by `author`, `pr_state`, with the viewer "me", and
    /// as fresh.
    fn store_pr(state: &State, slug: &str, number: u64, head: &str, author: &str, pr_state: &str) {
        store_pr_at(state, slug, number, head, head, author, pr_state);
    }

    /// Like `store_pr`, with `head` as the PR's head and `synced` as the
    /// commit its versions end at.
    fn store_pr_at(
        state: &State,
        slug: &str,
        number: u64,
        head: &str,
        synced: &str,
        author: &str,
        pr_state: &str,
    ) {
        let version = Version {
            number: 1,
            sha: synced.into(),
            merge_base: None,
            kind: VersionKind::Initial,
            pushed_at: None,
            pushed_by: None,
            pushed_by_is_guess: false,
            missing: false,
        };
        store_pr_with(state, slug, number, head, author, pr_state, &[version]);
    }

    /// Like `store_pr`, with `versions` as the PR's versions.
    fn store_pr_with(
        state: &State,
        slug: &str,
        number: u64,
        head: &str,
        author: &str,
        pr_state: &str,
        versions: &[Version],
    ) {
        state.fresh.lock().unwrap().insert(
            PrKey {
                repo: slug.into(),
                number,
            },
            std::time::Instant::now(),
        );
        state
            .db
            .store_sync(
                &crate::db::PrMeta {
                    key: PrKey {
                        repo: slug.into(),
                        number,
                    },
                    title: format!("PR {number}"),
                    body: String::new(),
                    author: author.into(),
                    state: pr_state.into(),
                    is_draft: false,
                    queued: false,
                    url: format!("u{number}"),
                    created_at: "2026-01-01T00:00:00Z".into(),
                    updated_at: "2026-01-01T00:00:00Z".into(),
                    base_ref: "main".into(),
                    head_ref: "b".into(),
                    head_oid: head.into(),
                    ci: None,
                    review: Some(review_info("me")),
                    review_error: None,
                },
                versions,
                &[],
                None,
                false,
                None,
            )
            .unwrap();
    }

    /// A Claude whose turns stall. Listing its models fails right away
    /// instead, as the tests would wait for that.
    const STALL: &str = r#"#!/bin/sh
case " $* " in *" --no-session-persistence "*) exit 1 ;; esac
sleep 30
"#;

    /// A review asked for from the PR's page starts right away when
    /// there's room, and the PR gets no other until it ends.
    #[tokio::test]
    async fn asking_for_a_review() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = crate::agent::tests::state_with_claude(&fx, dir.path(), STALL);
        let slug = fx.clone.slug.clone();
        let head = fx.clone.head().unwrap();
        let key = PrKey {
            repo: slug.clone(),
            number: 2,
        };
        store_pr(&state, &slug, 2, &head, "me", "OPEN");
        // Settings that don't review the repository's PRs by themselves
        // don't keep one from being asked for.
        state
            .db
            .set_repo_settings(&slug, &settings(AutoReview::Off, false))
            .unwrap();

        let id = ask(&state, &key).await.unwrap().unwrap();
        let review = state.db.auto_review(id).unwrap().unwrap();
        assert_eq!(review.state, AutoReviewState::Running);
        assert!(review.manual);
        assert_eq!(review.head_oid, head);
        let session = review.session.clone().unwrap();
        assert_eq!(
            state.db.agent(&session).unwrap().unwrap().kind,
            SessionKind::AutoReview
        );
        assert_eq!(ask(&state, &key).await.unwrap(), Err(Refused::Busy));

        // Cancelling it deletes its session; then the same commit can be
        // reviewed again.
        assert!(cancel(&state, id).await.unwrap());
        assert!(state.db.agent(&session).unwrap().is_none());
        let review = state.db.auto_review(id).unwrap().unwrap();
        assert_eq!(review.state, AutoReviewState::Cancelled);
        assert!(!cancel(&state, id).await.unwrap());
        let again = ask(&state, &key).await.unwrap().unwrap();
        let session = state
            .db
            .auto_review(again)
            .unwrap()
            .unwrap()
            .session
            .unwrap();
        agent::delete(&state, &session).await.unwrap();
    }

    #[tokio::test]
    async fn what_cant_be_reviewed() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = crate::agent::tests::state_with_claude(&fx, dir.path(), STALL);
        let slug = fx.clone.slug.clone();
        let head = fx.clone.head().unwrap();
        let pr = |number| PrKey {
            repo: slug.clone(),
            number,
        };
        store_pr(&state, &slug, 2, &head, "other", "OPEN");
        store_pr(&state, &slug, 3, &head, "me", "MERGED");
        assert_eq!(ask(&state, &pr(2)).await.unwrap(), Err(Refused::NotYours));
        assert_eq!(ask(&state, &pr(3)).await.unwrap(), Err(Refused::NotOpen));
        assert_eq!(ask(&state, &pr(4)).await.unwrap(), Err(Refused::NotSynced));
        assert!(state.db.auto_reviews().unwrap().is_empty());

        // Nor while the review's backend isn't offered.
        let dir = tempfile::tempdir().unwrap();
        let state =
            crate::agent::devin_tests::state_with_devin(&fx, dir.path(), dir.path().join("devin"));
        store_pr(&state, &slug, 2, &head, "me", "OPEN");
        state
            .db
            .set_repo_settings(
                &slug,
                &RepoSettings {
                    review_backend: AgentBackend::Devin,
                    ..RepoSettings::default()
                },
            )
            .unwrap();
        assert_eq!(
            ask(&state, &pr(2)).await.unwrap(),
            Err(Refused::NotOffered("Devin"))
        );
    }

    /// Beyond `MAX_RUNNING`, a review that's asked for waits, and starts
    /// at the PR's head as of then once one of the others ends.
    #[tokio::test]
    async fn queued_reviews_wait_for_room() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = crate::agent::tests::state_with_claude(&fx, dir.path(), STALL);
        let slug = fx.clone.slug.clone();
        let head = fx.clone.head().unwrap();
        let pr = |number| PrKey {
            repo: slug.clone(),
            number,
        };
        let busy: Vec<i64> = (10..10 + MAX_RUNNING as u64)
            .map(|n| {
                state
                    .db
                    .start_auto_review(&pr(n), "x", "t", "u", 1)
                    .unwrap()
                    .unwrap()
            })
            .collect();
        store_pr(&state, &slug, 2, &head, "me", "OPEN");
        store_pr(&state, &slug, 3, &head, "me", "OPEN");
        let id = ask(&state, &pr(2)).await.unwrap().unwrap();
        assert_eq!(
            state.db.auto_review(id).unwrap().unwrap().state,
            AutoReviewState::Queued
        );
        // A queued review is the PR's one review too.
        assert_eq!(ask(&state, &pr(2)).await.unwrap(), Err(Refused::Busy));
        // One asked for at a commit that's no longer the head starts at
        // the head; a closed PR's is cancelled.
        let stale = state
            .db
            .queue_auto_review(&pr(3), "old", "t", "u", 2)
            .unwrap()
            .unwrap();
        store_pr(&state, &slug, 4, &head, "me", "CLOSED");
        let closed = state
            .db
            .queue_auto_review(&pr(4), "old", "t", "u", 3)
            .unwrap()
            .unwrap();

        start_queued(&state).await;
        assert_eq!(state.db.queued_auto_reviews().unwrap().len(), 3);

        // Two slots free up: the oldest two queued go, the closed PR's
        // review is dropped.
        for &b in &busy[..2] {
            state
                .db
                .finish_auto_review(b, AutoReviewState::Posted, None, 5)
                .unwrap();
        }
        start_queued(&state).await;
        assert!(state.db.queued_auto_reviews().unwrap().is_empty());
        for started in [id, stale] {
            let r = state.db.auto_review(started).unwrap().unwrap();
            assert_eq!(r.state, AutoReviewState::Running, "{r:?}");
            assert_eq!(r.head_oid, head);
            agent::delete(&state, &r.session.unwrap()).await.unwrap();
        }
        let r = state.db.auto_review(closed).unwrap().unwrap();
        assert_eq!(r.state, AutoReviewState::Cancelled);
        assert_eq!(
            r.error.as_deref(),
            Some("The PR was closed before its review started.")
        );
    }

    /// A queued review can be cancelled before it starts.
    #[tokio::test]
    async fn cancelling_a_queued_review() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = crate::agent::tests::state_with_claude(&fx, dir.path(), STALL);
        let key = PrKey {
            repo: fx.clone.slug.clone(),
            number: 2,
        };
        let id = state
            .db
            .queue_auto_review(&key, "a", "t", "u", 1)
            .unwrap()
            .unwrap();
        assert!(cancel(&state, id).await.unwrap());
        let r = state.db.auto_review(id).unwrap().unwrap();
        assert_eq!(r.state, AutoReviewState::Cancelled);
        assert!(r.finished_at.is_some());
    }

    /// While the searches pause, the viewer's PRs that synced at their
    /// heads are reviewed from what's stored.
    #[tokio::test]
    async fn reviews_start_from_synced_prs() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = crate::agent::tests::state_with_claude(&fx, dir.path(), STALL);
        let slug = fx.clone.slug.clone();
        let head = fx.clone.head().unwrap();
        state
            .db
            .set_repo_settings(&slug, &settings(AutoReview::NonDraft, true))
            .unwrap();
        store_pr(&state, &slug, 2, &head, "me", "OPEN");
        store_pr(&state, &slug, 3, &head, "other", "OPEN");
        store_pr(&state, &slug, 4, &head, "me", "MERGED");
        // Its head moved on GitHub, and it hasn't synced since.
        store_pr_at(&state, &slug, 5, "newer", &head, "me", "OPEN");
        // Stored as open, but neither the latest search found it nor did
        // it sync since: it may have been closed on GitHub.
        store_pr(&state, &slug, 6, &head, "me", "OPEN");
        state.fresh.lock().unwrap().remove(&PrKey {
            repo: slug.clone(),
            number: 6,
        });

        // Without the viewer's login, which the fixture's GitHub can't
        // tell, nothing is known to be theirs.
        start_due_synced(&state).await;
        assert!(state.db.auto_reviews().unwrap().is_empty());

        state.set_viewer("me");
        start_due_synced(&state).await;
        let reviews = state.db.auto_reviews().unwrap();
        assert_eq!(reviews.len(), 1, "{reviews:?}");
        let r = &reviews[0];
        assert_eq!(r.key.number, 2);
        assert_eq!(r.state, AutoReviewState::Running);
        assert_eq!(r.head_oid, head);
        assert!(!r.manual);
        agent::delete(&state, r.session.as_ref().unwrap())
            .await
            .unwrap();
    }

    #[test]
    fn remembering_pairs() {
        let set = Mutex::new(BTreeSet::new());
        let pair = |n: usize| {
            [
                n.to_string(),
                "a".into(),
                "b".into(),
                "c".into(),
                "d".into(),
            ]
        };
        assert!(remember(&set, pair(0)));
        assert!(!remember(&set, pair(0)));
        for n in 1..MAX_DIFFERENT {
            assert!(remember(&set, pair(n)));
        }
        // A pair it has is kept when it's full; a new one empties it.
        assert!(!remember(&set, pair(0)));
        assert_eq!(set.lock().unwrap().len(), MAX_DIFFERENT);
        assert!(remember(&set, pair(MAX_DIFFERENT)));
        assert_eq!(set.lock().unwrap().len(), 1);
    }

    #[test]
    fn which_heads_are_gone() {
        let mut d = detail(1, None);
        let mut missing = version(2, "a", None);
        missing.missing = true;
        d.versions = vec![version(1, "a", Some("m")), missing, version(3, "b", None)];
        assert!(gone(&d, "a"));
        assert!(!gone(&d, "b"));
        // A head without a version isn't known to be gone.
        assert!(!gone(&d, "c"));
    }

    #[test]
    fn the_reviewed_head_to_compare_with() {
        use AutoReviewState::*;
        let head =
            |reviews: &[AutoReviewEntry]| reviewed_head(reviews, "b").map(|r| r.head_oid.clone());
        assert_eq!(head(&[]), None);
        // The latest that posted or was skipped, newest first.
        let reviews = [entry("c", Failed), entry("a", Posted), entry("z", Posted)];
        assert_eq!(head(&reviews).as_deref(), Some("a"));
        assert_eq!(head(&[entry("a", Skipped)]).as_deref(), Some("a"));
        for state in [Queued, Running, Unposted, Failed, Cancelled] {
            assert_eq!(head(&[entry("a", state)]), None, "{state:?}");
        }
        // Not the head itself, which is reviewed already.
        assert_eq!(head(&[entry("b", Posted)]), None);
    }

    fn version(number: u32, sha: &str, merge_base: Option<&str>) -> Version {
        Version {
            number,
            sha: sha.into(),
            merge_base: merge_base.map(Into::into),
            kind: VersionKind::ForcePush,
            pushed_at: None,
            pushed_by: None,
            pushed_by_is_guess: false,
            missing: false,
        }
    }

    /// The reviews of PR 2 once its review at the head `old`, a change
    /// whose version's merge-base is `old_base` and which the review
    /// took from `reviewed_base` if that's given, posted, and with
    /// reviews `paused` for GitHub's rate limit or not and the PR moved to `new`, made on
    /// `new_base`, as `start_due` leaves them, newest first. The state
    /// is returned too, with the running review's session deleted.
    async fn rereview(
        fx: &crate::git::tests::Fixture,
        dir: &std::path::Path,
        earlier: AutoReviewState,
        old: (&str, &str),
        reviewed_base: Option<&str>,
        new: (&str, Option<&str>),
        paused: bool,
    ) -> (Arc<State>, Vec<AutoReviewEntry>) {
        let state = crate::agent::tests::state_with_claude(fx, dir, STALL);
        if paused {
            pause(&state);
        }
        let slug = fx.clone.slug.clone();
        state
            .db
            .set_repo_settings(&slug, &settings(AutoReview::NonDraft, true))
            .unwrap();
        let (old_base, old) = old;
        let (new, new_base) = new;
        let versions = [version(1, old, Some(old_base)), version(2, new, new_base)];
        store_pr_with(&state, &slug, 2, new, "me", "OPEN", &versions);
        let key = PrKey {
            repo: slug,
            number: 2,
        };
        // Recent, so that it isn't pruned.
        let now = agent::now();
        let id = state
            .db
            .start_auto_review(&key, old, "t", "u", now - 2)
            .unwrap()
            .unwrap();
        if let Some(base) = reviewed_base {
            state.db.set_auto_review_base(id, base).unwrap();
        }
        state
            .db
            .finish_auto_review(id, earlier, None, now - 1)
            .unwrap();
        let hit = Candidate {
            key: key.clone(),
            state: "OPEN".into(),
            is_draft: false,
            head_oid: new.into(),
        };
        start_due(&state, &[hit]).await;
        let reviews = state.db.auto_reviews_of(&key).unwrap();
        for r in &reviews {
            if let Some(session) = &r.session {
                agent::delete(&state, session).await.unwrap();
            }
        }
        (state, reviews)
    }

    /// A head whose changes are those of the reviewed one, rebased, gets
    /// no session. Its row counts as reviewed, and a review can still be
    /// asked for.
    #[tokio::test]
    async fn a_rebase_isnt_reviewed_again() {
        let fx = crate::git::tests::fixture();
        let r = crate::git::tests::rebased(&fx);
        let dir = tempfile::tempdir().unwrap();
        let (state, reviews) = rereview(
            &fx,
            dir.path(),
            AutoReviewState::Posted,
            (&r.base, &r.change),
            None,
            (&r.rebased, Some(&r.main)),
            false,
        )
        .await;
        assert_eq!(reviews.len(), 2, "{reviews:?}");
        let skipped = &reviews[0];
        assert_eq!(skipped.state, AutoReviewState::Skipped);
        assert_eq!(skipped.head_oid, r.rebased);
        assert_eq!(skipped.same_as.as_deref(), Some(r.change.as_str()));
        let base = state.db.auto_review_base(skipped.id).unwrap();
        assert_eq!(base.as_deref(), Some(r.main.as_str()));
        assert_eq!(skipped.session, None);
        assert!(skipped.finished_at.is_some());
        assert!(!skipped.manual);

        let s = settings(AutoReview::NonDraft, true);
        assert!(!due(&hit(false, &r.rebased), &s, 100, &reviews, 0));

        let key = skipped.key.clone();
        let asked = ask(&state, &key).await.unwrap().unwrap();
        let review = state.db.auto_review(asked).unwrap().unwrap();
        assert_eq!(review.state, AutoReviewState::Running);
        assert!(review.manual);
        // A review that runs records the merge-base it took the changes
        // from.
        let base = state.db.auto_review_base(asked).unwrap();
        assert_eq!(base.as_deref(), Some(r.main.as_str()));
        agent::delete(&state, review.session.as_ref().unwrap())
            .await
            .unwrap();
    }

    /// Changed changes, a reviewed head that didn't post, or a version
    /// without its merge-base: the review runs.
    #[tokio::test]
    async fn other_heads_are_reviewed_again() {
        let fx = crate::git::tests::fixture();
        let r = crate::git::tests::rebased(&fx);
        let cases = [
            (AutoReviewState::Posted, (&r.changed, Some(&r.main))),
            (AutoReviewState::Failed, (&r.rebased, Some(&r.main))),
            (AutoReviewState::Posted, (&r.rebased, None)),
        ];
        for (earlier, (new, new_base)) in cases {
            let dir = tempfile::tempdir().unwrap();
            let (_state, reviews) = rereview(
                &fx,
                dir.path(),
                earlier,
                (&r.base, &r.change),
                None,
                (new, new_base.map(String::as_str)),
                false,
            )
            .await;
            assert_eq!(reviews.len(), 2, "{earlier:?} {new}: {reviews:?}");
            assert_eq!(reviews[0].head_oid, *new);
            assert_eq!(
                reviews[0].state,
                AutoReviewState::Running,
                "{earlier:?} {new}"
            );
            assert_eq!(reviews[0].same_as, None);
        }
    }

    /// A PR stacked on another one: once the stack is restacked, a sync
    /// recomputes the reviewed version's merge-base against the parent's
    /// new tip, which isn't where the review took its changes from. The
    /// merge-base the review recorded is compared with instead.
    #[tokio::test]
    async fn a_restacked_head_is_compared_with_the_reviewed_range() {
        let fx = crate::git::tests::fixture();
        let r = crate::git::tests::rebased(&fx);
        let dir = tempfile::tempdir().unwrap();
        // `main..change` also undoes `main`'s own change, as the old
        // head's diff against a moved parent includes the parent's.
        let (_state, reviews) = rereview(
            &fx,
            dir.path(),
            AutoReviewState::Posted,
            (&r.main, &r.change),
            Some(&r.base),
            (&r.rebased, Some(&r.main)),
            false,
        )
        .await;
        assert_eq!(reviews[0].state, AutoReviewState::Skipped, "{reviews:?}");
        assert_eq!(reviews[0].same_as.as_deref(), Some(r.change.as_str()));

        // Without the recorded merge-base, the moved one is compared with.
        let dir = tempfile::tempdir().unwrap();
        let (_state, reviews) = rereview(
            &fx,
            dir.path(),
            AutoReviewState::Posted,
            (&r.main, &r.change),
            None,
            (&r.rebased, Some(&r.main)),
            false,
        )
        .await;
        assert_eq!(reviews[0].state, AutoReviewState::Running, "{reviews:?}");
    }

    /// A head skipped for a skipped one points at the head whose review
    /// posted.
    #[tokio::test]
    async fn a_skip_points_at_the_posted_review() {
        let fx = crate::git::tests::fixture();
        let r = crate::git::tests::rebased(&fx);
        let dir = tempfile::tempdir().unwrap();
        let state = crate::agent::tests::state_with_claude(&fx, dir.path(), STALL);
        let slug = fx.clone.slug.clone();
        state
            .db
            .set_repo_settings(&slug, &settings(AutoReview::NonDraft, true))
            .unwrap();
        let versions = [version(1, &r.rebased, Some(&r.main))];
        store_pr_with(&state, &slug, 2, &r.rebased, "me", "OPEN", &versions);
        let key = PrKey {
            repo: slug,
            number: 2,
        };
        // `change` was skipped for the review of `posted`.
        state
            .db
            .skip_auto_review(&key, &r.change, &r.base, "t", "u", "posted", agent::now())
            .unwrap();
        let hit = Candidate {
            key: key.clone(),
            state: "OPEN".into(),
            is_draft: false,
            head_oid: r.rebased.clone(),
        };
        start_due(&state, &[hit]).await;
        let reviews = state.db.auto_reviews_of(&key).unwrap();
        assert_eq!(reviews[0].state, AutoReviewState::Skipped, "{reviews:?}");
        assert_eq!(reviews[0].same_as.as_deref(), Some("posted"));
    }

    /// Nearly spends GitHub's GraphQL limit, so that reviews pause.
    fn pause(state: &State) {
        let now = agent::now();
        let spent = crate::ratelimit::LimitState {
            limit: 5000,
            remaining: 100,
            used: 4900,
            reset: now + 3600,
            seen: now,
        };
        state
            .github
            .saw_limit(grenadine_core::api::ApiResource::GraphQl, spent);
        assert_eq!(state.github.reviews_paused_until(), Some(now + 3600));
    }

    /// Ends the pause that `pause` began, as a counter seen after its
    /// reset would.
    fn unpause(state: &State) {
        let now = agent::now();
        let fresh = crate::ratelimit::LimitState {
            limit: 5000,
            remaining: 5000,
            used: 0,
            reset: now + 7200,
            seen: now + 3600,
        };
        state
            .github
            .saw_limit(grenadine_core::api::ApiResource::GraphQl, fresh);
        assert_eq!(state.github.reviews_paused_until(), None);
    }

    /// While reviews pause for the rate limit, a rebased head is still
    /// skipped, as that calls no GitHub API, but a changed one waits.
    #[tokio::test]
    async fn a_rebase_is_skipped_while_reviews_pause() {
        let fx = crate::git::tests::fixture();
        let r = crate::git::tests::rebased(&fx);
        for (new, skipped) in [(&r.rebased, true), (&r.changed, false)] {
            let dir = tempfile::tempdir().unwrap();
            let (_state, reviews) = rereview(
                &fx,
                dir.path(),
                AutoReviewState::Posted,
                (&r.base, &r.change),
                None,
                (new, Some(&r.main)),
                true,
            )
            .await;
            if skipped {
                assert_eq!(reviews.len(), 2, "{reviews:?}");
                assert_eq!(reviews[0].state, AutoReviewState::Skipped);
            } else {
                assert_eq!(reviews.len(), 1, "{reviews:?}");
            }
        }
    }

    /// While GitHub's GraphQL limit is nearly spent, due PRs wait, but a
    /// review that was asked for still starts.
    #[tokio::test]
    async fn reviews_wait_for_the_rate_limit() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = crate::agent::tests::state_with_claude(&fx, dir.path(), STALL);
        let slug = fx.clone.slug.clone();
        let head = fx.clone.head().unwrap();
        state
            .db
            .set_repo_settings(&slug, &settings(AutoReview::NonDraft, true))
            .unwrap();
        state.set_viewer("me");
        store_pr(&state, &slug, 2, &head, "me", "OPEN");
        store_pr(&state, &slug, 3, &head, "me", "OPEN");
        pause(&state);
        let now = agent::now();
        let pr3 = PrKey {
            repo: slug.clone(),
            number: 3,
        };
        let asked = state
            .db
            .queue_auto_review(&pr3, &head, "t", "u", now)
            .unwrap()
            .unwrap();

        start_due_synced(&state).await;
        let reviews = state.db.auto_reviews().unwrap();
        assert_eq!(reviews.len(), 1, "{reviews:?}");
        assert_eq!(reviews[0].id, asked);
        assert_eq!(reviews[0].state, AutoReviewState::Running);
        let session = reviews[0].session.clone().unwrap();
        agent::delete(&state, &session).await.unwrap();
    }

    /// A due PR is queued while every slot is taken, and starts once
    /// one frees, without waiting for a poll. While reviews pause for
    /// the rate limit, it isn't queued, and one queued before the pause
    /// stays queued unless it's asked for, until the next poll after the
    /// pause.
    #[tokio::test]
    async fn due_reviews_are_queued_without_room() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = crate::agent::tests::state_with_claude(&fx, dir.path(), STALL);
        let slug = fx.clone.slug.clone();
        let head = fx.clone.head().unwrap();
        state
            .db
            .set_repo_settings(&slug, &settings(AutoReview::NonDraft, true))
            .unwrap();
        state.set_viewer("me");
        let pr = |number| PrKey {
            repo: slug.clone(),
            number,
        };
        let now = agent::now();
        let busy: Vec<i64> = (10..10 + MAX_RUNNING as u64)
            .map(|n| {
                state
                    .db
                    .start_auto_review(&pr(n), "x", "t", "u", now)
                    .unwrap()
                    .unwrap()
            })
            .collect();
        store_pr(&state, &slug, 2, &head, "me", "OPEN");

        start_due_synced(&state).await;
        let reviews = state.db.auto_reviews_of(&pr(2)).unwrap();
        assert_eq!(reviews.len(), 1, "{reviews:?}");
        let id = reviews[0].id;
        assert_eq!(reviews[0].state, AutoReviewState::Queued);
        assert!(!reviews[0].manual);
        assert_eq!(reviews[0].head_oid, head);
        // A queued review is the PR's one review: the next poll leaves it.
        start_due_synced(&state).await;
        assert_eq!(state.db.auto_reviews_of(&pr(2)).unwrap().len(), 1);

        state
            .db
            .finish_auto_review(busy[0], AutoReviewState::Posted, None, now)
            .unwrap();
        start_queued(&state).await;
        let r = state.db.auto_review(id).unwrap().unwrap();
        assert_eq!(r.state, AutoReviewState::Running, "{r:?}");
        agent::delete(&state, &r.session.unwrap()).await.unwrap();

        // Every slot taken again: the next due reviews are queued.
        state
            .db
            .start_auto_review(&pr(20), "x", "t", "u", now)
            .unwrap()
            .unwrap();
        store_pr(&state, &slug, 3, &head, "me", "OPEN");
        store_pr(&state, &slug, 5, &head, "me", "OPEN");
        store_pr(&state, &slug, 6, &head, "me", "OPEN");
        start_due_synced(&state).await;
        let queued = |n| {
            let reviews = state.db.auto_reviews_of(&pr(n)).unwrap();
            assert_eq!(reviews.len(), 1, "{reviews:?}");
            assert_eq!(reviews[0].state, AutoReviewState::Queued);
            reviews[0].id
        };
        let (third, fifth, sixth) = (queued(3), queued(5), queued(6));

        // Paused: a due review gets no row, and the ones queued before
        // the pause stay queued when a slot frees, unless their PR closed,
        // which drops the row, so that a reopened PR is due again.
        store_pr(&state, &slug, 4, &head, "me", "OPEN");
        pause(&state);
        start_due_synced(&state).await;
        assert!(state.db.auto_reviews_of(&pr(4)).unwrap().is_empty());
        store_pr(&state, &slug, 6, &head, "me", "CLOSED");
        state
            .db
            .finish_auto_review(busy[1], AutoReviewState::Posted, None, now)
            .unwrap();
        start_queued(&state).await;
        for id in [third, fifth] {
            let r = state.db.auto_review(id).unwrap().unwrap();
            assert_eq!(r.state, AutoReviewState::Queued, "{r:?}");
        }
        assert!(state.db.auto_review(sixth).unwrap().is_none());
        assert!(state.db.auto_reviews_of(&pr(6)).unwrap().is_empty());

        // Asking for the review of a PR whose due one waits makes that
        // one asked for, and it starts despite the pause.
        assert_eq!(ask(&state, &pr(3)).await.unwrap(), Ok(third));
        let r = state.db.auto_review(third).unwrap().unwrap();
        assert!(r.manual);
        assert_eq!(r.state, AutoReviewState::Running, "{r:?}");
        agent::delete(&state, &r.session.unwrap()).await.unwrap();

        // Once the pause ends, the next poll starts the queued one.
        unpause(&state);
        start_due_synced(&state).await;
        let r = state.db.auto_review(fifth).unwrap().unwrap();
        assert!(!r.manual);
        assert_eq!(r.state, AutoReviewState::Running, "{r:?}");
        agent::delete(&state, &r.session.unwrap()).await.unwrap();
    }

    /// A due review that finds every slot taken while its backend isn't
    /// offered isn't queued, as it couldn't start; it stays due.
    #[tokio::test]
    async fn due_reviews_are_not_queued_without_their_backend() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        // devin's path doesn't exist, so Devin isn't offered.
        let state =
            crate::agent::devin_tests::state_with_devin(&fx, dir.path(), dir.path().join("devin"));
        let slug = fx.clone.slug.clone();
        let head = fx.clone.head().unwrap();
        let s = RepoSettings {
            review_backend: AgentBackend::Devin,
            ..settings(AutoReview::NonDraft, true)
        };
        state.db.set_repo_settings(&slug, &s).unwrap();
        state.set_viewer("me");
        let pr = |number| PrKey {
            repo: slug.clone(),
            number,
        };
        let now = agent::now();
        for n in 10..10 + MAX_RUNNING as u64 {
            state
                .db
                .start_auto_review(&pr(n), "x", "t", "u", now)
                .unwrap()
                .unwrap();
        }
        store_pr(&state, &slug, 2, &head, "me", "OPEN");
        start_due_synced(&state).await;
        assert!(state.db.auto_reviews_of(&pr(2)).unwrap().is_empty());

        // A due review queued before its backend went away is dropped once
        // a slot frees, so the PR is due again; one asked for stays queued.
        let queued = state
            .db
            .queue_due_auto_review(&pr(2), &head, "t", "u", now)
            .unwrap()
            .unwrap();
        store_pr(&state, &slug, 3, &head, "me", "OPEN");
        state
            .db
            .queue_auto_review(&pr(3), &head, "t", "u", now)
            .unwrap()
            .unwrap();
        let busy = state.db.auto_reviews_of(&pr(10)).unwrap()[0].id;
        state
            .db
            .finish_auto_review(busy, AutoReviewState::Posted, None, now)
            .unwrap();
        start_queued(&state).await;
        assert!(state.db.auto_review(queued).unwrap().is_none());
        assert!(state.db.auto_reviews_of(&pr(2)).unwrap().is_empty());
        let asked = state.db.auto_reviews_of(&pr(3)).unwrap();
        assert_eq!(asked[0].state, AutoReviewState::Queued);
    }

    #[tokio::test]
    async fn queued_due_reviews_are_dropped_once_reviews_are_off() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = crate::agent::tests::state_with_claude(&fx, dir.path(), STALL);
        let slug = fx.clone.slug.clone();
        let head = fx.clone.head().unwrap();
        state
            .db
            .set_repo_settings(&slug, &settings(AutoReview::NonDraft, true))
            .unwrap();
        state.set_viewer("me");
        let pr = |number| PrKey {
            repo: slug.clone(),
            number,
        };
        let now = agent::now();
        let busy: Vec<i64> = (10..10 + MAX_RUNNING as u64)
            .map(|n| {
                state
                    .db
                    .start_auto_review(&pr(n), "x", "t", "u", now)
                    .unwrap()
                    .unwrap()
            })
            .collect();
        store_pr(&state, &slug, 2, &head, "me", "OPEN");
        start_due_synced(&state).await;
        let due = state.db.auto_reviews_of(&pr(2)).unwrap()[0].id;
        store_pr(&state, &slug, 3, &head, "me", "OPEN");
        let asked = state
            .db
            .queue_auto_review(&pr(3), &head, "t", "u", now + 1)
            .unwrap()
            .unwrap();

        // Turning reviews off drops the queued due review once its turn
        // comes, so the PR is left to the poller; the asked-for one still
        // starts.
        state
            .db
            .set_repo_settings(&slug, &settings(AutoReview::Off, true))
            .unwrap();
        state
            .db
            .finish_auto_review(busy[0], AutoReviewState::Posted, None, now)
            .unwrap();
        start_queued(&state).await;
        assert!(state.db.auto_review(due).unwrap().is_none());
        assert!(state.db.auto_reviews_of(&pr(2)).unwrap().is_empty());
        let r = state.db.auto_review(asked).unwrap().unwrap();
        assert_eq!(r.state, AutoReviewState::Running, "{r:?}");
        agent::delete(&state, &r.session.unwrap()).await.unwrap();
    }

    #[tokio::test]
    async fn queued_due_reviews_are_dropped_once_the_pr_is_too_old() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = crate::agent::tests::state_with_claude(&fx, dir.path(), STALL);
        let slug = fx.clone.slug.clone();
        let head = fx.clone.head().unwrap();
        state
            .db
            .set_repo_settings(&slug, &settings(AutoReview::NonDraft, true))
            .unwrap();
        state.set_viewer("me");
        let pr = |number| PrKey {
            repo: slug.clone(),
            number,
        };
        let now = agent::now();
        let busy: Vec<i64> = (10..10 + MAX_RUNNING as u64)
            .map(|n| {
                state
                    .db
                    .start_auto_review(&pr(n), "x", "t", "u", now)
                    .unwrap()
                    .unwrap()
            })
            .collect();
        store_pr(&state, &slug, 2, &head, "me", "OPEN");
        start_due_synced(&state).await;
        let due = state.db.auto_reviews_of(&pr(2)).unwrap()[0].id;

        // Moving `auto_review_since` past the PR's opening drops its
        // queued due review once its turn comes, as the poller wouldn't
        // queue it any more.
        let mut s = settings(AutoReview::NonDraft, true);
        s.auto_review_since = Some(now);
        state.db.set_repo_settings(&slug, &s).unwrap();
        state
            .db
            .finish_auto_review(busy[0], AutoReviewState::Posted, None, now)
            .unwrap();
        start_queued(&state).await;
        assert!(state.db.auto_review(due).unwrap().is_none());
        assert!(state.db.auto_reviews_of(&pr(2)).unwrap().is_empty());
    }

    fn person(login: &str) -> Person {
        Person {
            login: Some(login.into()),
            name: None,
            avatar_url: None,
        }
    }

    #[test]
    fn what_counts_as_posted() {
        let since = github::unix("2026-01-01T00:00:00Z").unwrap();
        let mut d = detail(1, None);
        assert!(!posted_since(&d, since));
        let mut info = review_info("me");
        // Someone else's review, or the viewer's from before, don't count.
        info.reviews.push(Review {
            author: person("other"),
            state: ReviewState::Commented,
            body: String::new(),
            submitted_at: "2026-01-02T00:00:00Z".into(),
            url: String::new(),
            commit: None,
        });
        info.reviews.push(Review {
            author: person("me"),
            state: ReviewState::Commented,
            body: String::new(),
            submitted_at: "2025-12-31T00:00:00Z".into(),
            url: String::new(),
            commit: None,
        });
        d.review = Some(info.clone());
        assert!(!posted_since(&d, since));
        info.comments.push(IssueComment {
            author: person("me"),
            body: "LGTM".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            url: String::new(),
        });
        d.review = Some(info);
        assert!(posted_since(&d, since));
    }
}
