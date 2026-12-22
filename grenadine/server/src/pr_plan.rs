//! Plans which of the session's commits go into which pull requests when
//! `update_prs` lands them: each PR takes the commits up to its tip that
//! the PR below it doesn't have, and is either an open one of the
//! session's or a new one. The `prs` argument names each PR's tip commit
//! by SHA, so PRs can be added, left out, reordered and given several
//! commits anywhere; `default_specs` works the tips out without it.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Result, bail};
use grenadine_core::api::Stack;
use serde::Deserialize;

use crate::agent::stack_branch;
use crate::db::AssociatedPr;
use crate::github::GhStack;

/// One entry of `update_prs`'s `prs` argument: the tip commit of a PR,
/// the one `pr` names or a new one when `pr` is omitted. The PR takes the
/// commits after the previous entry's tip up to `commit`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct PrSpec {
    /// A full or abbreviated SHA of one of the session's commits.
    pub commit: String,
    #[serde(default)]
    pub pr: Option<u64>,
    /// The branch a new pull request's commits are pushed to; only with
    /// `pr` omitted.
    #[serde(default)]
    pub branch: Option<String>,
    /// The PR's title; omitted, an open PR keeps its own, and a new one
    /// gets its first commit's.
    #[serde(default)]
    pub title: Option<String>,
    /// The PR's description, like `title`.
    #[serde(default)]
    pub description: Option<String>,
}

/// A commit of the worktree that the stack's base doesn't have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub sha: String,
    pub parents: Vec<String>,
    pub message: String,
}

impl Commit {
    fn is_merge(&self) -> bool {
        self.parents.len() > 1
    }
}

/// Those of `commits` that `tip` contains, itself included; none when
/// `tip` isn't one of them.
pub fn reachable(commits: &[Commit], tip: &str) -> BTreeSet<String> {
    let by_sha: HashMap<&str, &Commit> = commits.iter().map(|c| (c.sha.as_str(), c)).collect();
    let mut seen = BTreeSet::new();
    let mut next = vec![tip];
    while let Some(sha) = next.pop() {
        if let Some(c) = by_sha.get(sha)
            && seen.insert(c.sha.clone())
        {
            next.extend(c.parents.iter().map(String::as_str));
        }
    }
    seen
}

/// One PR of the stack: its tip commit `sha`, how many `commits` it has,
/// the `message` of its first commit, which titles a new PR, and the PR
/// it is, an open one of the session's or a new one (`pr: None`) on
/// `branch`. `title` and `description` replace the PR's text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Planned {
    pub sha: String,
    pub commits: usize,
    pub message: String,
    pub branch: String,
    pub pr: Option<AssociatedPr>,
    pub title: Option<String>,
    pub description: Option<String>,
}

/// `numbers` as "#1, #2".
pub fn list(numbers: &[u64]) -> String {
    numbers
        .iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `commits` as a list for the agent, one line each.
pub fn commit_list(commits: &[Commit]) -> String {
    commits
        .iter()
        .map(|c| {
            format!(
                "- {} {}",
                short(&c.sha),
                c.message.lines().next().unwrap_or_default()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The `prs` argument for a call without one, and whether it can be used
/// as it is; if not, it's only what the agent is shown as a suggestion.
///
/// `open` is the session's open PRs, bottom first, and `heads` where the
/// session last saw them. While the worktree still contains all of these
/// heads they are the PRs' tips, and commits on top could go into the top
/// PR or into new ones, which only the agent knows. Otherwise something
/// was rewritten, and the commits map by position when there are as many
/// as PRs, unless `closed`: then a PR that was closed left a gap.
/// `known` is the commits of PRs the call leaves out.
pub fn default_specs(
    commits: &[Commit],
    open: &[AssociatedPr],
    heads: &BTreeMap<u64, String>,
    known: &BTreeSet<String>,
    closed: bool,
) -> (Vec<PrSpec>, bool) {
    let spec = |commit: &str, pr: Option<u64>| PrSpec {
        commit: commit.to_owned(),
        pr,
        ..PrSpec::default()
    };
    if let Some(mut specs) = specs_at_heads(commits, open, heads) {
        let top = specs.last().map(|s| s.commit.clone()).unwrap_or_default();
        let has = reachable(commits, &top);
        let rest: Vec<&Commit> = commits
            .iter()
            .filter(|c| !has.contains(&c.sha) && !known.contains(&c.sha))
            .collect();
        if rest.is_empty() {
            return (specs, true);
        }
        // A merge brings something into the PRs that are there.
        if rest.iter().any(|c| c.is_merge()) {
            if let (Some(last), Some(head)) = (specs.last_mut(), rest.last()) {
                last.commit = head.sha.clone();
            }
        } else {
            specs.extend(rest.iter().map(|c| spec(&c.sha, None)));
        }
        return (specs, false);
    }
    let own: Vec<&Commit> = commits.iter().filter(|c| !known.contains(&c.sha)).collect();
    let specs = own
        .iter()
        .enumerate()
        .map(|(i, c)| spec(&c.sha, open.get(i).map(|pr| pr.number)))
        .collect();
    let one_each = own.len() == open.len() && !own.iter().any(|c| c.is_merge());
    (specs, one_each && !closed)
}

/// `open`'s PRs with their `heads` as tips, when all of these are among
/// `commits` and each contains the one before it.
fn specs_at_heads(
    commits: &[Commit],
    open: &[AssociatedPr],
    heads: &BTreeMap<u64, String>,
) -> Option<Vec<PrSpec>> {
    let mut below = BTreeSet::new();
    let mut specs = Vec::new();
    for pr in open {
        let head = heads.get(&pr.number)?;
        let has = reachable(commits, head);
        if has.is_empty() || below.contains(head) || !below.is_subset(&has) {
            return None;
        }
        below = has;
        specs.push(PrSpec {
            commit: head.clone(),
            pr: Some(pr.number),
            ..PrSpec::default()
        });
    }
    (!specs.is_empty()).then_some(specs)
}

/// Matches `commits` (oldest first) to the session's `open` PRs and new
/// ones as `specs` says, bottom first. `taken` is the branch of every PR
/// the session ever had: a new PR must not take one, since the branch may
/// still serve another PR. `known` is the commits of PRs the call leaves
/// out, which may stay on top of the last tip.
pub fn plan_prs(
    session_branch: &str,
    commits: &[Commit],
    open: &[AssociatedPr],
    taken: &[String],
    known: &BTreeSet<String>,
    specs: &[PrSpec],
) -> Result<Vec<Planned>> {
    let expected = commit_list(commits);
    if specs.is_empty() {
        bail!(
            "`prs` must name each pull request's tip commit, bottom first; the commits are:\n\
             {expected}"
        );
    }
    let mut planned: Vec<Planned> = Vec::with_capacity(specs.len());
    let mut below: BTreeSet<String> = BTreeSet::new();
    for spec in specs {
        let hex = spec.commit.len() >= 7 && spec.commit.chars().all(|c| c.is_ascii_hexdigit());
        let found = commits
            .iter()
            .find(|c| hex && c.sha.starts_with(&spec.commit) && !below.contains(&c.sha));
        let Some(tip) = found else {
            bail!(
                "`{}` doesn't name a commit above the previous entry's; `prs` names each pull \
                 request's tip commit, bottom first, and the commits are:\n{expected}",
                spec.commit,
            );
        };
        let has = reachable(commits, &tip.sha);
        if let Some(previous) = planned.last()
            && !below.is_subset(&has)
        {
            bail!(
                "`{}` doesn't contain `{}`, the tip of the pull request below it; merge that one \
                 into it first, e.g. with `git merge`",
                short(&tip.sha),
                short(&previous.sha),
            );
        }
        let pr = match spec.pr {
            None => None,
            Some(number) => match open.iter().find(|pr| pr.number == number) {
                Some(_)
                    if planned
                        .iter()
                        .any(|p| p.pr.as_ref().is_some_and(|pr| pr.number == number)) =>
                {
                    bail!("#{number} can only have one tip commit in `prs`")
                }
                Some(pr) => Some(pr.clone()),
                None => bail!("{}", not_associated(number)),
            },
        };
        let branch = match (&pr, &spec.branch) {
            (Some(pr), Some(_)) => bail!(
                "a pull request's branch can't change; drop `branch` from the entry for #{}",
                pr.number
            ),
            (Some(pr), None) => pr.branch.clone(),
            // A branch the agent picked: it must be new, like a generated
            // one.
            (None, Some(branch)) => {
                if planned.iter().any(|p| p.branch == *branch) {
                    bail!("two pull requests can't share the branch `{branch}`");
                }
                // Any branch a PR of the session ever used may still be
                // that PR's head.
                if taken.contains(branch) {
                    bail!(
                        "a pull request of this session already uses the branch `{branch}`; pick \
                         another one"
                    );
                }
                branch.clone()
            }
            (None, None) => (0..)
                .map(|k| stack_branch(session_branch, k))
                .find(|b| !taken.contains(b) && planned.iter().all(|p| p.branch != *b))
                .unwrap(),
        };
        if spec.title.as_ref().is_some_and(|t| t.trim().is_empty()) {
            bail!("the `title` for `{}` is empty", spec.commit);
        }
        let own: Vec<&Commit> = commits
            .iter()
            .filter(|c| has.contains(&c.sha) && !below.contains(&c.sha))
            .collect();
        let first = own.iter().find(|c| !c.is_merge()).unwrap_or(&own[0]);
        planned.push(Planned {
            sha: tip.sha.clone(),
            commits: own.len(),
            message: first.message.clone(),
            branch,
            pr,
            title: spec.title.clone(),
            description: spec.description.clone(),
        });
        below = has;
    }
    let above: Vec<Commit> = commits
        .iter()
        .filter(|c| !below.contains(&c.sha) && !known.contains(&c.sha))
        .cloned()
        .collect();
    if let Some(top) = above.last() {
        bail!(
            "the last entry of `prs` must be the top commit, {}, or these commits would go into \
             no pull request:\n{}\nIf they belong to a pull request this call leaves out, take \
             them off HEAD first, e.g. with `git reset --keep {}`; the commits are:\n{expected}",
            short(&top.sha),
            commit_list(&above),
            planned.last().map(|p| short(&p.sha)).unwrap_or_default(),
        );
    }
    Ok(planned)
}

/// Why `update_prs` can't do anything to the PR `number`.
pub fn not_associated(number: u64) -> String {
    format!(
        "#{number} isn't one of this session's open pull requests; join it with manage_prs \
         first, if it's stacked with them"
    )
}

/// An open PR of a session with its head branch and the branch it merges
/// into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Based {
    pub number: u64,
    pub branch: String,
    pub base: String,
}

/// Splits `prs` into runs in which each PR is stacked on the one before
/// it, bottom first. One run means they're a single chain. A fork ends a
/// run, and each of its branches starts one.
pub fn runs(prs: &[Based]) -> Vec<Vec<u64>> {
    // A PR from a fork's `main` into `main` isn't stacked on itself.
    let parent = |pr: &Based| {
        prs.iter()
            .find(|p| p.branch == pr.base && p.number != pr.number)
            .map(|p| p.number)
    };
    let children = |number: u64| -> Vec<u64> {
        prs.iter()
            .filter(|p| parent(p) == Some(number) && p.number != number)
            .map(|p| p.number)
            .collect()
    };
    prs.iter()
        .filter(|p| match parent(p) {
            None => true,
            Some(on) => children(on).len() > 1,
        })
        .map(|p| {
            let mut run = vec![p.number];
            while let [one] = children(run[run.len() - 1])[..] {
                run.push(one);
            }
            run
        })
        .collect()
}

/// The open PRs stacked on a PR, as far as they go one on another.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Above {
    /// Each one on the one before it, bottom first; empty when nothing is
    /// stacked on the PR.
    Linear(Vec<u64>),
    /// `at`, the PR itself or one of the chain above it, has several open
    /// `children`, so the stack has no single top.
    Fork { at: u64, children: Vec<u64> },
}

/// The open PRs of `stack` whose parent is `number`.
pub fn open_children(stack: &Stack, number: u64) -> Vec<u64> {
    stack
        .prs
        .iter()
        .filter(|p| p.parent == Some(number) && p.state == "OPEN")
        .map(|p| p.number)
        .collect()
}

/// Walks up `stack` from `number` along its open PRs.
pub fn chain_above(stack: &Stack, number: u64) -> Above {
    let mut chain = Vec::new();
    let mut at = number;
    loop {
        match open_children(stack, at).as_slice() {
            [] => return Above::Linear(chain),
            [one] => {
                chain.push(*one);
                at = *one;
            }
            many => {
                return Above::Fork {
                    at,
                    children: many.to_vec(),
                };
            }
        }
    }
}

/// Orders `members`, PRs of `stack`, bottom first, when they're one
/// linear run of open PRs, each the parent of the next; otherwise says
/// why they aren't.
pub fn chain(stack: &Stack, members: &[u64]) -> Result<Vec<u64>> {
    for n in members {
        match stack.prs.iter().find(|p| p.number == *n) {
            Some(p) if p.state == "OPEN" => {}
            Some(_) => bail!("#{n} isn't open"),
            None => bail!(
                "#{n} isn't in the stack as Grenadine last synced it; try again after the next \
                 sync"
            ),
        }
    }
    let parent = |n: u64| stack.prs.iter().find(|p| p.number == n)?.parent;
    let bottoms: Vec<u64> = members
        .iter()
        .filter(|n| !parent(**n).is_some_and(|p| members.contains(&p)))
        .copied()
        .collect();
    let [bottom] = bottoms[..] else {
        bail!(
            "{} don't make one contiguous chain of pull requests, each stacked on the one \
             before it: {} each start a chain of their own",
            list(members),
            list(&bottoms)
        );
    };
    let mut ordered = vec![bottom];
    loop {
        let top = *ordered.last().unwrap();
        let kids: Vec<u64> = members
            .iter()
            .filter(|n| parent(**n) == Some(top))
            .copied()
            .collect();
        match kids.as_slice() {
            [] => break,
            [one] => ordered.push(*one),
            many => bail!(
                "{} are all stacked on #{top}, so they don't make one linear chain; a session \
                 works on a single chain of pull requests",
                list(many)
            ),
        }
    }
    Ok(ordered)
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// What to do with the GitHub stack a session's PRs make after landing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StackOp {
    /// Nothing changes.
    Keep,
    /// The PRs get a new stack, bottom first.
    Create(Vec<u64>),
    /// `prs` go on top of `stack`.
    Add { stack: u64, prs: Vec<u64> },
    /// `stack` (whose open PRs are `old`, bottom first) comes apart and
    /// `new` becomes a stack if it has 2 or more PRs.
    Rebuild {
        stack: u64,
        old: Vec<u64>,
        new: Vec<u64>,
    },
}

/// Plans the GitHub stack work after landing. `ours` is the session's
/// PRs after this landing, bottom first; `closed` the ones it closes;
/// `base` the PR `ours` are stacked on, if any; `ours_stack`/`base_stack`
/// the stack a session PR or the base PR is in; `retargeted` the kept PRs
/// whose base moves, which GitHub may refuse for a stacked PR, so theirs
/// comes apart first.
pub fn plan_stack(
    ours: &[u64],
    closed: &[u64],
    base: Option<u64>,
    ours_stack: Option<&GhStack>,
    base_stack: Option<&GhStack>,
    retargeted: &[u64],
) -> StackOp {
    // The stack the session's PRs join, G, and what it should end up
    // holding, F, bottom first. PRs that aren't the session's are left
    // alone, so foreign members stay in place.
    let (g, f): (Option<&GhStack>, Vec<u64>) = match ours_stack {
        Some(g) => {
            let mine = |n: &u64| ours.contains(n) || closed.contains(n);
            let at = g.open.iter().position(mine).unwrap_or(g.open.len());
            let foreign =
                |part: &[u64]| -> Vec<u64> { part.iter().filter(|n| !mine(n)).copied().collect() };
            let (below, above) = (foreign(&g.open[..at]), foreign(&g.open[at..]));
            // New PRs on top fork off from someone else's above, and a
            // GitHub stack is linear, so they stay out of it.
            let forks = !above.is_empty() && ours.last().is_some_and(|n| !g.open.contains(n));
            let ours: Vec<u64> = ours
                .iter()
                .filter(|n| !forks || g.open.contains(n))
                .copied()
                .collect();
            (Some(g), [below, ours, above].concat())
        }
        None => match base {
            Some(b) => match base_stack {
                Some(bs) if bs.open.last() == Some(&b) => {
                    (Some(bs), [bs.open.clone(), ours.to_vec()].concat())
                }
                // The base sits in the middle of a stack; only the
                // session's own PRs can be stacked on its branch.
                Some(_) => (None, ours.to_vec()),
                None => (None, [vec![b], ours.to_vec()].concat()),
            },
            None => (None, ours.to_vec()),
        },
    };
    let c: &[u64] = g.map(|g| g.open.as_slice()).unwrap_or(&[]);
    // GitHub may refuse to move a stacked PR's base, so a stack with one
    // comes apart and is rebuilt.
    if !c.is_empty() && retargeted.iter().any(|n| c.contains(n)) {
        return StackOp::Rebuild {
            stack: g.unwrap().number,
            old: c.to_vec(),
            new: f,
        };
    }
    if c.is_empty() {
        return match f.len() >= 2 {
            true => StackOp::Create(f),
            false => StackOp::Keep,
        };
    }
    if f.starts_with(c) {
        return match f[c.len()..].is_empty() {
            true => StackOp::Keep,
            false => StackOp::Add {
                stack: g.unwrap().number,
                prs: f[c.len()..].to_vec(),
            },
        };
    }
    StackOp::Rebuild {
        stack: g.unwrap().number,
        old: c.to_vec(),
        new: f,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n` commits named c1..cn with hex SHAs, oldest first.
    fn commits(n: usize) -> Vec<Commit> {
        (1..=n).map(|i| commit(i, &[i - 1])).collect()
    }

    /// Commit `c{i}` on `parents`; 0 is the stack's base.
    fn commit(i: usize, parents: &[usize]) -> Commit {
        Commit {
            sha: format!("{i:040x}"),
            parents: parents.iter().map(|p| format!("{p:040x}")).collect(),
            message: format!("Add c{i}\n\nBody of c{i}."),
        }
    }

    fn pr(number: u64, branch: &str) -> AssociatedPr {
        AssociatedPr {
            number,
            url: format!("https://github.com/o/n/pull/{number}"),
            branch: branch.into(),
            opened: true,
            pushed: true,
            seen: None,
        }
    }

    fn spec(sha: &str, pr: Option<u64>) -> PrSpec {
        PrSpec {
            commit: sha.into(),
            pr,
            ..PrSpec::default()
        }
    }

    fn spec_branch(sha: &str, branch: &str) -> PrSpec {
        PrSpec {
            branch: Some(branch.into()),
            ..spec(sha, None)
        }
    }

    /// The branches `open` implies.
    fn taken(open: &[AssociatedPr]) -> Vec<String> {
        open.iter().map(|pr| pr.branch.clone()).collect()
    }

    /// `plan_prs` on branch `b`, as each PR's branch and number.
    fn plan(
        commits: &[Commit],
        open: &[AssociatedPr],
        specs: &[PrSpec],
    ) -> Result<Vec<(String, Option<u64>)>> {
        let known = BTreeSet::new();
        let planned = plan_prs("b", commits, open, &taken(open), &known, specs)?;
        Ok(planned
            .into_iter()
            .map(|p| (p.branch, p.pr.map(|pr| pr.number)))
            .collect())
    }

    fn plan_error(commits: &[Commit], open: &[AssociatedPr], specs: &[PrSpec]) -> String {
        format!("{:#}", plan(commits, open, specs).unwrap_err())
    }

    /// `default_specs` with the PRs last seen at `heads`, as each entry's
    /// commit number and PR.
    fn default(
        commits: &[Commit],
        open: &[AssociatedPr],
        heads: &[(u64, usize)],
        closed: bool,
    ) -> (Vec<(usize, Option<u64>)>, bool) {
        let heads = heads
            .iter()
            .map(|(pr, c)| (*pr, format!("{c:040x}")))
            .collect();
        let (specs, ready) = default_specs(commits, open, &heads, &BTreeSet::new(), closed);
        let specs = specs
            .into_iter()
            .map(|s| (usize::from_str_radix(&s.commit, 16).unwrap(), s.pr))
            .collect();
        (specs, ready)
    }

    /// Without `prs`, PRs whose heads the worktree still has are pushed as
    /// they are, and new commits on top are only suggested as new PRs.
    #[test]
    fn defaults_to_the_heads_last_seen() {
        let open = [pr(24, "b"), pr(25, "b-2")];
        let heads = [(24, 2), (25, 3)];
        assert_eq!(
            default(&commits(3), &open, &heads, false),
            (vec![(2, Some(24)), (3, Some(25))], true)
        );
        assert_eq!(
            default(&commits(4), &open, &heads, false),
            (vec![(2, Some(24)), (3, Some(25)), (4, None)], false)
        );
        // A merge on top goes into the top PR.
        let mut merged = commits(4);
        merged.push(commit(5, &[3, 4]));
        assert_eq!(
            default(&merged, &open, &heads, false),
            (vec![(2, Some(24)), (5, Some(25))], false)
        );
    }

    /// Rewritten commits map one per PR, unless there aren't as many or a
    /// closed PR leaves the positions ambiguous.
    #[test]
    fn defaults_by_position() {
        let open = [pr(24, "b"), pr(25, "b-2")];
        assert_eq!(
            default(&commits(2), &open, &[(24, 9), (25, 2)], false),
            (vec![(1, Some(24)), (2, Some(25))], true)
        );
        assert!(!default(&commits(2), &open, &[], true).1);
        assert!(!default(&commits(1), &open, &[], false).1);
        assert_eq!(
            default(&commits(1), &[], &[], false),
            (vec![(1, None)], false)
        );
    }

    /// A mapping reorders the commits' PRs; each keeps its branch.
    #[test]
    fn reorder() {
        let commits = commits(2);
        let open = [pr(24, "b"), pr(25, "b-2")];
        let specs = [
            spec(&commits[0].sha, Some(25)),
            spec(&commits[1].sha, Some(24)),
        ];
        assert_eq!(
            plan(&commits, &open, &specs).unwrap(),
            [("b-2".into(), Some(25)), ("b".into(), Some(24))]
        );
    }

    /// Each tip has to contain the one below it: a merge does, a commit
    /// next to it doesn't. The commits of a PR left out may stay on top.
    #[test]
    fn tips_contain_the_ones_below() {
        let open = [pr(24, "b"), pr(25, "b-2")];
        // c1 is #24, c2 on it #25, c3 a fix to #24, c4 merges it into #25.
        let mut commits = vec![
            commit(1, &[0]),
            commit(2, &[1]),
            commit(3, &[1]),
            commit(4, &[2, 3]),
        ];
        let specs = |top: usize| {
            [
                spec(&commits[2].sha, Some(24)),
                spec(&format!("{top:040x}"), Some(25)),
            ]
        };
        assert_eq!(plan(&commits, &open, &specs(4)).unwrap().len(), 2);
        let text = plan_error(&commits, &open, &specs(2));
        assert!(text.contains("doesn't contain"), "{text}");
        assert!(text.contains("git merge"), "{text}");

        let specs = specs(4);
        commits.push(commit(5, &[4]));
        let text = plan_error(&commits, &open, &specs);
        assert!(text.contains("must be the top commit"), "{text}");
        let known = BTreeSet::from([commits[4].sha.clone()]);
        plan_prs("b", &commits, &open, &[], &known, &specs).unwrap();
    }

    /// A branch a PR the session landed ever used stays taken, even by a
    /// merged or closed PR, so new PRs get a fresh name.
    #[test]
    fn new_prs_avoid_old_branches() {
        let commits = commits(2);
        // #24 merged on "b", #25 closed on "b-2", #26 is the only open
        // one, on "b-3".
        let open = [pr(26, "b-3")];
        let taken = vec!["b".to_owned(), "b-2".to_owned(), "b-3".to_owned()];
        let specs = [spec(&commits[0].sha, Some(26)), spec(&commits[1].sha, None)];
        let planned = plan_prs("b", &commits, &open, &taken, &BTreeSet::new(), &specs).unwrap();
        assert_eq!(planned[1].branch, "b-4");
    }

    /// A new commit between kept PRs gets a branch name none of them has.
    #[test]
    fn insert_new_in_middle() {
        let commits = commits(3);
        let open = [pr(24, "b"), pr(26, "b-3")];
        let specs = [
            spec(&commits[0].sha, Some(24)),
            spec(&commits[1].sha, None),
            spec(&commits[2].sha, Some(26)),
        ];
        assert_eq!(
            plan(&commits, &open, &specs).unwrap(),
            [
                ("b".into(), Some(24)),
                ("b-2".into(), None),
                ("b-3".into(), Some(26)),
            ]
        );
    }

    /// Mapping errors name the expected commits; a wrong PR or a
    /// repeated one names it.
    #[test]
    fn mapping_errors() {
        let commits = commits(2);
        let open = [pr(24, "b"), pr(25, "b-2")];

        let text = plan_error(&commits, &open, &[spec(&commits[0].sha, None)]);
        assert!(text.contains("must be the top commit"), "{text}");
        assert!(text.contains("Add c1"), "{text}");

        // No entries at all.
        let text = plan_error(&commits, &open, &[]);
        assert!(text.contains("tip commit"), "{text}");

        // Wrong order: the second commit's SHA in the first entry.
        let specs = [
            spec(&commits[1].sha, Some(24)),
            spec(&commits[0].sha, Some(25)),
        ];
        let text = plan_error(&commits, &open, &specs);
        assert!(
            text.contains("doesn't name a commit above the previous entry's"),
            "{text}"
        );

        // Not a hex SHA at all.
        let specs = [spec("xyz", None), spec(&commits[1].sha, None)];
        plan_error(&commits, &open, &specs);

        let specs = [spec(&commits[0].sha, Some(99)), spec(&commits[1].sha, None)];
        let text = plan_error(&commits, &open, &specs);
        assert!(
            text.contains("#99 isn't one of this session's open pull requests"),
            "{text}"
        );

        let specs = [
            spec(&commits[0].sha, Some(24)),
            spec(&commits[1].sha, Some(24)),
        ];
        let text = plan_error(&commits, &open, &specs);
        assert!(text.contains("#24 can only have one tip commit"), "{text}");

        let specs = [PrSpec {
            title: Some(" ".into()),
            ..spec(&commits[1].sha, Some(24))
        }];
        let text = plan_error(&commits, &open, &specs);
        assert!(text.contains("is empty"), "{text}");
    }

    /// A PR takes the commits from above the tip below it up to its own
    /// tip, and a new one is titled from its bottom commit.
    #[test]
    fn prs_span_commits_up_to_their_tips() {
        let commits = commits(5);
        let open = [pr(24, "b"), pr(25, "b-2")];
        let specs = [
            spec(&commits[2].sha, Some(24)),
            spec(&commits[3].sha, None),
            spec(&commits[4].sha, Some(25)),
        ];
        let planned = plan_prs(
            "b",
            &commits,
            &open,
            &taken(&open),
            &BTreeSet::new(),
            &specs,
        )
        .unwrap();
        let got: Vec<_> = planned
            .iter()
            .map(|p| {
                (
                    p.sha.as_str(),
                    p.commits,
                    p.message.as_str(),
                    p.branch.as_str(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (commits[2].sha.as_str(), 3, commits[0].message.as_str(), "b"),
                (
                    commits[3].sha.as_str(),
                    1,
                    commits[3].message.as_str(),
                    "b-3"
                ),
                (
                    commits[4].sha.as_str(),
                    1,
                    commits[4].message.as_str(),
                    "b-2"
                ),
            ]
        );
    }

    /// PRs split into runs where one isn't stacked on another, and at a
    /// fork.
    #[test]
    fn runs_of_stacked_prs() {
        let based = |number: u64, branch: &str, base: &str| Based {
            number,
            branch: branch.into(),
            base: base.into(),
        };
        let (a, b, c) = (
            based(12, "a", "main"),
            based(13, "b", "a"),
            based(14, "c", "b"),
        );
        assert_eq!(runs(&[c.clone(), a.clone(), b.clone()]), [vec![12, 13, 14]]);
        let moved = based(14, "c", "main");
        assert_eq!(
            runs(&[a.clone(), b.clone(), moved]),
            [vec![12, 13], vec![14]]
        );
        let forked = based(14, "c", "a");
        assert_eq!(runs(&[a, b, forked]), [vec![12], vec![13], vec![14]]);
        assert!(runs(&[]).is_empty());
    }

    /// A stack whose PRs have the given `(number, parent, state)`.
    fn api_stack(prs: &[(u64, Option<u64>, &str)]) -> Stack {
        Stack {
            base_ref: "main".into(),
            prs: prs
                .iter()
                .map(|(number, parent, state)| grenadine_core::api::StackPr {
                    number: *number,
                    title: String::new(),
                    state: (*state).into(),
                    is_draft: false,
                    url: String::new(),
                    updated_at: String::new(),
                    head_oid: String::new(),
                    parent: *parent,
                    queued: false,
                })
                .collect(),
            more_ancestors: false,
            more_descendants: false,
        }
    }

    /// The walk up from a PR follows its open children until the top,
    /// skipping merged ones, and stops at a fork.
    #[test]
    fn walks_the_chain_above_a_pr() {
        let linear = api_stack(&[
            (39, None, "MERGED"),
            (40, Some(39), "OPEN"),
            (41, Some(40), "OPEN"),
            (42, Some(41), "OPEN"),
        ]);
        assert_eq!(chain_above(&linear, 40), Above::Linear(vec![41, 42]));
        assert_eq!(chain_above(&linear, 42), Above::Linear(vec![]));

        let forked = api_stack(&[
            (40, None, "OPEN"),
            (41, Some(40), "OPEN"),
            (42, Some(41), "OPEN"),
            (43, Some(41), "OPEN"),
            (44, Some(41), "CLOSED"),
        ]);
        assert_eq!(
            chain_above(&forked, 40),
            Above::Fork {
                at: 41,
                children: vec![42, 43]
            }
        );
    }

    /// A session's PRs must be one linear run of open PRs; they come back
    /// bottom first.
    #[test]
    fn checks_a_chain() {
        let s = api_stack(&[
            (39, None, "OPEN"),
            (40, Some(39), "OPEN"),
            (41, Some(40), "OPEN"),
            (42, Some(41), "OPEN"),
            (43, Some(41), "OPEN"),
            (50, None, "MERGED"),
        ]);
        assert_eq!(chain(&s, &[42, 40, 41]).unwrap(), [40, 41, 42]);
        assert_eq!(chain(&s, &[40, 39]).unwrap(), [39, 40]);

        let e = chain(&s, &[40, 42]).unwrap_err();
        assert!(format!("{e:#}").contains("contiguous"), "{e:#}");
        let e = chain(&s, &[40, 41, 42, 43]).unwrap_err();
        assert!(
            format!("{e:#}").contains("#42, #43 are all stacked on #41"),
            "{e:#}"
        );
        let e = chain(&s, &[50]).unwrap_err();
        assert!(format!("{e:#}").contains("#50 isn't open"), "{e:#}");
        let e = chain(&s, &[60]).unwrap_err();
        assert!(format!("{e:#}").contains("isn't in the stack"), "{e:#}");
    }

    /// A new PR's `branch` names the branch its commit is pushed to;
    /// without it the stack's next branch name is generated.
    #[test]
    fn custom_branches() {
        let commits = commits(3);
        let open = [pr(24, "b")];
        let specs = [
            spec(&commits[0].sha, Some(24)),
            spec_branch(&commits[1].sha, "dev/me/topic"),
            spec(&commits[2].sha, None),
        ];
        assert_eq!(
            plan(&commits, &open, &specs).unwrap(),
            [
                ("b".into(), Some(24)),
                ("dev/me/topic".into(), None),
                ("b-2".into(), None),
            ]
        );
    }

    /// `branch` only goes with a new PR, since an open one's branch is
    /// already set.
    #[test]
    fn branch_with_a_pr_errors() {
        let commits = commits(1);
        let specs = [PrSpec {
            branch: Some("dev/me/topic".into()),
            ..spec(&commits[0].sha, Some(24))
        }];
        let text = plan_error(&commits, &[pr(24, "b")], &specs);
        assert!(text.contains("branch can't change"), "{text}");
        assert!(text.contains("#24"), "{text}");
    }

    /// Two new PRs can't get the same branch, whether two entries name
    /// it or one names a branch the plan already generated, nor can a new
    /// one get the branch of an open one.
    #[test]
    fn duplicate_branches_error() {
        let commits = commits(2);
        let specs = [
            spec_branch(&commits[0].sha, "dev/me/topic"),
            spec_branch(&commits[1].sha, "dev/me/topic"),
        ];
        let text = plan_error(&commits, &[], &specs);
        assert!(
            text.contains("can't share the branch `dev/me/topic`"),
            "{text}"
        );

        let specs = [
            spec(&commits[0].sha, None),
            spec_branch(&commits[1].sha, "b"),
        ];
        let text = plan_error(&commits, &[], &specs);
        assert!(text.contains("can't share the branch `b`"), "{text}");

        let specs = [spec_branch(&commits[1].sha, "b")];
        let text = plan_error(&commits, &[pr(24, "b")], &specs);
        assert!(text.contains("already uses the branch `b`"), "{text}");
    }

    /// An abbreviated SHA names its commit too.
    #[test]
    fn abbreviated_shas() {
        let mut commits = commits(1);
        commits[0].sha = "abcdef0123".into();
        let specs = [spec("abcdef0", None)];
        assert_eq!(plan(&commits, &[], &specs).unwrap(), [("b".into(), None)]);
    }

    fn stack(number: u64, open: &[u64]) -> GhStack {
        GhStack {
            number,
            open: open.to_vec(),
        }
    }

    /// One PR never makes a stack; two make one.
    #[test]
    fn stack_created_at_two_prs() {
        assert_eq!(plan_stack(&[7], &[], None, None, None, &[]), StackOp::Keep);
        assert_eq!(
            plan_stack(&[7, 8], &[], None, None, None, &[]),
            StackOp::Create(vec![7, 8])
        );
    }

    /// A PR the session started from is one of its PRs, or the base of
    /// them once the session left it.
    #[test]
    fn stack_has_the_starting_pr_once() {
        assert_eq!(
            plan_stack(&[5, 7], &[], None, None, None, &[]),
            StackOp::Create(vec![5, 7])
        );
        assert_eq!(plan_stack(&[5], &[], None, None, None, &[]), StackOp::Keep);
        // Stacking on it still puts it at the bottom.
        assert_eq!(
            plan_stack(&[7], &[], Some(5), None, None, &[]),
            StackOp::Create(vec![5, 7])
        );
    }

    /// Unchanged PRs keep their stack; new ones append to it.
    #[test]
    fn stack_appends() {
        let g = stack(3, &[7, 8]);
        assert_eq!(
            plan_stack(&[7, 8], &[], None, Some(&g), None, &[]),
            StackOp::Keep
        );
        assert_eq!(
            plan_stack(&[7, 8, 9], &[], None, Some(&g), None, &[]),
            StackOp::Add {
                stack: 3,
                prs: vec![9]
            }
        );
    }

    /// Dropping a middle PR or reordering rebuilds the stack.
    #[test]
    fn stack_rebuilds() {
        let g = stack(3, &[7, 8, 9]);
        assert_eq!(
            plan_stack(&[7, 9], &[8], None, Some(&g), None, &[]),
            StackOp::Rebuild {
                stack: 3,
                old: vec![7, 8, 9],
                new: vec![7, 9]
            }
        );
        assert_eq!(
            plan_stack(&[8, 7, 9], &[], None, Some(&g), None, &[]),
            StackOp::Rebuild {
                stack: 3,
                old: vec![7, 8, 9],
                new: vec![8, 7, 9]
            }
        );
        assert_eq!(
            plan_stack(&[9], &[7, 8], None, Some(&g), None, &[]),
            StackOp::Rebuild {
                stack: 3,
                old: vec![7, 8, 9],
                new: vec![9]
            }
        );
    }

    /// A session starting from the top of a foreign stack joins it; its
    /// members the session doesn't own stay.
    #[test]
    fn source_stack() {
        let ss = stack(3, &[4, 5]);
        // The source #5 tops [4, 5]: our PRs join it.
        assert_eq!(
            plan_stack(&[7], &[], Some(5), None, Some(&ss), &[]),
            StackOp::Add {
                stack: 3,
                prs: vec![7]
            }
        );
        // #5 in the middle of [4, 5, 6]: ours get their own stack.
        let mid = stack(3, &[4, 5, 6]);
        assert_eq!(
            plan_stack(&[7, 8], &[], Some(5), None, Some(&mid), &[]),
            StackOp::Create(vec![7, 8])
        );
        assert_eq!(
            plan_stack(&[7], &[], Some(5), None, Some(&mid), &[]),
            StackOp::Keep
        );
        // #5 in no stack: [5, ours].
        assert_eq!(
            plan_stack(&[7], &[], Some(5), None, None, &[]),
            StackOp::Create(vec![5, 7])
        );
    }

    /// PRs the session left alone above its own stay in the stack, and
    /// new PRs that fork off below them stay out of it.
    #[test]
    fn stack_keeps_prs_left_above() {
        let g = stack(3, &[4, 7, 8, 9]);
        assert_eq!(
            plan_stack(&[7], &[], Some(4), Some(&g), None, &[]),
            StackOp::Keep
        );
        assert_eq!(
            plan_stack(&[7, 20], &[], Some(4), Some(&g), None, &[]),
            StackOp::Keep
        );
        assert_eq!(
            plan_stack(&[8], &[7], Some(4), Some(&g), None, &[]),
            StackOp::Rebuild {
                stack: 3,
                old: vec![4, 7, 8, 9],
                new: vec![4, 8, 9]
            }
        );
    }

    /// A rebuild keeps the foreign PRs and drops the session's; our own
    /// stack wins over the source's.
    #[test]
    fn stack_shared_rebuild() {
        let g = stack(3, &[4, 5, 7, 8]);
        // #8 was the session's and is dropped; #4 and #5 are foreign.
        assert_eq!(
            plan_stack(&[7], &[8], None, Some(&g), None, &[]),
            StackOp::Rebuild {
                stack: 3,
                old: vec![4, 5, 7, 8],
                new: vec![4, 5, 7]
            }
        );
        let ss = stack(9, &[5]);
        assert_eq!(
            plan_stack(&[7], &[8], Some(5), Some(&g), Some(&ss), &[]),
            StackOp::Rebuild {
                stack: 3,
                old: vec![4, 5, 7, 8],
                new: vec![4, 5, 7]
            }
        );
    }
}
