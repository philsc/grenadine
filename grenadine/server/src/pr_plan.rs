//! Plans which of the session's commits go into which pull requests when
//! `update_prs` lands them: each PR takes a run of commits, up to its tip,
//! and is either an open one of the session's or a new one. Without a
//! mapping the commits keep the open PRs in order, one commit each; the
//! `prs` argument names each PR's tip commit by SHA, so PRs can be added,
//! dropped, reordered and given several commits anywhere.

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use grenadine_core::api::{LandedPr, Stack};
use serde::Deserialize;

use crate::agent::stack_branch;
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
    /// The PR's title on GitHub; left as it is when omitted, and taken
    /// from the first commit for a new PR.
    #[serde(default)]
    pub title: Option<String>,
    /// The PR's description on GitHub, like `title`.
    #[serde(default)]
    pub description: Option<String>,
}

/// One PR of the stack: its tip commit `sha`, how many `commits` it has,
/// the `message` of its bottom commit, which titles a new PR, and the PR
/// it is, an open one of the session's or a new one (`pr: None`) on
/// `branch`. `title` and `description` are the text the agent gave the
/// PR, which replaces what it has or what `message` would give it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Planned {
    pub sha: String,
    pub commits: usize,
    pub message: String,
    pub branch: String,
    pub pr: Option<LandedPr>,
    pub title: Option<String>,
    pub description: Option<String>,
}

/// Matches `commits` (sha, message; oldest first) to the session's `open`
/// PRs (bottom first). `taken` is the branch of every PR the session ever
/// landed, open or not: a new PR must not take one, since the branch may
/// still serve another PR. `closed` is the landed PRs the user closed.
/// Returns the plan, bottom first, and the open PRs it drops.
pub fn plan_prs(
    session_branch: &str,
    commits: &[(String, String)],
    open: &[LandedPr],
    taken: &[String],
    closed: &[u64],
    specs: Option<&[PrSpec]>,
) -> Result<(Vec<Planned>, Vec<LandedPr>)> {
    // Each PR as the index of its tip in `commits`, the open PR it is,
    // and the branch the agent picked for a new one.
    type Text = (Option<String>, Option<String>);
    let tips: Vec<(usize, Option<LandedPr>, Option<String>, Text)> = match specs {
        None => {
            // Without a mapping a closed PR's commit can't be told from
            // the ones after it.
            if !closed.is_empty() {
                let numbers = closed
                    .iter()
                    .map(|n| format!("#{n}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!(
                    "the session's pull requests {numbers} were closed, so its commits can't \
                     be mapped by position; call `update_prs` again with `prs` to choose \
                     which commits go into which pull request"
                );
            }
            if commits.len() < open.len() {
                bail!(
                    "the session has {} commits but opened {} pull requests, so they can't be \
                     mapped one commit per pull request; pass `prs` naming each pull \
                     request's tip commit",
                    commits.len(),
                    open.len()
                );
            }
            (0..commits.len())
                .map(|i| (i, open.get(i).cloned(), None, (None, None)))
                .collect()
        }
        Some(specs) => {
            let expected = commits
                .iter()
                .map(|(sha, message)| {
                    format!(
                        "- {} {}",
                        short(sha),
                        message.lines().next().unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            if specs.is_empty() {
                bail!(
                    "`prs` must name each pull request's tip commit, bottom first; the commits \
                     are:\n{expected}"
                );
            }
            let mut tips = Vec::with_capacity(specs.len());
            let mut next = 0;
            for (i, spec) in specs.iter().enumerate() {
                let hex =
                    spec.commit.len() >= 7 && spec.commit.chars().all(|c| c.is_ascii_hexdigit());
                let found = (next..commits.len()).find(|&k| commits[k].0.starts_with(&spec.commit));
                let Some(k) = found.filter(|_| hex) else {
                    bail!(
                        "`{}` doesn't name a commit above the previous entry's; `prs` names \
                         each pull request's tip commit, bottom first, and the commits are:\n\
                         {expected}",
                        spec.commit,
                    );
                };
                next = k + 1;
                let pr = match spec.pr {
                    None => None,
                    Some(number) => match open.iter().find(|pr| pr.number == number) {
                        Some(pr) if specs[..i].iter().all(|s| s.pr != Some(number)) => {
                            Some(pr.clone())
                        }
                        Some(_) => bail!("#{number} can only have one tip commit in `prs`"),
                        None => bail!(
                            "#{number} isn't an open pull request this session is associated \
                             with; join it with `manage_prs` first"
                        ),
                    },
                };
                if let (Some(number), Some(_)) = (spec.pr, &spec.branch) {
                    bail!(
                        "a pull request's branch can't change; drop `branch` from the entry \
                         for #{number}"
                    );
                }
                tips.push((
                    k,
                    pr,
                    spec.branch.clone(),
                    (spec.title.clone(), spec.description.clone()),
                ));
            }
            if next != commits.len() {
                bail!(
                    "the last entry of `prs` must be the top commit, {}, or the commits above \
                     it would go into no pull request; the commits are:\n{expected}",
                    short(&commits[commits.len() - 1].0)
                );
            }
            tips
        }
    };
    let mut dropped: Vec<bool> = vec![true; open.len()];
    let mut planned = Vec::with_capacity(tips.len());
    let mut branches: Vec<String> = Vec::new();
    let mut bottom = 0;
    for (tip, pr, picked, (title, description)) in tips {
        let branch = match &pr {
            Some(pr) => {
                dropped[open.iter().position(|o| o.number == pr.number).unwrap()] = false;
                pr.branch.clone()
            }
            None => match picked {
                // A branch the agent picked: it must be new, like a
                // generated one.
                Some(branch) => {
                    if branches.contains(&branch) {
                        bail!("two pull requests can't share the branch `{branch}`");
                    }
                    // Any branch a PR of the session ever used may still
                    // be that PR's head.
                    if taken.contains(&branch) {
                        bail!(
                            "a pull request of this session already uses the branch `{branch}`; \
                             pick another one"
                        );
                    }
                    branch
                }
                // A fresh branch: any branch a PR of the session ever used
                // may still be that PR's head.
                None => (0..)
                    .map(|k| stack_branch(session_branch, k))
                    .find(|b| !taken.contains(b) && !branches.contains(b))
                    .unwrap(),
            },
        };
        branches.push(branch.clone());
        planned.push(Planned {
            sha: commits[tip].0.clone(),
            commits: tip + 1 - bottom,
            message: commits[bottom].1.clone(),
            branch,
            pr,
            title,
            description,
        });
        bottom = tip + 1;
    }
    let dropped = open
        .iter()
        .zip(dropped)
        .filter(|(_, dropped)| *dropped)
        .map(|(pr, _)| pr.clone())
        .collect();
    Ok((planned, dropped))
}

/// The session's open PRs that an `update_prs` call leaves out and that
/// the session didn't open: they stay open and untouched, and the
/// session stops being associated with them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeftOut {
    /// The ones at the bottom of the session's chain, bottom first: the
    /// PRs the call keeps and opens stay stacked on the top one.
    pub base: Vec<LandedPr>,
    /// The ones at the top of the chain, bottom first.
    pub top: Vec<LandedPr>,
    /// The ones at the bottom that someone else's change cut off from the
    /// rest of the chain (see `cut_at_breaks`), bottom first: they're no
    /// longer the base of what the call pushes.
    pub cut: Vec<LandedPr>,
}

impl LeftOut {
    pub fn contains(&self, number: u64) -> bool {
        self.all().any(|pr| pr.number == number)
    }

    /// Every PR the call leaves out.
    pub fn all(&self) -> impl Iterator<Item = &LandedPr> {
        self.cut.iter().chain(&self.base).chain(&self.top)
    }
}

/// Moves the PRs that `left` leaves at the bottom of `open`, the
/// session's open PRs, bottom first, into `left.cut` where they lie
/// below a break in the chain that `bases`, each PR's base branch on
/// GitHub now, shows: the PRs above the break aren't stacked on them
/// anymore, so they can't be the base of what the call pushes. A call
/// that leaves out the whole side below a break then pushes the side
/// above it on its own, where GitHub has it.
pub fn cut_at_breaks(open: &[LandedPr], bases: &BTreeMap<u64, String>, left: &mut LeftOut) {
    let n = left.base.len().min(open.len().saturating_sub(1));
    let broken = (1..=n).rev().find(|&i| {
        bases
            .get(&open[i].number)
            .is_some_and(|base| *base != open[i - 1].branch)
    });
    if let Some(i) = broken {
        left.cut = left.base.drain(..i).collect();
    }
}

/// Works out which of `open`, the session's open PRs, bottom first, a
/// call leaves out without closing them: the ones it didn't open that
/// are neither in `kept`, the PRs `prs` names, nor in `close`. Without
/// `prs` (`kept: None`) every open PR is kept. Refuses a call after
/// which the session's PRs would no longer be one chain, and a `close`
/// that names a PR the call can't close.
pub fn left_out(open: &[LandedPr], kept: Option<&[u64]>, close: &[u64]) -> Result<LeftOut> {
    let Some(kept) = kept else {
        if !close.is_empty() {
            bail!("`close` needs `prs`, naming the tip commit of each pull request that stays");
        }
        return Ok(LeftOut::default());
    };
    for number in close {
        if kept.contains(number) {
            bail!("#{number} is in both `prs` and `close`; name it in one of them only");
        }
        if !open.iter().any(|pr| pr.number == *number) {
            bail!(
                "#{number} isn't an open pull request this session is associated with, so it \
                 can't close it"
            );
        }
    }
    let left =
        |pr: &LandedPr| pr.joined && !kept.contains(&pr.number) && !close.contains(&pr.number);
    let base = open.iter().take_while(|pr| left(pr)).count();
    let rest = &open[base..];
    let top = rest.iter().rev().take_while(|pr| left(pr)).count();
    let middle = &rest[..rest.len() - top];
    if let Some(pr) = middle.iter().find(|pr| left(pr)) {
        bail!(
            "#{n} sits between pull requests of this session that the call keeps or closes. It \
             isn't one this session opened, so leaving it out of `prs` would leave it open \
             there, and this session's pull requests would no longer be one chain. Keep an \
             entry for #{n} in `prs`, or name it in `close` to close it",
            n = pr.number
        );
    }
    if top > 0
        && let Some(below) = middle.last()
        && !kept.contains(&below.number)
    {
        bail!(
            "#{} stays open, stacked on #{}, which this call closes. Keep an entry for #{} in \
             `prs`, or name #{} in `close` too",
            rest[rest.len() - top].number,
            below.number,
            below.number,
            rest[rest.len() - top].number,
        );
    }
    Ok(LeftOut {
        base: open[..base].to_vec(),
        top: rest[rest.len() - top..].to_vec(),
        cut: Vec::new(),
    })
}

/// Refuses an `update_prs` call that spans a break in the session's
/// chain. `open` is the session's open PRs, bottom first, as it last
/// had them; `bases` the base branch GitHub has for each now; `kept`
/// the PRs the call names, all of them without `prs`; `left` the ones
/// it leaves out; `closed` the session's PRs that someone closed. A
/// call that only has PRs on one side of each break goes through.
pub fn check_breaks(
    open: &[LandedPr],
    bases: &BTreeMap<u64, String>,
    kept: Option<&[u64]>,
    left: &LeftOut,
    closed: &[u64],
) -> Result<()> {
    // The PRs left at the bottom stay the base of what the call pushes,
    // so they count as part of it; `cut_at_breaks` took out the ones a
    // break cuts off.
    let involved = |pr: &LandedPr| match kept {
        None => true,
        Some(kept) => kept.contains(&pr.number) || left.base.iter().any(|b| b.number == pr.number),
    };
    for i in 1..open.len() {
        let Some(base) = bases.get(&open[i].number) else {
            continue;
        };
        if *base == open[i - 1].branch {
            continue;
        }
        if !(open[..i].iter().any(involved) && open[i..].iter().any(involved)) {
            continue;
        }
        let list = |prs: &[LandedPr]| {
            prs.iter()
                .map(|pr| format!("#{}", pr.number))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let gone = match closed {
            [] => String::new(),
            closed => format!(
                " ({} closed)",
                closed
                    .iter()
                    .map(|n| format!("#{n}"))
                    .collect::<Vec<_>>()
                    .join(", ")
                    + match closed.len() {
                        1 => " was",
                        _ => " were",
                    }
            ),
        };
        bail!(
            "this session's chain of pull requests was changed by someone else: #{above} is no \
             longer stacked on #{below}, its base is `{base}` now{gone}. Nothing was pushed, \
             and this session is still associated with all of its pull requests. Its pull \
             requests have to be one chain, each stacked on the one before it, so call \
             `update_prs` again with the pull requests on one side of the break only, {lower} \
             or {upper}: one this session didn't open stays open when it's left out of `prs`. \
             Or hand the work on the other side off to another session with the `handoff` \
             tool",
            above = open[i].number,
            below = open[i - 1].number,
            lower = list(&open[..i]),
            upper = list(&open[i..]),
        );
    }
    Ok(())
}

/// The branch the bottom PR of the session's stack goes into, as far as
/// the PRs' base branches in `bases` tell. `left` is what the call
/// leaves out, `rest` the session's other open PRs, bottom first, and
/// `gone` its merged and closed ones, whose branches the walk down
/// passes through: a PR stacked on one of them lands where that one
/// went. `None` when the base isn't known.
pub fn trunk_branch(
    left: &LeftOut,
    rest: &[LandedPr],
    gone: &[LandedPr],
    bases: &BTreeMap<u64, String>,
) -> Option<String> {
    if let Some(pr) = left.base.last() {
        return Some(pr.branch.clone());
    }
    let bottom = rest.first().or(gone.last())?;
    let mut base = bases.get(&bottom.number)?.clone();
    // No chain is longer than the PRs there are.
    for _ in 0..=gone.len() {
        match gone
            .iter()
            .find(|pr| pr.branch == base && pr.number != bottom.number)
        {
            Some(pr) => base = bases.get(&pr.number)?.clone(),
            None => break,
        }
    }
    Some(base)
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
fn open_children(stack: &Stack, number: u64) -> Vec<u64> {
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
    let list = |numbers: &[u64]| {
        numbers
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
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
/// PRs after this landing, bottom first; `session_prs` every PR number
/// the session has had; `source` the PR the session started from;
/// `ours_stack`/`source_stack` the stack a session or source PR is in;
/// `retargeted` the kept PRs whose base moves, which GitHub may refuse
/// for a stacked PR, so theirs comes apart first.
pub fn plan_stack(
    ours: &[u64],
    session_prs: &[u64],
    source: Option<u64>,
    ours_stack: Option<&GhStack>,
    source_stack: Option<&GhStack>,
    retargeted: &[u64],
) -> StackOp {
    // The stack the session's PRs join, G, and what it should end up
    // holding, F, bottom first. PRs that aren't the session's are left
    // alone, so foreign members stay in place.
    let (g, f): (Option<&GhStack>, Vec<u64>) = match ours_stack {
        Some(g) => (
            Some(g),
            [
                g.open
                    .iter()
                    .filter(|n| !session_prs.contains(n))
                    .copied()
                    .collect(),
                ours.to_vec(),
            ]
            .concat(),
        ),
        None => match source {
            Some(s) => match source_stack {
                Some(ss) if ss.open.last() == Some(&s) => (
                    Some(ss),
                    [
                        ss.open
                            .iter()
                            .filter(|n| !session_prs.contains(n))
                            .copied()
                            .collect(),
                        ours.to_vec(),
                    ]
                    .concat(),
                ),
                // The source sits in the middle of a stack; only the
                // session's own PRs can be stacked on its branch.
                Some(_) => (None, ours.to_vec()),
                // The session is associated with the source, so it's
                // among the session's PRs already.
                None if ours.contains(&s) => (None, ours.to_vec()),
                None => (None, [vec![s], ours.to_vec()].concat()),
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
    fn commits(n: usize) -> Vec<(String, String)> {
        (1..=n)
            .map(|i| (format!("{i:040x}"), format!("Add c{i}\n\nBody of c{i}.")))
            .collect()
    }

    fn pr(number: u64, branch: &str) -> LandedPr {
        LandedPr {
            number,
            url: format!("https://github.com/o/n/pull/{number}"),
            branch: branch.into(),
            ..LandedPr::default()
        }
    }

    /// A PR the session didn't open.
    fn joined(number: u64, branch: &str) -> LandedPr {
        LandedPr {
            joined: true,
            ..pr(number, branch)
        }
    }

    fn spec(sha: &str, pr: Option<u64>) -> PrSpec {
        PrSpec {
            commit: sha.into(),
            pr,
            branch: None,
            title: None,
            description: None,
        }
    }

    fn spec_branch(sha: &str, branch: &str) -> PrSpec {
        PrSpec {
            branch: Some(branch.into()),
            ..spec(sha, None)
        }
    }

    /// The landed branches `open` implies.
    fn taken(open: &[LandedPr]) -> Vec<String> {
        open.iter().map(|pr| pr.branch.clone()).collect()
    }

    fn plan(
        result: Result<(Vec<Planned>, Vec<LandedPr>)>,
    ) -> (Vec<(String, Option<u64>)>, Vec<u64>) {
        let (planned, dropped) = result.unwrap();
        (
            planned
                .into_iter()
                .map(|p| (p.branch, p.pr.map(|pr| pr.number)))
                .collect(),
            dropped.into_iter().map(|pr| pr.number).collect(),
        )
    }

    /// Without `prs`, commits keep the open PRs in order and new commits
    /// get new PRs on the next stack branches.
    #[test]
    fn positional_append() {
        let commits = commits(3);
        let open = [pr(24, "b"), pr(25, "b-2")];
        assert_eq!(
            plan(plan_prs("b", &commits, &open, &taken(&open), &[], None)),
            (
                vec![
                    ("b".into(), Some(24)),
                    ("b-2".into(), Some(25)),
                    ("b-3".into(), None),
                ],
                vec![]
            )
        );
    }

    /// Fewer commits than open PRs is an error that points at `prs`.
    #[test]
    fn positional_too_few() {
        let commits = commits(1);
        let open = [pr(24, "b"), pr(25, "b-2")];
        let e = plan_prs("b", &commits, &open, &taken(&open), &[], None).unwrap_err();
        let text = format!("{e:#}");
        assert!(
            text.contains("1 commits but opened 2 pull requests"),
            "{text}"
        );
        assert!(text.contains("pass `prs`"), "{text}");
    }

    /// A mapping reorders the commits' PRs; each keeps its branch.
    #[test]
    fn reorder() {
        let commits = commits(2);
        let open = [pr(24, "b"), pr(25, "b-2")];
        let specs = [spec(&commits[1].0, Some(25)), spec(&commits[0].0, Some(24))];
        // The SHAs are out of order, so this fails before reordering: swap
        // the commits instead.
        assert!(plan_prs("b", &commits, &open, &taken(&open), &[], Some(&specs)).is_err());
        let reversed: Vec<_> = commits.iter().rev().cloned().collect();
        assert_eq!(
            plan(plan_prs(
                "b",
                &reversed,
                &open,
                &taken(&open),
                &[],
                Some(&specs)
            )),
            (
                vec![("b-2".into(), Some(25)), ("b".into(), Some(24))],
                vec![]
            )
        );
    }

    /// A PR no commit names is dropped; the ones kept stay on their
    /// branches.
    #[test]
    fn drop_middle_and_top() {
        let commits = commits(3);
        let open = [pr(24, "b"), pr(25, "b-2"), pr(26, "b-3")];
        let specs = [
            spec(&commits[0].0, Some(24)),
            spec(&commits[1].0, None),
            spec(&commits[2].0, Some(26)),
        ];
        assert_eq!(
            plan(plan_prs(
                "b",
                &commits,
                &open,
                &taken(&open),
                &[],
                Some(&specs)
            )),
            (
                vec![
                    ("b".into(), Some(24)),
                    ("b-4".into(), None),
                    ("b-3".into(), Some(26)),
                ],
                vec![25]
            )
        );

        let specs = [
            spec(&commits[0].0, Some(24)),
            spec(&commits[1].0, Some(25)),
            spec(&commits[2].0, None),
        ];
        assert_eq!(
            plan(plan_prs(
                "b",
                &commits,
                &open,
                &taken(&open),
                &[],
                Some(&specs)
            )),
            (
                vec![
                    ("b".into(), Some(24)),
                    ("b-2".into(), Some(25)),
                    ("b-4".into(), None),
                ],
                vec![26]
            )
        );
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
        let specs = [spec(&commits[0].0, Some(26)), spec(&commits[1].0, None)];
        assert_eq!(
            plan(plan_prs("b", &commits, &open, &taken, &[], Some(&specs))),
            (vec![("b-3".into(), Some(26)), ("b-4".into(), None)], vec![])
        );
    }

    /// Without a mapping, a closed PR leaves the commits' positions
    /// ambiguous, so the call has to name them.
    #[test]
    fn positional_with_a_closed_pr() {
        let commits = commits(3);
        let open = [pr(24, "b"), pr(26, "b-3")];
        let e = plan_prs("b", &commits, &open, &taken(&open), &[25], None).unwrap_err();
        let text = format!("{e:#}");
        assert!(text.contains("#25"), "{text}");
        assert!(text.contains("`prs`"), "{text}");
    }

    /// A new commit between kept PRs gets a branch name none of them has.
    #[test]
    fn insert_new_in_middle() {
        let commits = commits(3);
        let open = [pr(24, "b"), pr(26, "b-3")];
        let specs = [
            spec(&commits[0].0, Some(24)),
            spec(&commits[1].0, None),
            spec(&commits[2].0, Some(26)),
        ];
        assert_eq!(
            plan(plan_prs(
                "b",
                &commits,
                &open,
                &taken(&open),
                &[],
                Some(&specs)
            )),
            (
                vec![
                    ("b".into(), Some(24)),
                    ("b-2".into(), None),
                    ("b-3".into(), Some(26)),
                ],
                vec![]
            )
        );
    }

    /// Mapping errors name the expected commits; a wrong PR or a
    /// repeated one names it.
    #[test]
    fn mapping_errors() {
        let commits = commits(2);
        let open = [pr(24, "b"), pr(25, "b-2")];

        let e = plan_prs(
            "b",
            &commits,
            &open,
            &taken(&open),
            &[],
            Some(&[spec(&commits[0].0, None)]),
        )
        .unwrap_err();
        let text = format!("{e:#}");
        assert!(text.contains("must be the top commit"), "{text}");
        assert!(text.contains("Add c1"), "{text}");

        // No entries at all.
        let e = plan_prs("b", &commits, &open, &taken(&open), &[], Some(&[])).unwrap_err();
        assert!(format!("{e:#}").contains("tip commit"), "{e:#}");

        // Wrong order: the second commit's SHA in the first entry.
        let specs = [spec(&commits[1].0, Some(24)), spec(&commits[0].0, Some(25))];
        let e = plan_prs("b", &commits, &open, &taken(&open), &[], Some(&specs)).unwrap_err();
        assert!(
            format!("{e:#}").contains("doesn't name a commit above the previous entry's"),
            "{e:#}"
        );

        // Not a hex SHA at all.
        let specs = [spec("xyz", None), spec(&commits[1].0, None)];
        assert!(plan_prs("b", &commits, &open, &taken(&open), &[], Some(&specs)).is_err());

        let specs = [spec(&commits[0].0, Some(99)), spec(&commits[1].0, None)];
        let e = plan_prs("b", &commits, &open, &taken(&open), &[], Some(&specs)).unwrap_err();
        assert!(
            format!("{e:#}")
                .contains("#99 isn't an open pull request this session is associated with"),
            "{e:#}"
        );

        let specs = [spec(&commits[0].0, Some(24)), spec(&commits[1].0, Some(24))];
        let e = plan_prs("b", &commits, &open, &taken(&open), &[], Some(&specs)).unwrap_err();
        assert!(
            format!("{e:#}").contains("#24 can only have one tip commit"),
            "{e:#}"
        );
    }

    /// A PR takes the commits from above the tip below it up to its own
    /// tip, and a new one is titled from its bottom commit.
    #[test]
    fn prs_span_commits_up_to_their_tips() {
        let commits = commits(5);
        let open = [pr(24, "b"), pr(25, "b-2")];
        let specs = [
            spec(&commits[2].0, Some(24)),
            spec(&commits[3].0, None),
            spec(&commits[4].0[..9], Some(25)),
        ];
        let (planned, dropped) =
            plan_prs("b", &commits, &open, &taken(&open), &[], Some(&specs)).unwrap();
        assert!(dropped.is_empty());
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
                (commits[2].0.as_str(), 3, commits[0].1.as_str(), "b"),
                (commits[3].0.as_str(), 1, commits[3].1.as_str(), "b-3"),
                (commits[4].0.as_str(), 1, commits[4].1.as_str(), "b-2"),
            ]
        );

        // All of them in one new PR.
        let (planned, dropped) = plan_prs(
            "b",
            &commits,
            &open,
            &taken(&open),
            &[],
            Some(&[spec_branch(&commits[4].0, "dev/me/all")]),
        )
        .unwrap();
        assert_eq!(dropped, open.to_vec());
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].commits, 5);
        assert_eq!(planned[0].message, commits[0].1);
        assert_eq!(planned[0].branch, "dev/me/all");
    }

    /// A PR the session didn't open stays open when it's left out, at
    /// the bottom as the base of what stays, or at the top.
    #[test]
    fn a_joined_pr_can_be_left_out_at_either_end() {
        let open = [joined(12, "a"), pr(14, "c"), joined(15, "d")];
        assert_eq!(left_out(&open, None, &[]).unwrap(), LeftOut::default());
        let left = left_out(&open, Some(&[14]), &[]).unwrap();
        assert_eq!(left.base, [joined(12, "a")]);
        assert_eq!(left.top, [joined(15, "d")]);
        assert!(left.contains(12) && left.contains(15) && !left.contains(14));
        // Naming one in `close` closes it instead, like one the session
        // opened and leaves out.
        let left = left_out(&open, Some(&[14]), &[12]).unwrap();
        assert_eq!((left.base, left.top), (vec![], vec![joined(15, "d")]));
        // Everything left out: new pull requests stack on the top one.
        let all = [joined(12, "a"), joined(13, "b")];
        let left = left_out(&all, Some(&[]), &[]).unwrap();
        assert_eq!((left.base, left.top), (all.to_vec(), vec![]));
    }

    /// Leaving out the middle one of three would leave two chains.
    #[test]
    fn a_joined_pr_in_the_middle_cant_be_left_out() {
        let open = [joined(12, "a"), joined(13, "b"), joined(14, "c")];
        let e = left_out(&open, Some(&[12, 14]), &[]).unwrap_err();
        let text = format!("{e:#}");
        assert!(text.contains("#13 sits between"), "{text}");
        assert!(text.contains("no longer be one chain"), "{text}");
        left_out(&open, Some(&[12, 14]), &[13]).unwrap();
        // One left at the top needs the pull request below it to stay.
        let open = [pr(12, "a"), pr(13, "b"), joined(14, "c")];
        let e = left_out(&open, Some(&[12]), &[]).unwrap_err();
        assert!(format!("{e:#}").contains("#14 stays open, stacked on #13"));
        left_out(&open, Some(&[12, 13]), &[]).unwrap();
    }

    /// `close` takes only the session's open pull requests that `prs`
    /// doesn't name, and needs `prs`.
    #[test]
    fn close_names_pull_requests_left_out() {
        let open = [joined(12, "a"), pr(13, "b")];
        let e = left_out(&open, Some(&[12, 13]), &[12]).unwrap_err();
        assert!(format!("{e:#}").contains("both `prs` and `close`"), "{e:#}");
        let e = left_out(&open, Some(&[13]), &[99]).unwrap_err();
        assert!(format!("{e:#}").contains("#99 isn't an open pull request"));
        let e = left_out(&open, None, &[12]).unwrap_err();
        assert!(format!("{e:#}").contains("`close` needs `prs`"), "{e:#}");
    }

    fn bases(of: &[(u64, &str)]) -> BTreeMap<u64, String> {
        of.iter().map(|(n, b)| (*n, (*b).to_owned())).collect()
    }

    /// A call that spans a PR someone retargeted is refused, and one
    /// that stays on one side of the break isn't.
    #[test]
    fn a_retargeted_pr_breaks_the_chain() {
        let open = [joined(12, "a"), joined(13, "b"), joined(14, "c")];
        let now = bases(&[(12, "main"), (13, "a"), (14, "main")]);
        let none = LeftOut::default();
        let e = check_breaks(&open, &now, None, &none, &[]).unwrap_err();
        let text = format!("{e:#}");
        assert!(
            text.contains("#14 is no longer stacked on #13, its base is `main` now"),
            "{text}"
        );
        assert!(text.contains("still associated with all"), "{text}");
        assert!(text.contains("#12, #13 or #14"), "{text}");
        assert!(text.contains("`handoff`"), "{text}");
        let left = left_out(&open, Some(&[12, 13]), &[]).unwrap();
        check_breaks(&open, &now, Some(&[12, 13]), &left, &[]).unwrap();
        // Leaving out the whole side below the break cuts it off: it
        // isn't the base of the one kept anymore.
        let mut left = left_out(&open, Some(&[14]), &[]).unwrap();
        cut_at_breaks(&open, &now, &mut left);
        assert_eq!(left.cut, open[..2]);
        assert!(left.base.is_empty());
        check_breaks(&open, &now, Some(&[14]), &left, &[]).unwrap();
        assert_eq!(
            trunk_branch(&left, &open[2..], &[], &now).as_deref(),
            Some("main")
        );
        // A PR left at the bottom above a break stays the base; the ones
        // below it are cut off.
        let below = bases(&[(12, "main"), (13, "main"), (14, "b")]);
        let mut left = left_out(&open, Some(&[14]), &[]).unwrap();
        cut_at_breaks(&open, &below, &mut left);
        assert_eq!((left.cut.len(), left.base.len()), (1, 1));
        check_breaks(&open, &below, Some(&[14]), &left, &[]).unwrap();
        // Keeping a PR below the break still spans it.
        let mut left = left_out(&open, Some(&[13, 14]), &[]).unwrap();
        cut_at_breaks(&open, &now, &mut left);
        assert!(left.cut.is_empty());
        assert!(check_breaks(&open, &now, Some(&[13, 14]), &left, &[]).is_err());
        // An intact chain, and one whose bases aren't known, pass.
        let intact = bases(&[(12, "main"), (13, "a"), (14, "b")]);
        check_breaks(&open, &intact, None, &none, &[]).unwrap();
        check_breaks(&open, &BTreeMap::new(), None, &none, &[]).unwrap();
    }

    /// A closed middle PR leaves the one above it on the closed one's
    /// branch, which breaks the chain as well.
    #[test]
    fn a_closed_middle_pr_breaks_the_chain() {
        let open = [pr(12, "a"), pr(14, "c")];
        let now = bases(&[(12, "main"), (14, "b")]);
        let e = check_breaks(&open, &now, None, &LeftOut::default(), &[13]).unwrap_err();
        let text = format!("{e:#}");
        assert!(text.contains("#14 is no longer stacked on #12"), "{text}");
        assert!(text.contains("(#13 was closed)"), "{text}");
    }

    /// The stack goes into the base of its bottom PR, past the session's
    /// merged ones, or onto the top PR that the call leaves at the
    /// bottom.
    #[test]
    fn the_trunk_follows_the_bottom_pr() {
        let none = LeftOut::default();
        let open = [joined(12, "a"), pr(13, "b")];
        let now = bases(&[(11, "release"), (12, "main"), (13, "a")]);
        assert_eq!(
            trunk_branch(&none, &open, &[], &now).as_deref(),
            Some("main")
        );
        let left = left_out(&open, Some(&[13]), &[]).unwrap();
        assert_eq!(
            trunk_branch(&left, &open[1..], &[], &now).as_deref(),
            Some("a")
        );
        // #12 merged and its branch is still #13's base: #13 lands where
        // #12 went.
        assert_eq!(
            trunk_branch(&none, &open[1..], &open[..1], &now).as_deref(),
            Some("main")
        );
        // Every PR merged: new work goes where the top one went.
        assert_eq!(
            trunk_branch(&none, &[], &[pr(11, "z")], &now).as_deref(),
            Some("release")
        );
        assert_eq!(trunk_branch(&none, &open, &[], &BTreeMap::new()), None);
        assert_eq!(trunk_branch(&none, &[], &[], &now), None);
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

    /// Managed PRs must be one linear run of open PRs; they come back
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
            spec(&commits[0].0, Some(24)),
            spec_branch(&commits[1].0, "dev/me/topic"),
            spec(&commits[2].0, None),
        ];
        assert_eq!(
            plan(plan_prs(
                "b",
                &commits,
                &open,
                &taken(&open),
                &[],
                Some(&specs)
            )),
            (
                vec![
                    ("b".into(), Some(24)),
                    ("dev/me/topic".into(), None),
                    ("b-2".into(), None),
                ],
                vec![]
            )
        );
    }

    /// `branch` only goes with a new PR, since an open one's branch is
    /// already set.
    #[test]
    fn branch_with_a_pr_errors() {
        let commits = commits(2);
        let open = [pr(24, "b"), pr(25, "b-2")];
        let specs = [
            PrSpec {
                branch: Some("dev/me/topic".into()),
                ..spec(&commits[0].0, Some(24))
            },
            spec(&commits[1].0, Some(25)),
        ];
        let e = plan_prs("b", &commits, &open, &taken(&open), &[], Some(&specs)).unwrap_err();
        let text = format!("{e:#}");
        assert!(text.contains("branch can't change"), "{text}");
        assert!(text.contains("#24"), "{text}");
    }

    /// Two new PRs can't get the same branch, whether two entries name
    /// it or one names a branch the plan already generated.
    #[test]
    fn duplicate_branches_error() {
        let commits = commits(2);
        let specs = [
            spec_branch(&commits[0].0, "dev/me/topic"),
            spec_branch(&commits[1].0, "dev/me/topic"),
        ];
        let e = plan_prs("b", &commits, &[], &[], &[], Some(&specs)).unwrap_err();
        let text = format!("{e:#}");
        assert!(
            text.contains("can't share the branch `dev/me/topic`"),
            "{text}"
        );

        let specs = [spec(&commits[0].0, None), spec_branch(&commits[1].0, "b")];
        let e = plan_prs("b", &commits, &[], &[], &[], Some(&specs)).unwrap_err();
        assert!(
            format!("{e:#}").contains("can't share the branch `b`"),
            "{e:#}"
        );
    }

    /// A branch a PR of the session already used can't name a new one.
    #[test]
    fn taken_branch_errors() {
        let commits = commits(1);
        let open = [pr(24, "b")];
        let specs = [spec_branch(&commits[0].0, "b")];
        let e = plan_prs("b", &commits, &open, &taken(&open), &[], Some(&specs)).unwrap_err();
        let text = format!("{e:#}");
        assert!(text.contains("already uses the branch `b`"), "{text}");
    }

    /// An abbreviated SHA names its commit too.
    #[test]
    fn abbreviated_shas() {
        let commits = commits(2);
        let specs = [
            spec(&commits[0].0[..7], None),
            spec(&commits[1].0[..12], Some(25)),
        ];
        let open = [pr(25, "b-2")];
        assert_eq!(
            plan(plan_prs(
                "b",
                &commits,
                &open,
                &taken(&open),
                &[],
                Some(&specs)
            )),
            (vec![("b".into(), None), ("b-2".into(), Some(25))], vec![])
        );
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
        assert_eq!(plan_stack(&[7], &[7], None, None, None, &[]), StackOp::Keep);
        assert_eq!(
            plan_stack(&[7, 8], &[7, 8], None, None, None, &[]),
            StackOp::Create(vec![7, 8])
        );
    }

    /// A source PR in no stack that the session is associated with is one of the
    /// session's PRs already, so it isn't stacked twice.
    #[test]
    fn stack_has_an_associated_source_once() {
        assert_eq!(
            plan_stack(&[5, 7], &[5, 7], Some(5), None, None, &[]),
            StackOp::Create(vec![5, 7])
        );
        assert_eq!(
            plan_stack(&[5], &[5], Some(5), None, None, &[]),
            StackOp::Keep
        );
        // Stacking on it still puts it at the bottom.
        assert_eq!(
            plan_stack(&[7], &[7], Some(5), None, None, &[]),
            StackOp::Create(vec![5, 7])
        );
    }

    /// Unchanged PRs keep their stack; new ones append to it.
    #[test]
    fn stack_appends() {
        let g = stack(3, &[7, 8]);
        assert_eq!(
            plan_stack(&[7, 8], &[7, 8], None, Some(&g), None, &[]),
            StackOp::Keep
        );
        assert_eq!(
            plan_stack(&[7, 8, 9], &[7, 8, 9], None, Some(&g), None, &[]),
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
            plan_stack(&[7, 9], &[7, 8, 9], None, Some(&g), None, &[]),
            StackOp::Rebuild {
                stack: 3,
                old: vec![7, 8, 9],
                new: vec![7, 9]
            }
        );
        assert_eq!(
            plan_stack(&[8, 7, 9], &[7, 8, 9], None, Some(&g), None, &[]),
            StackOp::Rebuild {
                stack: 3,
                old: vec![7, 8, 9],
                new: vec![8, 7, 9]
            }
        );
        assert_eq!(
            plan_stack(&[9], &[7, 8, 9], None, Some(&g), None, &[]),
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
            plan_stack(&[7], &[7], Some(5), None, Some(&ss), &[]),
            StackOp::Add {
                stack: 3,
                prs: vec![7]
            }
        );
        // #5 in the middle of [4, 5, 6]: ours get their own stack.
        let mid = stack(3, &[4, 5, 6]);
        assert_eq!(
            plan_stack(&[7, 8], &[7, 8], Some(5), None, Some(&mid), &[]),
            StackOp::Create(vec![7, 8])
        );
        assert_eq!(
            plan_stack(&[7], &[7], Some(5), None, Some(&mid), &[]),
            StackOp::Keep
        );
        // #5 in no stack: [5, ours].
        assert_eq!(
            plan_stack(&[7], &[7], Some(5), None, None, &[]),
            StackOp::Create(vec![5, 7])
        );
    }

    /// A rebuild keeps the foreign PRs and drops the session's; our own
    /// stack wins over the source's.
    #[test]
    fn stack_shared_rebuild() {
        let g = stack(3, &[4, 5, 7, 8]);
        // #8 was the session's and is dropped; #4 and #5 are foreign.
        assert_eq!(
            plan_stack(&[7], &[7, 8], None, Some(&g), None, &[]),
            StackOp::Rebuild {
                stack: 3,
                old: vec![4, 5, 7, 8],
                new: vec![4, 5, 7]
            }
        );
        let ss = stack(9, &[5]);
        assert_eq!(
            plan_stack(&[7], &[7, 8], Some(5), Some(&g), Some(&ss), &[]),
            StackOp::Rebuild {
                stack: 3,
                old: vec![4, 5, 7, 8],
                new: vec![4, 5, 7]
            }
        );
    }
}
