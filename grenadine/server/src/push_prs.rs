//! `push_prs`, the MCP tool that adds commits to open pull requests,
//! whichever session manages them. It never rewrites, opens, closes or
//! retargets one: every new tip has to contain what GitHub has on the
//! pull request's branch, and the push only goes through while the branch
//! is still where that was checked.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use grenadine_core::api::{AgentSession, PrKey, ServerEvent, SessionKind};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::agent::{self, Decision, KnownHeads, short, short_list};
use crate::git::Repo;
use crate::sync::State;

/// The most commits of a pull request that the approval card lists.
const LISTED: usize = 50;

/// One entry of the `prs` argument.
#[derive(Clone, Deserialize)]
struct Spec {
    pr: u64,
    commit: String,
}

/// A pull request to push to.
struct Target {
    number: u64,
    title: String,
    /// `None` when GitHub doesn't say who wrote it.
    author: Option<String>,
    branch: String,
    base: String,
    /// Where its branch is on GitHub.
    head: String,
    /// Its new tip.
    tip: String,
    /// The commits the push adds, oldest first, as SHA and subject; none
    /// when the pull request is at `tip` already.
    added: Vec<String>,
}

/// Pushes the commits `args.prs` names to their pull requests, all or
/// none. Asks the user first about those the session doesn't manage and
/// the one it started from, unless the settings say otherwise.
pub async fn push_prs(
    state: &Arc<State>,
    id: &str,
    tool_use: &str,
    args: &Value,
) -> Result<String> {
    // As in `update_prs`, a resent call must not show a second card.
    let _landing = agent::begin_landing(state, id)?;
    let session = state.db.agent(id)?.context("The session is gone.")?;
    if session.kind == SessionKind::AutoReview {
        bail!("{}", agent::UNATTENDED_DENIAL);
    }
    let mut specs: Vec<Spec> = serde_json::from_value(args["prs"].clone())
        .context("`prs` must be a list of {pr, commit} objects")?;
    if specs.is_empty() {
        bail!("`prs` must name at least one pull request");
    }
    for (i, spec) in specs.iter().enumerate() {
        if specs[..i].iter().any(|s| s.pr == spec.pr) {
            bail!("#{} can only have one commit in `prs`", spec.pr);
        }
    }
    let mut approved = BTreeMap::new();
    let asked = needs_asking(&session, &specs);
    if !asked.is_empty() {
        let targets = check(state, &session, &specs, None).await?;
        ask(state, &session, tool_use, &targets, &asked).await?;
        // The card may have been open for long. The commits stay the ones
        // the user saw, whatever the names in `prs` stand for now.
        for (spec, target) in specs.iter_mut().zip(&targets) {
            spec.commit = target.tip.clone();
        }
        let session = state.db.agent(id)?.context("The session is gone.")?;
        if needs_asking(&session, &specs) != asked {
            bail!(
                "Which pull requests this session manages changed while the user was asked, so \
                 nothing was pushed; call push_prs again."
            );
        }
        approved = targets
            .into_iter()
            .filter(|t| asked.contains(&t.number))
            .map(|t| (t.number, t.head))
            .collect();
    }
    let targets = check(state, &session, &specs, Some(approved)).await?;
    let (pushed, seen): (Vec<_>, Vec<_>) = targets.iter().partition(|t| !t.added.is_empty());
    let heads = |targets: Vec<&Target>| -> Vec<(u64, String)> {
        targets.iter().map(|t| (t.number, t.tip.clone())).collect()
    };
    state.db.record_push(id, &session.repo, &heads(pushed))?;
    // Naming a pull request's own head says that the session has it, e.g.
    // after a merge that only fast-forwarded.
    state.db.record_seen(id, &session.repo, &heads(seen))?;
    for target in &targets {
        state.resync(PrKey {
            repo: session.repo.clone(),
            number: target.number,
        });
    }
    // The next poll fills in the titles right away.
    state.poke.notify_one();
    state.send(ServerEvent::AgentsChanged);
    let lines: Vec<String> = targets
        .iter()
        .map(|t| match t.added.len() {
            0 => format!("#{} was at {} already.", t.number, t.tip),
            n => format!(
                "#{} is now at {} on branch `{}`, with {n} more commits.",
                t.number, t.tip, t.branch
            ),
        })
        .collect();
    Ok(lines.join("\n"))
}

/// The pull requests of `specs` that the user is asked about: all but
/// those the session opened or pushed to as their manager. The one it
/// started from is always among them.
fn needs_asking(session: &AgentSession, specs: &[Spec]) -> Vec<u64> {
    let managed = agent::landed_prs(session);
    specs
        .iter()
        .map(|s| s.pr)
        .filter(|n| {
            session.pr == Some(*n)
                || !managed
                    .iter()
                    .any(|pr| pr.number == *n && pr.lease.is_none())
        })
        .collect()
}

/// Asks the user about pushing to the pull requests `asked`; fails when
/// they don't allow it.
async fn ask(
    state: &Arc<State>,
    session: &AgentSession,
    tool_use: &str,
    targets: &[Target],
    asked: &[u64],
) -> Result<()> {
    let targets: Vec<&Target> = targets
        .iter()
        .filter(|t| asked.contains(&t.number) && !t.added.is_empty())
        .collect();
    if targets.is_empty() {
        return Ok(());
    }
    let prs: Vec<Value> = targets
        .iter()
        .map(|t| {
            let hidden = t.added.len().saturating_sub(LISTED);
            let mut commits = t.added[hidden..].to_vec();
            if hidden > 0 {
                commits.insert(0, format!("{hidden} older commits"));
            }
            json!({
                "pr": t.number,
                "title": t.title,
                "author": t.author,
                "branch": t.branch,
                "adds": commits,
            })
        })
        .collect();
    let input = json!({ "prs": prs });
    let authors: Option<Vec<&str>> = targets.iter().map(|t| t.author.as_deref()).collect();
    let id = &session.id;
    let decision = match crate::mcp::skips_approval(state, session, authors.as_deref()).await {
        Some(why) => Some(agent::answer_unasked(
            state, id, tool_use, "push_prs", &input, true, why,
        )),
        None => agent::await_approval(state, id, tool_use, "push_prs", &input, Vec::new()).await,
    };
    match decision {
        Some(Decision { allow: true, .. }) => Ok(()),
        Some(Decision {
            message: Some(why), ..
        }) => bail!("The user didn't allow the push, so nothing was pushed: {why}"),
        _ => bail!("The user didn't allow the push, so nothing was pushed."),
    }
}

/// Looks up the pull requests of `specs` and checks that each can take its
/// commit; with `push`, also pushes them. `push` has the heads that pull
/// requests were at when the user was asked about them.
async fn check(
    state: &Arc<State>,
    session: &AgentSession,
    specs: &[Spec],
    push: Option<BTreeMap<u64, String>>,
) -> Result<Vec<Target>> {
    let cloned = state
        .repos
        .get(&session.repo)
        .context("This session isn't in a configured repository.")?
        .clone();
    // Taken before the lookup: waiting for it can take long, and a pull
    // request may merge or close meanwhile.
    let _guard = cloned.git_lock.lock().await;
    let mut targets = Vec::new();
    for Spec { pr: number, commit } in specs {
        let key = PrKey {
            repo: session.repo.clone(),
            number: *number,
        };
        let fields = "state title isCrossRepository headRefName baseRefName author { login }";
        let pr = state.github.pr_node(&key, fields).await?;
        let text = |field: &str| pr[field].as_str().unwrap_or_default().to_owned();
        if text("state") != "OPEN" {
            bail!(
                "#{number} is {}, so nothing was pushed; push_prs only adds commits to open \
                 pull requests",
                text("state").to_lowercase()
            );
        }
        if pr["isCrossRepository"] != false {
            bail!(
                "#{number} comes from a fork, which push_prs can't push to, so nothing was pushed"
            );
        }
        targets.push(Target {
            number: *number,
            title: text("title"),
            author: pr["author"]["login"].as_str().map(str::to_owned),
            branch: text("headRefName"),
            base: text("baseRefName"),
            head: String::new(),
            tip: commit.clone(),
            added: Vec::new(),
        });
    }
    let worktree = PathBuf::from(&session.worktree);
    let mut known = KnownHeads::load(state, session)?;
    // As in `update_prs`, where a PR was taken over goes first.
    known.seen.extend(
        agent::landed_prs(session)
            .into_iter()
            .filter_map(|pr| Some((pr.number, pr.lease?))),
    );
    let repo = cloned.repo.clone();
    tokio::task::spawn_blocking(move || {
        for t in &mut targets {
            t.tip = repo.worktree_commit(&worktree, &t.tip).with_context(|| {
                format!(
                    "`{}` doesn't name a commit in this session's worktree",
                    t.tip
                )
            })?;
        }
        check_tips(&repo, &mut targets, &known)?;
        if let Some(approved) = &push {
            check_approved(&repo, &targets, approved)?;
        }
        check_removed(&repo, &targets, &known)?;
        if let Some(approved) = &push {
            push_tips(&repo, &mut targets, approved, &known)?;
        }
        Ok(targets)
    })
    .await?
}

/// Refuses to push commits the user wasn't shown. The card lists what each
/// tip adds to the head in `approved`, so the push adds more than that
/// exactly when the branch doesn't contain that head anymore.
fn check_approved(repo: &Repo, targets: &[Target], approved: &BTreeMap<u64, String>) -> Result<()> {
    for t in targets {
        if let Some(shown) = approved.get(&t.number)
            && !repo.is_ancestor(shown, &t.head)
        {
            bail!(
                "Nothing was pushed: #{} was at {shown} when the user was asked, but its branch \
                 was rewritten since and is at {} now. The push would bring back commits that \
                 the user wasn't shown. Leave them out if they were dropped on purpose, and \
                 call push_prs again.",
                t.number,
                t.head
            );
        }
    }
    Ok(())
}

/// What a push of `t` would bring back: commits its branch had where the
/// session knows it was, that someone removed since. See
/// `KnownHeads::restored`.
fn restored(
    repo: &Repo,
    t: &Target,
    head: &str,
    known: &KnownHeads,
) -> Result<Option<(String, Vec<String>)>> {
    let seen = known.seen.get(&t.number);
    // Rare enough to look the trunk up only when it's needed.
    known.restored(repo, t.number, seen, (head, &t.tip), || {
        repo.fetch_default_branch(agent::TRUNK_REF)
            .context("can't fetch the default branch; nothing was pushed")
    })
}

/// Refuses to undo that someone removed commits the session saw on a
/// branch, or was told about in a refusal, by setting it back to an older
/// commit or by rewriting it, which a tip that still has them would do. A
/// card doesn't make up for that: it would list them like any others. A tip
/// that is the branch's head brings nothing back, and naming it is how the
/// session says that it knows.
///
/// A branch that was only set back from where the session last saw it takes
/// no other tip at all, since the tip may have the removed commits in
/// another form, e.g. amended.
fn check_removed(repo: &Repo, targets: &[Target], known: &KnownHeads) -> Result<()> {
    let mut removed = Vec::new();
    for t in targets {
        if t.tip == t.head {
            continue;
        }
        if let Some(seen) = known.seen.get(&t.number)
            && t.head != *seen
            && repo.is_ancestor(&t.head, seen)
        {
            removed.push(format!(
                "- #{}'s branch `{}` was set back to {}, without later commits up to {} that \
                 this session saw there",
                t.number,
                t.branch,
                t.head,
                short(seen)
            ));
            continue;
        }
        if let Some((_, restored)) = restored(repo, t, &t.head, known)? {
            removed.push(format!(
                "- #{}'s branch `{}` was rewritten and is at {} now, without {}, which this \
                 session saw there and {} still has",
                t.number,
                t.branch,
                t.head,
                short_list(&restored),
                short(&t.tip)
            ));
        }
    }
    if !removed.is_empty() {
        bail!(
            "Nothing was pushed, since that could bring back removed commits:\n{}\nLeave out the \
             commits that were removed on purpose. Then call push_prs with the commit each \
             branch is at now, which pushes nothing but says that this session knows, and call \
             it again with the new commits.",
            removed.join("\n")
        );
    }
    Ok(())
}

/// Pushes the checked `targets`, each only while its branch is still at the
/// head that was checked: a tip that contains that head would otherwise
/// also go onto an older commit that the branch was set back to since. As
/// the tips contain the heads, this never drops commits. A target that is
/// at its tip already is included, since it changes nothing but fails the
/// push if its branch moved. When one moved since the check, the error says
/// so like the check's.
fn push_tips(
    repo: &Repo,
    targets: &mut [Target],
    approved: &BTreeMap<u64, String>,
    known: &KnownHeads,
) -> Result<()> {
    let refs: Vec<(String, String)> = targets
        .iter()
        .map(|t| (t.tip.clone(), t.branch.clone()))
        .collect();
    let leases: Vec<(String, String)> = targets
        .iter()
        .map(|t| (t.branch.clone(), t.head.clone()))
        .collect();
    let Err(e) = repo.push_commits(&refs, &leases) else {
        return Ok(());
    };
    // A push that timed out may have gone through all the same.
    let heads = repo.remote_heads(&branches(targets))?;
    if targets.iter().all(|t| heads.get(&t.branch) == Some(&t.tip)) {
        return Ok(());
    }
    let mut checked = known.clone();
    checked.seen = targets.iter().map(|t| (t.number, t.head.clone())).collect();
    check_tips(repo, targets, &checked)?;
    check_approved(repo, targets, approved)?;
    check_removed(repo, targets, &checked)?;
    Err(e)
}

fn branches(targets: &[Target]) -> Vec<String> {
    targets.iter().map(|t| t.branch.clone()).collect()
}

/// Fetches where GitHub has the pull requests' branches, refuses tips that
/// would lose any of their commits, or, for a pull request stacked on
/// another one of `targets`, that one's, and fills in what each tip adds.
/// Merging a branch that was rewritten since the session knew it (`known`)
/// would bring back what was removed, so the error doesn't advise that. The
/// heads are noted, so that the next call knows if one of them is removed
/// after the agent merged it.
fn check_tips(repo: &Repo, targets: &mut [Target], known: &KnownHeads) -> Result<()> {
    let heads = repo.remote_heads(&branches(targets))?;
    let missing = repo.fetch_commits(&heads.values().cloned().collect::<Vec<_>>());
    if !missing.is_empty() {
        bail!("can't fetch {}; nothing was pushed", missing.join(", "));
    }
    let named: Vec<(u64, String)> = targets
        .iter()
        .filter_map(|t| Some((t.number, heads.get(&t.branch)?.clone())))
        .collect();
    known.note(&named)?;
    let (mut moved, mut rewritten) = (Vec::new(), Vec::new());
    for t in targets.iter_mut() {
        let Some(head) = heads.get(&t.branch) else {
            bail!(
                "#{}'s branch `{}` isn't on GitHub anymore; nothing was pushed",
                t.number,
                t.branch
            );
        };
        if !repo.is_ancestor(head, &t.tip) {
            if let Some((old, restored)) = restored(repo, t, head, known)? {
                rewritten.push(format!(
                    "- #{} is at {head}, which {} doesn't contain. Its branch was rewritten: \
                     it no longer has {}, which this session saw there. Move this session's \
                     new commits over with `git rebase --onto {head} {old}`",
                    t.number,
                    short(&t.tip),
                    short_list(&restored)
                ));
                continue;
            }
            moved.push(format!(
                "- #{} is at {head}, which {} doesn't contain",
                t.number,
                short(&t.tip)
            ));
            continue;
        }
        t.head.clone_from(head);
        t.added = repo
            .commits(head, &t.tip)?
            .iter()
            .map(|(sha, message)| {
                let subject = message.lines().next().unwrap_or_default();
                format!("{} {subject}", short(sha))
            })
            .collect();
    }
    if !moved.is_empty() || !rewritten.is_empty() {
        let mut advice = String::new();
        if !moved.is_empty() {
            let which = match rewritten.is_empty() {
                true => "each",
                false => "each that wasn't rewritten",
            };
            advice += &format!(
                " Merge {which} into the pull request's commits with `git merge <head>`, then \
                 call push_prs again with the results."
            );
        }
        if !rewritten.is_empty() {
            advice += " Don't merge the head of a rewritten branch into commits that still have \
                       the removed ones, since that would bring them back. Rebase as shown, \
                       which leaves them out, then call push_prs again with the results.";
        }
        moved.append(&mut rewritten);
        bail!(
            "Nothing was pushed: push_prs only adds commits, so each commit must contain its \
             pull request's current head.\n{}\nThose heads are fetched.{advice} To replace the \
             commits of a pull request this session manages instead, call update_prs.",
            moved.join("\n")
        );
    }
    for t in targets.iter() {
        for below in targets.iter().filter(|b| b.branch == t.base) {
            if !repo.is_ancestor(&below.tip, &t.tip) {
                bail!(
                    "Nothing was pushed: #{} is stacked on #{}, so its commit {} must contain \
                     #{}'s, {}. Merge that into it and call push_prs again.",
                    t.number,
                    below.number,
                    short(&t.tip),
                    below.number,
                    short(&below.tip)
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Mutex;
    use std::time::Duration;

    use grenadine_core::api::{
        AgentEventKind, ApprovePrPushes, GlobalSettings, Landed, LandedPr, WrapUpTarget,
    };

    use super::*;
    use crate::git::tests::{Fixture, commit, fixture, run};
    use crate::pr_plan::PrSpec;

    const A: &str = "aaaaaaaa-2222-4333-8444-555555555555";
    const B: &str = "bbbbbbbb-2222-4333-8444-555555555555";

    /// #5 on `five` into main and #6 on `six` into `five`, on a fake
    /// GitHub, and the sessions `A` and `B`, each with a worktree at #6's
    /// head. `A` opened both PRs.
    struct Setup {
        fx: Fixture,
        dir: tempfile::TempDir,
        state: Arc<State>,
        /// The PRs as GitHub's API describes them, by number.
        nodes: Arc<Mutex<BTreeMap<u64, Value>>>,
        /// The mutations GitHub got, and the PRs it opened, as JSON.
        mutations: Arc<Mutex<Vec<String>>>,
    }

    impl Setup {
        async fn new() -> Setup {
            let fx = fixture();
            for (branch, base) in [("five", "main"), ("six", "five")] {
                run(&fx.upstream, &["checkout", "-qb", branch, base]);
                commit(&fx.upstream, branch, "1\n");
            }
            run(&fx.upstream, &["checkout", "-q", "main"]);
            run(&fx.clone.path, &["config", "user.name", "t"]);
            run(&fx.clone.path, &["config", "user.email", "t@example.com"]);
            let node = |branch: &str, base: &str| {
                json!({
                    "id": "PR", "state": "OPEN", "title": "t", "isCrossRepository": false,
                    "headRefName": branch, "baseRefName": base, "author": {"login": "me"},
                })
            };
            let nodes = BTreeMap::from([(5, node("five", "main")), (6, node("six", "five"))]);
            let nodes = Arc::new(Mutex::new(nodes));
            let mutations = Arc::new(Mutex::new(Vec::new()));
            let api = stub(&fx, nodes.clone(), mutations.clone()).await;
            let cloned = Arc::new(crate::sync::ClonedRepo {
                repo: fx.clone.clone(),
                git_lock: tokio::sync::Mutex::new(()),
            });
            let mut state = crate::sync::test_state_with(
                [(fx.clone.slug.clone(), cloned)].into_iter().collect(),
            );
            Arc::get_mut(&mut state).unwrap().github =
                crate::github::GitHub::new("token", &api).unwrap();
            let s = Setup {
                fx,
                dir: tempfile::tempdir().unwrap(),
                state,
                nodes,
                mutations,
            };
            let six = s.tip("six");
            s.fx.clone.fetch_commits(std::slice::from_ref(&six));
            for id in [A, B] {
                s.session(id, &six, |_| {});
            }
            s.manage(A, &[(5, "five", false), (6, "six", false)]);
            s.set(ApprovePrPushes::NeverAsk);
            s
        }

        /// Adds a session with a worktree at `head`.
        fn session(&self, id: &str, head: &str, f: impl FnOnce(&mut AgentSession)) {
            let path = self.dir.path().join(id);
            self.fx.clone.worktree_add(&path, id, head).unwrap();
            let mut session = AgentSession {
                pr: None,
                branch: id.into(),
                worktree: path.to_str().unwrap().into(),
                base_sha: self.tip("main"),
                ..AgentSession::fixture(id, "owner/name")
            };
            f(&mut session);
            self.state.db.create_agent(&session).unwrap();
        }

        /// Makes the session manage `prs`, each `(number, branch, taken)`:
        /// taken over and not pushed to yet, or else opened by it.
        fn manage(&self, id: &str, prs: &[(u64, &str, bool)]) {
            let landed = prs
                .iter()
                .map(|(number, branch, taken)| LandedPr {
                    number: *number,
                    url: "u".into(),
                    branch: (*branch).into(),
                    lease: taken.then(|| self.tip(branch)),
                })
                .collect();
            let db = &self.state.db;
            db.take_prs(id, "owner/name", &Landed::from_prs(landed), None)
                .unwrap();
            for (number, branch, taken) in prs {
                if !taken {
                    db.record_push(id, "owner/name", &[(*number, self.tip(branch))])
                        .unwrap();
                }
            }
        }

        fn set(&self, approve_pr_pushes: ApprovePrPushes) {
            let settings = GlobalSettings { approve_pr_pushes };
            self.state.db.set_global_settings(&settings).unwrap();
        }

        fn worktree(&self, id: &str) -> std::path::PathBuf {
            self.dir.path().join(id)
        }

        /// Checks out `at` in the session's worktree and commits `file` on
        /// it.
        fn commit_on(&self, id: &str, at: &str, file: &str) -> String {
            run(&self.worktree(id), &["checkout", "-q", "--detach", at]);
            commit(&self.worktree(id), file, "new\n")
        }

        fn merge(&self, id: &str, other: &str) -> String {
            let path = self.worktree(id);
            run(&path, &["merge", "-q", "--no-edit", other]);
            head(&path)
        }

        fn tip(&self, branch: &str) -> String {
            run(&self.fx.upstream, &["rev-parse", branch])
        }

        /// The session's `KnownHeads`, as if it had seen none yet.
        fn known(&self, id: &str) -> KnownHeads {
            let session = self.state.db.agent(id).unwrap().unwrap();
            let mut known = KnownHeads::load(&self.state, &session).unwrap();
            known.seen.clear();
            known
        }

        async fn push(&self, id: &str, prs: &[(u64, &str)]) -> Result<String> {
            let prs: Vec<Value> = prs
                .iter()
                .map(|(pr, commit)| json!({"pr": pr, "commit": commit}))
                .collect();
            let tool_use = agent::approval_id("push_prs");
            push_prs(&self.state, id, &tool_use, &json!({ "prs": prs })).await
        }

        /// `push`, which is refused with an error that has `why` in it.
        async fn refused(&self, id: &str, prs: &[(u64, &str)], why: &str) {
            let before = (self.tip("five"), self.tip("six"));
            let text = format!("{:#}", self.push(id, prs).await.unwrap_err());
            assert!(text.contains(why), "{text}");
            assert_eq!((self.tip("five"), self.tip("six")), before);
        }

        /// The session's `update_prs`, with `prs` unless it's empty.
        async fn update(&self, id: &str, prs: &[(u64, &str)]) -> Result<()> {
            let specs: Vec<PrSpec> = prs
                .iter()
                .map(|(pr, commit)| PrSpec {
                    commit: (*commit).into(),
                    pr: Some(*pr),
                    branch: None,
                })
                .collect();
            let specs = (!specs.is_empty()).then_some(specs);
            let landing = agent::begin_landing(&self.state, id)?;
            let target = WrapUpTarget::PullRequest;
            agent::land_now(&self.state, id, target, specs, &landing).await?;
            Ok(())
        }

        /// `update_prs` with `prs`, where #0 stands for a new PR, which gets
        /// the number 7 and the branch `new`. Returns what it opened, as
        /// title and base, and its notes.
        async fn open(&self, id: &str, prs: &[(u64, &str)]) -> Result<(Vec<String>, String)> {
            let spec = |(pr, commit): &(u64, &str)| PrSpec {
                commit: (*commit).into(),
                pr: (*pr != 0).then_some(*pr),
                branch: (*pr == 0).then(|| "new".into()),
            };
            let specs = (!prs.is_empty()).then(|| prs.iter().map(spec).collect());
            let landing = agent::begin_landing(&self.state, id)?;
            let target = WrapUpTarget::PullRequest;
            let (_, notes) = agent::land_now(&self.state, id, target, specs, &landing).await?;
            let mutations = self.mutations.lock().unwrap();
            let opened = mutations.iter().filter(|m| m.starts_with("opened "));
            Ok((opened.cloned().collect(), notes.join("\n")))
        }

        /// Squash-merges #5 into main, on GitHub. Returns main's new tip.
        fn squash_five(&self) -> String {
            let up = &self.fx.upstream;
            run(up, &["checkout", "-q", "main"]);
            run(up, &["merge", "-q", "--squash", "five"]);
            run(up, &["commit", "-qm", "Squashed five"]);
            self.nodes.lock().unwrap().get_mut(&5).unwrap()["state"] = "MERGED".into();
            let main = self.tip("main");
            self.fx.clone.fetch_commits(std::slice::from_ref(&main));
            main
        }

        /// The inputs of the requests in the session's transcript.
        fn requests(&self, id: &str) -> Vec<(String, String)> {
            let events = self.state.db.agent_events(id).unwrap();
            events
                .into_iter()
                .filter_map(|e| match e.kind {
                    AgentEventKind::ApprovalRequested { id, input, .. } => Some((id, input)),
                    _ => None,
                })
                .collect()
        }

        /// Pushes while the approval card is answered with `allow`, after
        /// `meanwhile` ran. Returns the card's input, `None` without a
        /// card, and the result.
        async fn answered(
            &self,
            id: &str,
            prs: &[(u64, &str)],
            allow: bool,
            meanwhile: impl FnOnce(),
        ) -> (Option<String>, Result<String>) {
            let before = self.requests(id).len();
            let answer = async {
                loop {
                    if let Some((request, input)) = self.requests(id).into_iter().nth(before) {
                        meanwhile();
                        let decision = Decision {
                            allow,
                            ..Decision::default()
                        };
                        agent::approve(&self.state, id, &request, decision).unwrap();
                        return input;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            let push = self.push(id, prs);
            tokio::pin!(push);
            tokio::select! {
                biased;
                result = &mut push => (None, result),
                input = answer => (Some(input), push.await),
            }
        }
    }

    fn head(path: &Path) -> String {
        run(path, &["rev-parse", "HEAD"])
    }

    /// A GraphQL endpoint that looks PRs up in `nodes`, with their heads
    /// from the upstream.
    async fn stub(
        fx: &Fixture,
        nodes: Arc<Mutex<BTreeMap<u64, Value>>>,
        mutations: Arc<Mutex<Vec<String>>>,
    ) -> String {
        let upstream = fx.upstream.clone();
        let opened = mutations.clone();
        let open = move |axum::Json(pr): axum::Json<Value>| {
            let text = |field: &str| pr[field].as_str().unwrap().to_owned();
            let line = format!("opened {} on {}", text("title"), text("base"));
            opened.lock().unwrap().push(line);
            async { axum::Json(json!({"number": 7, "html_url": "u"})) }
        };
        let answer = move |axum::Json(request): axum::Json<Value>| {
            let query = request["query"].as_str().unwrap().to_owned();
            let node = |number: &Value| {
                let nodes = nodes.lock().unwrap();
                let mut node = nodes.get(&number.as_u64()?)?.clone();
                let branch = node["headRefName"].as_str()?.to_owned();
                node["headRefOid"] = run(&upstream, &["rev-parse", &branch]).into();
                Some(node)
            };
            let vars = &request["variables"];
            let mut data = json!({"repository": {"pullRequest": node(&vars["number"])}});
            for i in 0..5 {
                data[format!("p{i}")] = json!({"pullRequest": node(&vars[format!("x{i}")])});
            }
            if query.trim_start().starts_with("mutation") {
                mutations.lock().unwrap().push(query);
            }
            async move { axum::Json(json!({ "data": data })) }
        };
        let app = axum::Router::new()
            .route("/graphql", axum::routing::post(answer))
            .route("/repos/owner/name/pulls", axum::routing::post(open));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await });
        api
    }

    /// A new PR on a stack that another session's commit was merged into, or
    /// that was merged up, has only its own commits.
    #[tokio::test]
    async fn opens_a_pr_on_a_merged_stack() {
        let s = Setup::new().await;
        let (five, six) = (s.tip("five"), s.tip("six"));
        // B adds to #6 while A has new work on it.
        let added = s.commit_on(B, &six, "added");
        s.push(B, &[(6, &added)]).await.unwrap();
        let work = s.commit_on(A, &six, "work");
        let top = s.merge(A, &added);
        // Without `prs` there's no telling what goes where.
        let text = format!("{:#}", s.open(A, &[]).await.unwrap_err());
        assert!(text.contains("include merges"), "{text}");
        assert!(
            text.contains(&format!("{{\"commit\":\"{top}\"}}")),
            "{text}"
        );
        assert!(
            text.contains(&format!("{{\"commit\":\"{six}\",\"pr\":6}}")),
            "{text}"
        );
        let prs = [(5, &*five), (6, &*added), (0, &*top)];
        let (opened, notes) = s.open(A, &prs).await.unwrap();
        let subject = run(&s.worktree(A), &["log", "-1", "--format=%s", &work]);
        assert_eq!(opened, [format!("opened {subject} on six")]);
        assert!(notes.contains(short(&work)), "{notes}");
        assert!(!notes.contains(&format!("- {}", short(&added))), "{notes}");
        assert_eq!(
            (s.tip("five"), s.tip("six"), s.tip("new")),
            (five, added, top)
        );
    }

    #[tokio::test]
    async fn opens_a_pr_after_merging_up_the_stack() {
        let s = Setup::new().await;
        let (five, six) = (s.tip("five"), s.tip("six"));
        let fix = s.commit_on(A, &five, "fix");
        run(&s.worktree(A), &["checkout", "-q", "--detach", &six]);
        let merged = s.merge(A, &fix);
        s.push(A, &[(5, &fix), (6, &merged)]).await.unwrap();
        let work = s.commit_on(A, &merged, "work");
        let prs = [(5, &*fix), (6, &*merged), (0, &*work)];
        let (opened, notes) = s.open(A, &prs).await.unwrap();
        assert_eq!(opened.len(), 1);
        assert!(opened[0].ends_with(" on six"), "{opened:?}");
        // A lone commit isn't listed.
        assert!(!notes.contains("has these commits"), "{notes}");
        assert_eq!(
            (s.tip("five"), s.tip("six"), s.tip("new")),
            (fix, merged, work)
        );
    }

    /// After #5 was squash-merged the agent merges the trunk into #6, also
    /// when GitHub rebased #6 itself.
    #[tokio::test]
    async fn merges_the_trunk_in_after_a_merged_pr() {
        for rebased in [false, true] {
            let s = Setup::new().await;
            let six = s.tip("six");
            let main = s.squash_five();
            let up = &s.fx.upstream;
            if rebased {
                run(up, &["checkout", "-q", "six"]);
                run(up, &["rebase", "-q", "--onto", "main", "five"]);
                run(up, &["checkout", "-q", "main"]);
            }
            run(&s.worktree(A), &["checkout", "-q", "--detach", &six]);
            let text = format!("{:#}", s.update(A, &[(6, &six)]).await.unwrap_err());
            assert!(text.contains("#5 merged into main"), "{text}");
            assert!(text.contains(&format!("git merge {main}")), "{text}");
            assert!(!text.contains("git rebase"), "{text}");
            // The trunk has to be in #6 itself, not only in what's above.
            s.commit_on(A, &six, "above");
            let above = s.merge(A, &main);
            let text = s.open(A, &[(6, &six), (0, &above)]).await.unwrap_err();
            assert!(
                format!("{text:#}").contains("into #6, the lowest"),
                "{text:#}"
            );
            run(&s.worktree(A), &["checkout", "-q", "--detach", &six]);
            let top = s.merge(A, &main);
            let work = s.commit_on(A, &top, "work");
            let (opened, _) = s.open(A, &[(6, &top), (0, &work)]).await.unwrap();
            assert_eq!(opened.len(), 1);
            assert_eq!((s.tip("six"), s.tip("new")), (top, work));
            assert_eq!(run(up, &["diff", "--name-only", "main", "six"]), "six");
        }
    }

    /// With no PR left open, a new one has the merged PR's old commits in its
    /// history, but isn't titled from them. Nothing but the merge of the
    /// trunk is nothing to open a PR for.
    #[tokio::test]
    async fn opens_a_pr_after_everything_merged() {
        let s = Setup::new().await;
        let five = s.tip("five");
        s.manage(A, &[(5, "five", false)]);
        let main = s.squash_five();
        run(&s.worktree(A), &["checkout", "-q", "--detach", &five]);
        s.merge(A, &main);
        let text = format!("{:#}", s.open(A, &[]).await.unwrap_err());
        assert!(text.contains("no commits to push"), "{text}");
        let work = s.commit_on(A, &five, "work");
        let top = s.merge(A, &main);
        let (opened, notes) = s.open(A, &[(0, &top)]).await.unwrap();
        let subject = run(&s.worktree(A), &["log", "-1", "--format=%s", &work]);
        assert_eq!(opened, [format!("opened {subject} on main")]);
        assert!(!notes.contains(short(&five)), "{notes}");
        assert_eq!(s.tip("new"), top);
    }

    /// The same after GitHub rebased #6 and that merged too, while the
    /// worktree still has #6's old commits.
    #[tokio::test]
    async fn opens_a_pr_after_a_rebased_one_merged() {
        let s = Setup::new().await;
        let six = s.tip("six");
        s.squash_five();
        let up = &s.fx.upstream;
        run(up, &["checkout", "-q", "six"]);
        run(up, &["rebase", "-q", "--onto", "main", "five"]);
        run(up, &["checkout", "-q", "main"]);
        run(up, &["merge", "-q", "--squash", "six"]);
        run(up, &["commit", "-qm", "Squashed six"]);
        s.nodes.lock().unwrap().get_mut(&6).unwrap()["state"] = "MERGED".into();
        let main = s.tip("main");
        s.fx.clone.fetch_commits(&[main.clone(), s.tip("six")]);
        let work = s.commit_on(A, &six, "work");
        let top = s.merge(A, &main);
        let (opened, notes) = s.open(A, &[(0, &top)]).await.unwrap();
        let subject = run(&s.worktree(A), &["log", "-1", "--format=%s", &work]);
        assert_eq!(opened, [format!("opened {subject} on main")]);
        assert!(!notes.contains(&format!("- {}", short(&six))), "{notes}");
    }

    /// Merges among the commits aren't dropped by a rebase onto a checkout
    /// that moved on: the agent rebases, and that result lands.
    #[tokio::test]
    async fn asks_to_rebase_merges_onto_the_checkout() {
        let s = Setup::new().await;
        let checkout = &s.fx.clone.path;
        let base = s.state.db.agent(A).unwrap().unwrap().base_sha;
        let left = s.commit_on(A, &base, "left");
        s.commit_on(A, &base, "right");
        let top = s.merge(A, &left);
        let onto = commit(checkout, "moved", "1\n");
        let landing = agent::begin_landing(&s.state, A).unwrap();
        let land = || agent::land_now(&s.state, A, WrapUpTarget::Checkout, None, &landing);
        let text = format!("{:#}", land().await.unwrap_err());
        assert!(text.contains("include merges"), "{text}");
        assert!(text.contains(&top), "{text}");
        assert_eq!((head(checkout), head(&s.worktree(A))), (onto.clone(), top));
        run(&s.worktree(A), &["rebase", "-q", "--onto", &onto, &base]);
        land().await.unwrap();
        assert_eq!(head(checkout), head(&s.worktree(A)));
    }

    /// A PR's branch that is rewound while the card is open would get back
    /// commits that the card didn't list (AGENT-PUSH-3).
    #[tokio::test]
    async fn refuses_commits_the_card_didnt_list() {
        let s = Setup::new().await;
        let old = s.tip("five");
        let dropped = s.commit_on(B, &old, "dropped");
        let next = s.commit_on(B, &dropped, "next");
        let six = s.tip("six");
        s.commit_on(B, &six, "high");
        let high = s.merge(B, &dropped);
        let up = &s.fx.upstream;
        let rewind = || drop(run(up, &["branch", "-qf", "five", &old]));
        // The second call lists #5 at its own head, which the card omits.
        for prs in [vec![(5, &*next)], vec![(5, &*dropped), (6, &*high)]] {
            s.set(ApprovePrPushes::NeverAsk);
            s.push(B, &[(5, &old)]).await.unwrap();
            s.push(B, &[(5, &dropped)]).await.unwrap();
            s.set(ApprovePrPushes::AlwaysAsk);
            let (card, result) = s.answered(B, &prs, true, rewind).await;
            let card = card.expect("no card");
            assert!(
                !card.contains("\"pr\":5") || !card.contains(short(&dropped)),
                "{card}"
            );
            let text = format!("{:#}", result.expect_err("pushed"));
            assert!(text.contains(&format!("#5 was at {dropped}")), "{text}");
            assert_eq!((s.tip("five"), s.tip("six")), (old.clone(), six.clone()));
        }
        // Once the session named the head, the user sees the dropped commit
        // too.
        s.push(B, &[(5, &old)]).await.unwrap();
        let (card, result) = s.answered(B, &[(5, &next)], true, || {}).await;
        assert!(card.unwrap().contains(short(&dropped)));
        result.unwrap();
        assert_eq!(s.tip("five"), next);
    }

    /// A branch that someone set back to drop a commit doesn't get it back
    /// from a session that saw it there, with or without a card, until the
    /// session named the branch's head (AGENT-PUSH-1).
    #[tokio::test]
    async fn doesnt_undo_a_rewind() {
        use ApprovePrPushes::{AlwaysAsk, NeverAsk};
        // A opened #5, C took it over, and B only pushes to it.
        let c = "cccccccc-2222-4333-8444-555555555555";
        for (id, setting) in [(A, AlwaysAsk), (B, NeverAsk), (B, AlwaysAsk), (c, NeverAsk)] {
            let s = Setup::new().await;
            let old = s.tip("five");
            if id == c {
                s.session(c, &old, |_| {});
            }
            let dropped = s.commit_on(id, &old, "dropped");
            if id == c {
                // Someone else's commit, which C has seen by taking over.
                s.push(B, &[(5, &dropped)]).await.unwrap();
                s.manage(c, &[(5, "five", true)]);
            } else {
                s.push(id, &[(5, &dropped)]).await.unwrap();
            }
            s.set(setting);
            run(&s.fx.upstream, &["branch", "-qf", "five", &old]);

            let next = s.commit_on(id, &dropped, "next");
            let cards = s.requests(id).len();
            for _ in 0..2 {
                s.refused(id, &[(5, &next)], &format!("set back to {old}"))
                    .await;
            }
            assert_eq!(s.requests(id).len(), cards);

            s.push(id, &[(5, &old)]).await.unwrap();
            let next = s.commit_on(id, &old, "next");
            let (_, result) = s.answered(id, &[(5, &next)], true, || {}).await;
            result.unwrap();
            assert_eq!(s.tip("five"), next);
        }
    }

    /// Nor does a branch that was rewritten to drop or amend a commit, with
    /// other commits on top: the session is told not to merge it, and
    /// refused when it does so all the same (AGENT-PUSH-1).
    #[tokio::test]
    async fn doesnt_bring_back_commits_a_rewrite_removed() {
        for file in ["other", "dropped"] {
            let s = Setup::new().await;
            s.set(ApprovePrPushes::AlwaysAsk);
            let up = &s.fx.upstream;
            let old = s.tip("five");
            let dropped = s.commit_on(A, &old, "dropped");
            s.push(A, &[(5, &dropped)]).await.unwrap();
            run(up, &["checkout", "-q", "five"]);
            run(up, &["reset", "-q", "--hard", &old]);
            let theirs = commit(up, file, "theirs\n");
            run(up, &["checkout", "-q", "main"]);

            let next = s.commit_on(A, &dropped, "next");
            let rebase = format!("git rebase --onto {theirs} {dropped}");
            s.refused(A, &[(5, &next)], &rebase).await;
            run(
                &s.worktree(A),
                &["merge", "-q", "--no-edit", "-X", "ours", &theirs],
            );
            let merged = head(&s.worktree(A));
            for _ in 0..2 {
                let why = format!(
                    "rewritten and is at {theirs} now, without {}",
                    short(&dropped)
                );
                s.refused(A, &[(5, &merged)], &why).await;
            }

            // Doing as told leaves the commit out and needs nothing else.
            run(&s.worktree(A), &["checkout", "-q", "--detach", &next]);
            run(
                &s.worktree(A),
                &["rebase", "-q", "--onto", &theirs, &dropped],
            );
            let rebased = head(&s.worktree(A));
            s.push(A, &[(5, &rebased)]).await.unwrap();
            assert_eq!(s.tip("five"), rebased);
            assert!(!s.fx.clone.is_ancestor(&dropped, &rebased));
            assert!(s.requests(A).is_empty());
        }
    }

    /// Nor does one that a refusal told the session to merge, when it's
    /// removed before the retry (AGENT-PUSH-1). The session's own commits
    /// still go through, and so does the merge once it named the head.
    #[tokio::test]
    async fn doesnt_bring_back_a_named_head_removed_before_the_retry() {
        let s = Setup::new().await;
        let old = s.tip("five");
        let dropped = commit_upstream(&s, "five");
        let own = s.commit_on(A, &old, "own");
        s.refused(A, &[(5, &own)], &dropped).await;
        let merged = s.merge(A, &dropped);

        // Set back to where the session last saw it.
        run(&s.fx.upstream, &["branch", "-f", "five", &old]);
        let why = format!("is at {old} now, without {}", short(&dropped));
        s.refused(A, &[(5, &merged)], &why).await;

        // Replaced with another commit.
        run(&s.fx.upstream, &["checkout", "-q", "five"]);
        let theirs = commit(&s.fx.upstream, "instead", "1\n");
        run(&s.fx.upstream, &["checkout", "-q", "main"]);
        let rebase = format!("git rebase --onto {theirs} {dropped}");
        s.refused(A, &[(5, &merged)], &rebase).await;

        run(&s.fx.upstream, &["branch", "-f", "five", &old]);
        s.push(A, &[(5, &own)]).await.unwrap();
        assert_eq!(s.tip("five"), own);

        // The push settled the heads named before it.
        let named = s.state.db.named_heads(A, "owner/name").unwrap();
        assert!(!named.contains_key(&5), "{named:?}");
    }

    /// `update_prs` neither, whichever tool named the head
    /// (AGENT-STACK-LEASE-3).
    #[tokio::test]
    async fn update_prs_doesnt_bring_back_a_named_head() {
        for by_update in [true, false] {
            let s = Setup::new().await;
            s.manage(A, &[(5, "five", false)]);
            let old = s.tip("five");
            let dropped = commit_upstream(&s, "five");
            let own = s.commit_on(A, &old, "own");
            if by_update {
                let err = s.update(A, &[(5, &own)]).await.unwrap_err();
                assert!(format!("{err:#}").contains(&dropped), "{err:#}");
            } else {
                s.refused(A, &[(5, &own)], &dropped).await;
            }
            let merged = s.merge(A, &dropped);
            run(&s.fx.upstream, &["branch", "-f", "five", &old]);

            let err = s.update(A, &[(5, &merged)]).await.unwrap_err();
            let why = format!("rewritten: it no longer has {}", short(&dropped));
            assert!(format!("{err:#}").contains(&why), "{err:#}");
            assert_eq!(s.tip("five"), old);

            // Naming the head says that the session knows.
            s.push(A, &[(5, &old)]).await.unwrap();
            s.update(A, &[(5, &merged)]).await.unwrap();
            assert_eq!(s.tip("five"), merged);
        }
    }

    /// Naming the head of a rewritten branch lets the session bring the
    /// commits back on purpose (AGENT-PUSH-1).
    #[tokio::test]
    async fn naming_a_rewritten_head_allows_the_old_commits() {
        let s = Setup::new().await;
        let old = s.tip("five");
        let dropped = s.commit_on(A, &old, "dropped");
        s.push(A, &[(5, &dropped)]).await.unwrap();
        run(&s.fx.upstream, &["branch", "-qf", "five", &old]);
        let theirs = commit_upstream(&s, "five");
        s.fx.clone.fetch_commits(std::slice::from_ref(&theirs));
        run(&s.worktree(A), &["checkout", "-q", "--detach", &dropped]);
        let merged = s.merge(A, &theirs);
        s.refused(A, &[(5, &merged)], "was rewritten").await;
        s.push(A, &[(5, &theirs)]).await.unwrap();
        s.push(A, &[(5, &merged)]).await.unwrap();
        assert_eq!(s.tip("five"), merged);
    }

    /// Commits of the trunk aren't ones that someone removed, though a
    /// rewrite can leave them out too (AGENT-PUSH-1).
    #[tokio::test]
    async fn commits_on_the_trunk_dont_count_as_removed() {
        let s = Setup::new().await;
        let up = &s.fx.upstream;
        let old = s.tip("five");
        let main = commit(up, "later", "1\n");
        s.fx.clone.fetch_commits(std::slice::from_ref(&main));
        // The session saw #5 with the trunk merged into it. Someone undid
        // the merge, and the session's own work starts from the trunk.
        run(&s.worktree(A), &["checkout", "-q", "--detach", &old]);
        run(
            &s.worktree(A),
            &["merge", "-q", "--no-ff", "--no-edit", &main],
        );
        let seen = head(&s.worktree(A));
        s.push(A, &[(5, &seen)]).await.unwrap();
        run(up, &["branch", "-qf", "five", &old]);
        let theirs = commit_upstream(&s, "five");
        s.commit_on(A, &main, "a");
        s.fx.clone.fetch_commits(std::slice::from_ref(&theirs));
        let merged = s.merge(A, &theirs);
        s.push(A, &[(5, &merged)]).await.unwrap();
        assert_eq!(s.tip("five"), merged);
    }

    /// Two sessions add commits to one PR in turn. The one that's behind
    /// is told the new head, which it merges, and only the manager stays
    /// one (AGENT-PUSH-1, AGENT-PUSH-4).
    #[tokio::test]
    async fn two_sessions_push_to_one_pr_in_turn() {
        let s = Setup::new().await;
        let old = s.tip("five");
        let theirs = s.commit_on(B, &old, "b");
        let text = s.push(B, &[(5, &theirs[..10])]).await.unwrap();
        assert!(text.contains(&format!("#5 is now at {theirs}")), "{text}");
        assert_eq!(s.tip("five"), theirs);

        let ours = s.commit_on(A, &old, "a");
        s.refused(A, &[(5, &ours)], &format!("#5 is at {theirs}"))
            .await;
        let merged = s.merge(A, &theirs);
        s.push(A, &[(5, &merged)]).await.unwrap();
        assert_eq!(s.tip("five"), merged);

        let next = s.commit_on(B, &theirs, "c");
        s.refused(B, &[(5, &next)], &merged).await;
        let next = s.merge(B, &merged);
        s.push(B, &[(5, "HEAD")]).await.unwrap();
        assert_eq!(s.tip("five"), next);

        let b = s.state.db.agent(B).unwrap().unwrap();
        assert_eq!(b.landed, None);
        let shown = s.state.db.agent_pr_list(B).unwrap();
        assert_eq!(shown.len(), 1);
        assert_eq!(shown[0].key.number, 5);
        assert!(s.mutations.lock().unwrap().is_empty());
    }

    /// A stack goes out as a whole or not at all, and a PR has to contain
    /// what's pushed to the one below it (AGENT-PUSH-1, AGENT-PUSH-2).
    #[tokio::test]
    async fn a_stack_is_pushed_as_a_whole() {
        let s = Setup::new().await;
        let (five, six) = (s.tip("five"), s.tip("six"));
        let theirs = s.commit_on(B, &six, "b");
        s.push(B, &[(6, &theirs)]).await.unwrap();

        let low = s.commit_on(A, &five, "a");
        run(&s.worktree(A), &["checkout", "-q", "--detach", &six]);
        let high = s.merge(A, &low);
        let prs = [(5, low.as_str()), (6, high.as_str())];
        s.refused(A, &prs, &format!("#6 is at {theirs}")).await;

        let apart = s.commit_on(A, &theirs, "d");
        let prs = [(5, low.as_str()), (6, apart.as_str())];
        s.refused(A, &prs, "#6 is stacked on #5").await;

        let high = s.merge(A, &low);
        s.push(A, &[(6, &high), (5, &low)]).await.unwrap();
        assert_eq!((s.tip("five"), s.tip("six")), (low, high));
    }

    /// A push that loses a race with another one changes nothing, though
    /// the check passed.
    #[tokio::test]
    async fn a_pr_that_moves_after_the_check_is_safe() {
        let s = Setup::new().await;
        let (five, six) = (s.tip("five"), s.tip("six"));
        let low = s.commit_on(A, &five, "a");
        let high = s.merge(A, &six);
        let target = |number, branch: &str, tip: &str| Target {
            number,
            title: String::new(),
            author: None,
            branch: branch.into(),
            base: String::new(),
            head: String::new(),
            tip: tip.into(),
            added: Vec::new(),
        };
        let mut targets = [target(5, "five", &low), target(6, "six", &high)];
        let known = s.known(A);
        check_tips(&s.fx.clone, &mut targets, &known).unwrap();
        let theirs = s.commit_on(B, &six, "b");
        s.push(B, &[(6, &theirs)]).await.unwrap();
        let err = push_tips(&s.fx.clone, &mut targets, &BTreeMap::new(), &known).unwrap_err();
        assert!(format!("{err:#}").contains(&theirs), "{err:#}");
        assert_eq!((s.tip("five"), s.tip("six")), (five, theirs));
    }

    #[tokio::test]
    async fn refuses_rewrites_and_prs_it_cant_push_to() {
        let s = Setup::new().await;
        let five = s.tip("five");
        let rewritten = s.commit_on(A, &s.tip("main"), "five");
        s.refused(A, &[(5, &rewritten)], "only adds commits").await;
        s.refused(A, &[], "at least one").await;
        let good = s.commit_on(A, &five, "a");
        s.refused(A, &[(5, &good), (5, &good)], "only have one")
            .await;
        s.refused(A, &[(5, "--help")], "doesn't name a commit")
            .await;
        s.refused(A, &[(9, &good)], "can't find").await;
        for (field, value, why) in [
            ("isCrossRepository", json!(true), "comes from a fork"),
            ("state", json!("CLOSED"), "#5 is closed"),
            ("state", json!("MERGED"), "#5 is merged"),
        ] {
            let old = s.nodes.lock().unwrap()[&5].clone();
            s.nodes.lock().unwrap().get_mut(&5).unwrap()[field] = value;
            s.refused(A, &[(5, &good)], why).await;
            s.nodes.lock().unwrap().insert(5, old);
        }
        let review = "cccccccc-2222-4333-8444-555555555555";
        s.session(review, &five, |a| a.kind = SessionKind::AutoReview);
        s.refused(review, &[(5, &good)], agent::UNATTENDED_DENIAL)
            .await;
        assert_eq!(s.tip("five"), five);
        s.push(A, &[(5, &good)]).await.unwrap();
    }

    /// Who is asked under each setting (AGENT-PUSH-3).
    #[tokio::test]
    async fn follows_the_approval_setting() {
        use ApprovePrPushes::{AlwaysAsk, NeverAsk, UnlessMine};
        let s = Setup::new().await;
        s.state.set_viewer("me");
        let mut n = 0;
        for (setting, six_by, asks) in [
            (AlwaysAsk, "me", true),
            (UnlessMine, "me", false),
            (UnlessMine, "them", true),
            (NeverAsk, "them", false),
        ] {
            s.set(setting);
            s.nodes.lock().unwrap().get_mut(&6).unwrap()["author"]["login"] = six_by.into();
            n += 1;
            let low = s.commit_on(B, &s.tip("five"), &format!("low{n}"));
            run(
                &s.worktree(B),
                &["checkout", "-q", "--detach", &s.tip("six")],
            );
            let high = s.merge(B, &low);
            let prs = [(5, low.as_str()), (6, high.as_str())];
            if asks {
                let (card, result) = s.answered(B, &prs, false, || {}).await;
                let card = card.expect("no card");
                assert!(card.contains(short(&low)), "{card}");
                assert!(
                    card.contains("\"pr\":5") && card.contains("\"pr\":6"),
                    "{card}"
                );
                assert!(result.is_err());
                assert_ne!(s.tip("five"), low);
                let (_, result) = s.answered(B, &prs, true, || {}).await;
                result.unwrap();
            } else {
                // Shown in the transcript, but allowed already.
                s.push(B, &prs).await.unwrap();
            }
            assert_eq!((s.tip("five"), s.tip("six")), (low, high));
        }

        // A refused push shows no card.
        s.set(AlwaysAsk);
        let before = s.requests(B).len();
        let bad = s.commit_on(B, &s.tip("main"), "bad");
        s.refused(B, &[(5, &bad)], "only adds commits").await;
        assert_eq!(s.requests(B).len(), before);
    }

    /// The manager isn't asked once it opened or pushed to the PR; one
    /// that took it over is asked the first time, and one that started
    /// from it every time (AGENT-PUSH-3).
    #[tokio::test]
    async fn asks_only_about_prs_that_arent_the_sessions_own() {
        let s = Setup::new().await;
        s.set(ApprovePrPushes::AlwaysAsk);
        let own = s.commit_on(A, &s.tip("five"), "a");
        s.push(A, &[(5, &own)]).await.unwrap();
        assert!(s.requests(A).is_empty());

        s.manage(B, &[(5, "five", true)]);
        for (file, asks) in [("b", true), ("c", false)] {
            let next = s.commit_on(B, &s.tip("five"), file);
            let (card, result) = s.answered(B, &[(5, &next)], true, || {}).await;
            result.unwrap();
            assert_eq!(card.is_some(), asks);
        }

        let started = "cccccccc-2222-4333-8444-555555555555";
        s.session(started, &s.tip("five"), |a| a.pr = Some(5));
        s.manage(started, &[(5, "five", false)]);
        s.state
            .db
            .take_prs(
                started,
                "owner/name",
                &s.state.db.agent(started).unwrap().unwrap().landed.unwrap(),
                Some(5),
            )
            .unwrap();
        for file in ["d", "e"] {
            let next = s.commit_on(started, &s.tip("five"), file);
            let (card, result) = s.answered(started, &[(5, &next)], true, || {}).await;
            result.unwrap();
            assert!(card.is_some());
        }
    }

    /// What changed while the card was open counts: the PR merged, moved,
    /// or the name the agent gave stands for another commit.
    #[tokio::test]
    async fn checks_again_after_the_card() {
        let s = Setup::new().await;
        s.set(ApprovePrPushes::AlwaysAsk);
        let five = s.tip("five");
        let shown = s.commit_on(B, &five, "b");
        let (_, result) = s
            .answered(B, &[(5, "HEAD")], true, || {
                commit(&s.worktree(B), "later", "new\n");
            })
            .await;
        result.unwrap();
        assert_eq!(s.tip("five"), shown);

        let next = s.commit_on(B, &shown, "c");
        let (_, result) = s
            .answered(B, &[(5, &next)], true, || {
                s.nodes.lock().unwrap().get_mut(&5).unwrap()["state"] = "MERGED".into();
            })
            .await;
        assert!(format!("{:#}", result.unwrap_err()).contains("merged"));
        assert_eq!(s.tip("five"), shown);
        s.nodes.lock().unwrap().get_mut(&5).unwrap()["state"] = "OPEN".into();

        // A session that only pushed to the PR takes it over.
        let (_, result) = s
            .answered(A, &[(6, &s.commit_on(A, &s.tip("six"), "x"))], true, || {})
            .await;
        result.unwrap();
        let (_, result) = s
            .answered(B, &[(5, &next)], true, || {
                s.manage(B, &[(5, "five", false)]);
            })
            .await;
        assert!(format!("{:#}", result.unwrap_err()).contains("changed while"));
        assert_eq!(s.tip("five"), shown);
    }

    /// `update_prs` neither replaces nor closes over another session's
    /// commits, also when it's tried again, until the session has merged
    /// them (AGENT-STACK-LEASE-3).
    #[tokio::test]
    async fn update_prs_keeps_another_sessions_commits() {
        let s = Setup::new().await;
        let (main, six) = (s.tip("main"), s.tip("six"));
        let theirs = s.commit_on(B, &six, "b");
        s.push(B, &[(6, &theirs)]).await.unwrap();

        // Amended commits, and a call that leaves #6 out.
        let low = s.commit_on(A, &main, "five");
        for with_six in [true, true, false, false] {
            let high = s.commit_on(A, &low, "six");
            let mut prs = vec![(5, low.as_str()), (6, high.as_str())];
            if !with_six {
                run(&s.worktree(A), &["checkout", "-q", "--detach", &low]);
                prs.pop();
            }
            let five = s.tip("five");
            let err = format!("{:#}", s.update(A, &prs).await.unwrap_err());
            assert!(err.contains(&format!("six is at {theirs}")), "{err}");
            assert_eq!((s.tip("five"), s.tip("six")), (five, theirs.clone()));
        }
        assert!(s.mutations.lock().unwrap().is_empty());

        // A push that names their head counts it as seen, but isn't one.
        run(&s.worktree(A), &["checkout", "-q", "--detach", &six]);
        let same = s.merge(A, &theirs);
        assert_eq!(same, theirs);
        let text = s.push(A, &[(6, &same)]).await.unwrap();
        assert!(text.contains("already"), "{text}");
        let db = &s.state.db;
        assert_eq!(db.seen_heads(A, "owner/name").unwrap()[&6], theirs);
        s.push(A, &[(5, &s.tip("five"))]).await.unwrap();
        let theirs = s.commit_on(B, &theirs, "c");
        s.push(B, &[(6, &theirs)]).await.unwrap();

        // Merged and pushed, the commits are the session's to replace.
        s.commit_on(A, &six, "a");
        let merged = s.merge(A, &theirs);
        s.push(A, &[(6, &merged)]).await.unwrap();
        let high = s.commit_on(A, &low, "six");
        s.update(A, &[(5, &low), (6, &high)]).await.unwrap();
        assert_eq!((s.tip("five"), s.tip("six")), (low.clone(), high));

        // And to close.
        run(&s.worktree(A), &["checkout", "-q", "--detach", &low]);
        let _ = s.update(A, &[(5, &low)]).await;
        assert!(!s.mutations.lock().unwrap().is_empty());
    }

    /// A tip that contains another session's commits goes through without
    /// `push_prs`, for a PR the session took over too.
    #[tokio::test]
    async fn update_prs_takes_a_tip_that_contains_the_head() {
        for taken in [false, true] {
            let s = Setup::new().await;
            s.manage(A, &[(5, "five", taken)]);
            let theirs = s.commit_on(B, &s.tip("five"), "b");
            s.push(B, &[(5, &theirs)]).await.unwrap();
            let tip = s.commit_on(A, &theirs, "a");
            s.update(A, &[(5, &tip)]).await.unwrap();
            assert_eq!(s.tip("five"), tip);
        }
    }

    /// `update_prs` replaces commits as before after the session's own
    /// `push_prs`, for a PR it took over too, and for a session from
    /// before heads were recorded.
    #[tokio::test]
    async fn update_prs_works_after_push_prs() {
        for taken in [false, true] {
            let s = Setup::new().await;
            s.manage(A, &[(5, "five", taken)]);
            let next = s.commit_on(A, &s.tip("five"), "a");
            s.push(A, &[(5, &next)]).await.unwrap();
            let amended = s.commit_on(A, &s.tip("main"), "amended");
            s.update(A, &[]).await.unwrap();
            assert_eq!(s.tip("five"), amended);
        }

        let s = Setup::new().await;
        let old = "cccccccc-2222-4333-8444-555555555555";
        s.session(old, &s.tip("main"), |_| {});
        let landed = Landed::PullRequest {
            number: 5,
            url: "u".into(),
            branch: "five".into(),
        };
        s.state.db.set_agent_landed(old, &landed).unwrap();
        let replaced = s.commit_on(old, &s.tip("main"), "old");
        s.update(old, &[(5, &replaced)]).await.unwrap();
        assert_eq!(s.tip("five"), replaced);
    }

    /// A branch that someone set back to drop a commit isn't one that was
    /// only rebased: `update_prs` doesn't bring the commit back, whether or
    /// not its tip contains the branch's head, until the session named that
    /// head (AGENT-STACK-LEASE-3).
    #[tokio::test]
    async fn update_prs_doesnt_undo_a_rewind() {
        for (taken, rebased) in [(false, false), (false, true), (true, false), (true, true)] {
            let s = Setup::new().await;
            let old = s.tip("five");
            let dropped = s.commit_on(A, &old, "dropped");
            s.push(A, &[(5, &dropped)]).await.unwrap();
            s.manage(A, &[(5, "five", taken)]);
            run(&s.fx.upstream, &["branch", "-qf", "five", &old]);

            let from = if rebased { s.tip("main") } else { old.clone() };
            let amended = s.commit_on(A, &from, "dropped");
            for _ in 0..2 {
                let err = s.update(A, &[(5, &amended)]).await;
                let err = format!("{:#}", err.expect_err("pushed"));
                assert!(err.contains(&format!("set back to {old}")), "{err}");
                assert_eq!(s.tip("five"), old);
            }
            s.push(A, &[(5, &old)]).await.unwrap();
            s.update(A, &[(5, &amended)]).await.unwrap();
            assert_eq!(s.tip("five"), amended);
        }

        // A push that drops the commit too has nothing to bring back, e.g.
        // when it's tried again after the connection was lost.
        let s = Setup::new().await;
        let old = s.tip("five");
        let dropped = s.commit_on(A, &old, "dropped");
        s.push(A, &[(5, &dropped)]).await.unwrap();
        s.manage(A, &[(5, "five", false)]);
        s.state
            .db
            .record_seen(A, "owner/name", &[(5, dropped)])
            .unwrap();
        run(&s.fx.upstream, &["branch", "-qf", "five", &old]);
        run(&s.worktree(A), &["checkout", "-q", "--detach", &old]);
        s.update(A, &[(5, &old)]).await.unwrap();
        assert_eq!(s.tip("five"), old);
    }

    /// Nor does `update_prs` bring back a commit that someone dropped before
    /// pushing others, though its tip contains the branch's head
    /// (AGENT-STACK-LEASE-3).
    #[tokio::test]
    async fn update_prs_doesnt_bring_back_commits_a_rewrite_removed() {
        for taken in [false, true] {
            let s = Setup::new().await;
            let old = s.tip("five");
            let dropped = s.commit_on(A, &old, "dropped");
            s.push(A, &[(5, &dropped)]).await.unwrap();
            s.manage(A, &[(5, "five", taken)]);
            run(&s.fx.upstream, &["branch", "-qf", "five", &old]);
            let theirs = commit_upstream(&s, "five");
            s.fx.clone.fetch_commits(std::slice::from_ref(&theirs));

            run(&s.worktree(A), &["checkout", "-q", "--detach", &dropped]);
            let merged = s.merge(A, &theirs);
            for tip in [&dropped, &merged] {
                run(&s.worktree(A), &["checkout", "-q", "--detach", tip]);
                let err = s.update(A, &[(5, tip)]).await;
                let err = format!("{:#}", err.expect_err("pushed"));
                let why = format!("rewritten: it no longer has {}", short(&dropped));
                assert!(err.contains(&why), "{err}");
                assert_eq!(s.tip("five"), theirs);
            }

            let next = s.commit_on(A, &theirs, "next");
            s.update(A, &[(5, &next)]).await.unwrap();
            assert_eq!(s.tip("five"), next);
        }
    }

    /// The push itself only goes through while each branch is where it was
    /// checked: one that was set back or deleted since doesn't get the
    /// removed commits back, not even through a PR listed at its own head or
    /// one stacked on it (AGENT-PUSH-2).
    #[tokio::test]
    async fn the_push_is_leased_on_the_checked_heads() {
        let s = Setup::new().await;
        let up = &s.fx.upstream;
        let (old, six) = (s.tip("five"), s.tip("six"));
        let dropped = s.commit_on(B, &old, "dropped");
        s.push(B, &[(5, &dropped)]).await.unwrap();
        let next = s.commit_on(B, &dropped, "next");
        s.commit_on(B, &six, "high");
        let high = s.merge(B, &dropped);
        let target = |number, branch: &str, base: &str, tip: &str| Target {
            number,
            title: String::new(),
            author: None,
            branch: branch.into(),
            base: base.into(),
            head: String::new(),
            tip: tip.into(),
            added: Vec::new(),
        };
        let repo = &s.fx.clone;
        let (none, known) = (BTreeMap::new(), s.known(B));
        for named in [false, true] {
            let checked = || {
                run(up, &["branch", "-qf", "five", &dropped]);
                let mut targets = match named {
                    false => vec![target(5, "five", "main", &next)],
                    true => vec![
                        target(5, "five", "main", &dropped),
                        target(6, "six", "five", &high),
                    ],
                };
                check_tips(repo, &mut targets, &known).unwrap();
                targets
            };

            let mut targets = checked();
            run(up, &["branch", "-qf", "five", &old]);
            let err = push_tips(repo, &mut targets, &none, &known).expect_err("pushed");
            let err = format!("{err:#}");
            assert!(err.contains(&format!("set back to {old}")), "{err}");
            assert_eq!((s.tip("five"), s.tip("six")), (old.clone(), six.clone()));

            let mut targets = checked();
            run(up, &["branch", "-qD", "five"]);
            let err = push_tips(repo, &mut targets, &none, &known).expect_err("pushed");
            let err = format!("{err:#}");
            assert!(err.contains("isn't on GitHub anymore"), "{err}");
            assert_eq!(run(up, &["branch", "--list", "five"]), "");
            assert_eq!(s.tip("six"), six);
        }
    }

    /// A PR that merges while the call waits for the git lock gets no push
    /// (AGENT-PUSH-1).
    #[tokio::test]
    async fn refuses_a_pr_that_merges_during_the_wait_for_the_lock() {
        let s = Setup::new().await;
        let five = s.tip("five");
        // The manager isn't asked, so its call checks the PR only once.
        let next = s.commit_on(A, &five, "next");
        let cloned = s.state.repos["owner/name"].clone();
        let guard = cloned.git_lock.lock().await;
        let prs = [(5, next.as_str())];
        let push = s.push(A, &prs);
        tokio::pin!(push);
        let wait = tokio::time::timeout(Duration::from_millis(300), &mut push);
        assert!(wait.await.is_err(), "didn't wait for the lock");
        s.nodes.lock().unwrap().get_mut(&5).unwrap()["state"] = "MERGED".into();
        drop(guard);
        let err = format!("{:#}", push.await.expect_err("pushed"));
        assert!(err.contains("#5 is merged"), "{err}");
        assert_eq!(s.tip("five"), five);
    }

    /// Naming the head of a PR that is new to the session counts it as
    /// seen, so a later rewind isn't undone, though the PR doesn't join the
    /// session's (AGENT-PUSH-1).
    #[tokio::test]
    async fn remembers_the_named_head_of_a_new_pr() {
        let s = Setup::new().await;
        let old = s.tip("five");
        let dropped = s.commit_on(A, &old, "dropped");
        s.push(A, &[(5, &dropped)]).await.unwrap();

        s.push(B, &[(5, &dropped)]).await.unwrap();
        assert!(s.state.db.agent_pr_list(B).unwrap().is_empty());
        run(&s.fx.upstream, &["branch", "-qf", "five", &old]);
        let next = s.commit_on(B, &dropped, "next");
        s.refused(B, &[(5, &next)], &format!("set back to {old}"))
            .await;
    }

    /// GitHub's rebase of a commit is still a copy when the lines around its
    /// change are different now, which changes the patch-id. An amend on top
    /// of that isn't (AGENT-STACK-LEASE-3).
    #[tokio::test]
    async fn a_rebase_next_to_changed_lines_is_only_a_rebase() {
        let s = Setup::new().await;
        let up = &s.fx.upstream;
        let lines = |changed: &[(usize, &str)]| -> String {
            (1..=30)
                .map(|n| match changed.iter().find(|(at, _)| *at == n) {
                    Some((_, text)) => format!("{text}\n"),
                    None => format!("line {n}\n"),
                })
                .collect()
        };
        let base = commit(up, "file", &lines(&[]));
        let old = commit(up, "file", &lines(&[(17, "ours")]));
        run(up, &["checkout", "-q", "--detach", &base]);
        let trunk = commit(up, "file", &lines(&[(19, "theirs")]));
        run(up, &["cherry-pick", &old]);
        let new = head(up);
        std::fs::write(up.join("file"), lines(&[(17, " ours"), (19, "theirs")])).unwrap();
        run(up, &["commit", "-qa", "--amend", "--no-edit"]);
        let amended = head(up);

        let repo = &s.fx.clone;
        let shas = [old.clone(), trunk.clone(), new.clone(), amended.clone()];
        assert!(repo.fetch_commits(&shas).is_empty());
        let patch = |sha: &str| repo.diff_patch_id(&format!("{sha}^"), sha).unwrap();
        assert_ne!(patch(&old), patch(&new));
        assert!(repo.only_replays(&old, &new, &trunk));
        assert!(!repo.only_replays(&old, &amended, &trunk));
    }

    /// GitHub rebases a stack whose bottom PR merged, which doesn't keep the
    /// session from pushing its own rebased commits, but anything added to
    /// GitHub's does.
    #[tokio::test]
    async fn update_prs_replaces_a_stack_github_rebased() {
        for added in ["none", "commit", "merge", "whitespace", "message"] {
            let s = Setup::new().await;
            let up = &s.fx.upstream;
            let six = s.tip("six");
            run(up, &["merge", "-q", "--squash", "five"]);
            run(up, &["commit", "-qm", "Squashed"]);
            run(up, &["checkout", "-q", "six"]);
            run(up, &["rebase", "-q", "--onto", "main", "five"]);
            match added {
                "commit" => drop(commit(up, "other", "1\n")),
                "merge" => {
                    run(up, &["checkout", "-qb", "side", "main"]);
                    commit(up, "six", "their fix\n");
                    run(up, &["checkout", "-q", "six"]);
                    run(up, &["merge", "-q", "-s", "ours", "--no-edit", "side"]);
                }
                "whitespace" => {
                    std::fs::write(up.join("six"), " 1\n").unwrap();
                    run(up, &["commit", "-qa", "--amend", "--no-edit"]);
                }
                "message" => drop(run(up, &["commit", "-q", "--amend", "-m", "reworded"])),
                _ => {}
            }
            run(up, &["checkout", "-q", "main"]);
            commit(up, "later", "1\n");
            {
                let mut nodes = s.nodes.lock().unwrap();
                nodes.get_mut(&5).unwrap()["state"] = "MERGED".into();
                nodes.get_mut(&6).unwrap()["baseRefName"] = "main".into();
            }
            let theirs = s.tip("six");
            assert_ne!(theirs, six);
            let main = s.tip("main");
            s.fx.clone.fetch_commits(std::slice::from_ref(&main));
            run(&s.worktree(A), &["checkout", "-q", "--detach", &main]);
            run(&s.worktree(A), &["cherry-pick", &six]);
            let ours = head(&s.worktree(A));
            let result = s.update(A, &[(6, &ours)]).await;
            assert_eq!(result.is_ok(), added == "none", "{added}: {result:?}");
            assert_eq!(s.tip("six"), if added == "none" { ours } else { theirs });
        }
    }

    /// A fast-forward to another session's commits, which needs no push,
    /// neither shows a card nor makes a PR the session's own.
    #[tokio::test]
    async fn naming_a_prs_own_head_isnt_a_push() {
        let s = Setup::new().await;
        s.set(ApprovePrPushes::AlwaysAsk);
        s.push(B, &[(5, &s.tip("five"))]).await.unwrap();
        assert!(s.requests(B).is_empty());
        assert!(s.state.db.agent_pr_list(B).unwrap().is_empty());

        s.manage(B, &[(5, "five", true)]);
        let theirs = commit_upstream(&s, "five");
        // The refusal fetches the head.
        let behind = s.commit_on(B, &s.tip("six"), "behind");
        s.refused(B, &[(5, &behind)], &theirs).await;
        s.push(B, &[(5, &theirs)]).await.unwrap();
        let b = s.state.db.agent(B).unwrap().unwrap();
        assert_eq!(agent::landed_prs(&b)[0].lease, Some(theirs.clone()));
        let next = s.commit_on(B, &theirs, "b");
        let (card, _) = s.answered(B, &[(5, &next)], true, || {}).await;
        assert!(card.is_some());
    }

    fn commit_upstream(s: &Setup, branch: &str) -> String {
        run(&s.fx.upstream, &["checkout", "-q", branch]);
        let sha = commit(&s.fx.upstream, "theirs", "1\n");
        run(&s.fx.upstream, &["checkout", "-q", "main"]);
        sha
    }

    /// A session that only pushed to a PR goes on updating its own ones
    /// without naming them.
    #[tokio::test]
    async fn update_prs_works_for_a_session_that_only_pushed() {
        let s = Setup::new().await;
        s.manage(B, &[(6, "six", false)]);
        s.nodes.lock().unwrap().get_mut(&6).unwrap()["baseRefName"] = "main".into();
        let next = s.commit_on(B, &s.tip("five"), "b");
        s.push(B, &[(5, &next)]).await.unwrap();
        let own = s.commit_on(B, &s.tip("main"), "own");
        s.update(B, &[]).await.unwrap();
        assert_eq!((s.tip("five"), s.tip("six")), (next, own));
        // Managing the PR ends that, so losing it is noticed again.
        assert_eq!(s.state.db.open_own_prs(B, "owner/name").unwrap(), [6]);
        s.manage(B, &[(5, "five", true)]);
        assert_eq!(s.state.db.open_own_prs(B, "owner/name").unwrap(), [5, 6]);
    }
}
