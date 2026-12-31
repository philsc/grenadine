//! Operations on a local clone, done by running `git`.
//!
//! Everything here blocks; async callers go through `spawn_blocking`.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use grenadine_core::api::{Blob, ChangeStatus, FileChange, WorktreeFile};
use grenadine_core::file_order;
use grenadine_core::versions::CommitGraph;

/// Refs that grenadine writes into the clone live under this prefix.
pub const REF_PREFIX: &str = "refs/grenadine/pr";

/// Blobs larger than this are sent to the page as binary, without contents.
const MAX_TEXT_BLOB: u64 = 4 << 20;

/// git gives up on an HTTP transfer that stays slower than this many
/// bytes a second for `Repo::low_speed_time` seconds.
const LOW_SPEED_LIMIT: u32 = 1000;

/// How long an HTTP transfer may stay below `LOW_SPEED_LIMIT`.
const LOW_SPEED_TIME: u32 = 60;

/// A `git fetch` credential header, redacted in `Debug` output so a
/// `Repo` can be logged without leaking the token.
#[derive(Clone)]
struct AuthHeader(String);

impl std::fmt::Debug for AuthHeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AuthHeader(<redacted>)")
    }
}

/// A local clone of a GitHub repository.
#[derive(Clone, Debug)]
pub struct Repo {
    pub path: PathBuf,
    /// `owner/name` on GitHub.
    pub slug: String,
    /// The `http.https://github.com/.extraHeader` value sent on fetches.
    auth: Option<AuthHeader>,
    /// Seconds before git gives up on a stalled HTTP transfer. Without
    /// it, a fetch on a dead connection hangs until TCP gives up, which
    /// takes many minutes, while holding the repository's git lock: the
    /// sync poll and every push or worktree of the repository wait for it.
    /// It applies to pushes too: a `--quiet` push gets no progress from
    /// GitHub while it checks and applies the uploaded pack, so a push
    /// whose server side takes longer than this fails, possibly after
    /// its refs landed. The next sync retries it. The same goes for a
    /// `--quiet` fetch whose server takes longer than this to build the
    /// pack, such as the first fetch of a very large repository; that one
    /// fails again on every retry. Keepalive packets don't help: they're
    /// a few bytes every few seconds, far below `LOW_SPEED_LIMIT`.
    low_speed_time: u32,
}

/// Whether a failed fetch's error came from a stalled or unreachable
/// connection rather than from a commit the server doesn't have. A stall
/// mid-transfer shows as `RPC failed; curl 28 Operation too slow`.
/// Other `RPC failed` errors, such as an HTTP 5xx, don't count, so that a
/// missing commit can never block its whole batch on every sync.
fn is_transport_error(err: &str) -> bool {
    ["too slow", "unable to access"]
        .iter()
        .any(|m| err.contains(m))
}

/// Parses `owner/name` out of a GitHub remote URL.
fn github_slug(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .or_else(|| url.strip_prefix("https://github.com/"))
        .or_else(|| url.strip_prefix("http://github.com/"))?;
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let (owner, name) = rest.split_once('/')?;
    if owner.is_empty() || name.is_empty() || name.contains('/') {
        return None;
    }
    Some(format!("{owner}/{name}"))
}

impl Repo {
    /// Opens the clone at `path`. `remote` must point at github.com; it
    /// only identifies the repository, fetches go over HTTPS.
    pub fn open(path: &Path, remote: &str) -> Result<Repo> {
        let mut repo = Repo {
            path: path
                .canonicalize()
                .with_context(|| format!("no such directory: {}", path.display()))?,
            slug: String::new(),
            auth: None,
            low_speed_time: LOW_SPEED_TIME,
        };
        // Read the configured URL rather than `git remote get-url`, which
        // applies `url.*.insteadOf` rewrites.
        let url = repo
            .git(&["config", "--get", &format!("remote.{remote}.url")])
            .with_context(|| format!("{} has no remote named {remote}", path.display()))?;
        repo.slug = github_slug(url.trim())
            .ok_or_else(|| anyhow!("remote {remote} ({}) is not a github.com URL", url.trim()))?;
        Ok(repo)
    }

    /// Authenticates HTTPS fetches to github.com with a GitHub token.
    pub fn with_token(mut self, token: &str) -> Repo {
        let basic =
            base64::engine::general_purpose::STANDARD.encode(format!("x-access-token:{token}"));
        self.auth = Some(AuthHeader(format!("Authorization: Basic {basic}")));
        self
    }

    /// The HTTPS URL fetches go to, regardless of the remote's own URL.
    fn fetch_url(&self) -> String {
        format!("https://github.com/{}.git", self.slug)
    }

    fn command(&self) -> Command {
        let mut c = Command::new("git");
        c.arg("-C").arg(&self.path);
        // Never prompt for credentials; a fetch that needs them should fail.
        c.env("GIT_TERMINAL_PROMPT", "0");
        let mut config = vec![
            ("http.lowSpeedLimit", LOW_SPEED_LIMIT.to_string()),
            ("http.lowSpeedTime", self.low_speed_time.to_string()),
        ];
        if let Some(auth) = &self.auth {
            // Pass the credential through the environment so the token
            // never appears in argv, a URL, or a file.
            config.push(("http.https://github.com/.extraHeader", auth.0.clone()));
        }
        c.env("GIT_CONFIG_COUNT", config.len().to_string());
        for (i, (key, value)) in config.into_iter().enumerate() {
            c.env(format!("GIT_CONFIG_KEY_{i}"), key)
                .env(format!("GIT_CONFIG_VALUE_{i}"), value);
        }
        // A new session has no controlling terminal, so ssh or askpass
        // helpers can't open /dev/tty to prompt and stop the process with
        // SIGTTIN/SIGTTOU. It also keeps git out of the terminal's
        // foreground process group, so Ctrl-C lets an in-flight sync
        // finish during shutdown.
        // SAFETY: setsid is async-signal-safe and the closure touches no
        // memory outside the call.
        unsafe {
            c.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        c
    }

    /// Runs git and returns its stdout.
    pub(crate) fn git(&self, args: &[&str]) -> Result<String> {
        let out = self
            .command()
            .args(args)
            .stdin(Stdio::null())
            .output()
            .context("failed to run git")?;
        if !out.status.success() {
            bail!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8(out.stdout)?)
    }

    /// Runs git and reports only whether it succeeded.
    pub(crate) fn git_ok(&self, args: &[&str]) -> bool {
        self.command()
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    pub fn has_commit(&self, sha: &str) -> bool {
        self.git_ok(&["cat-file", "-e", &format!("{sha}^{{commit}}")])
    }

    /// Fetches commits by SHA over HTTPS from the GitHub repository,
    /// skipping ones the clone already has. Returns the SHAs that could
    /// not be fetched.
    pub fn fetch_commits(&self, shas: &[String]) -> Vec<String> {
        let mut wanted: Vec<&str> = shas
            .iter()
            .map(String::as_str)
            .filter(|s| !self.has_commit(s))
            .collect();
        wanted.sort();
        wanted.dedup();
        if wanted.is_empty() {
            return Vec::new();
        }
        let url = self.fetch_url();
        let fetch = |shas: &[&str]| {
            let mut args = vec![
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                &url,
            ];
            args.extend_from_slice(shas);
            self.git(&args)
        };
        let err = match fetch(&wanted) {
            Ok(_) => return Vec::new(),
            Err(e) => format!("{e:#}"),
        };
        // A stalled or unreachable connection fails every fetch the same
        // way, and each would wait out `low_speed_time` again under the
        // repository's git lock. Give up on the whole batch and let the
        // next sync retry it.
        if wanted.len() == 1 || is_transport_error(&err) {
            tracing::warn!("{}: can't fetch {}: {err}", self.slug, wanted.join(" "));
            return wanted.into_iter().map(str::to_owned).collect();
        }
        // One unavailable commit fails the whole fetch; find out which.
        wanted
            .into_iter()
            .filter(|sha| {
                let result = fetch(&[sha]);
                if let Err(e) = &result {
                    tracing::warn!("{}: can't fetch {sha}: {e:#}", self.slug);
                }
                result.is_err()
            })
            .map(str::to_owned)
            .collect()
    }

    /// Fetches the tip of a branch over HTTPS from the GitHub repository
    /// into `local_ref` and returns it.
    pub fn fetch_branch(&self, branch: &str, local_ref: &str) -> Result<String> {
        let refspec = format!("+refs/heads/{branch}:{local_ref}");
        self.git(&[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            &self.fetch_url(),
            &refspec,
        ])?;
        Ok(self.git(&["rev-parse", local_ref])?.trim().to_owned())
    }

    /// The name of the GitHub repository's default branch.
    pub fn default_branch(&self) -> Result<String> {
        let out = self.git(&["ls-remote", "--symref", &self.fetch_url(), "HEAD"])?;
        out.lines()
            .find_map(|l| {
                let (target, _) = l.strip_prefix("ref: refs/heads/")?.split_once('\t')?;
                Some(target.to_owned())
            })
            .ok_or_else(|| anyhow!("{} has no default branch", self.slug))
    }

    /// Fetches the tip of the GitHub repository's default branch into
    /// `local_ref` and returns it.
    pub fn fetch_default_branch(&self, local_ref: &str) -> Result<String> {
        self.fetch_branch(&self.default_branch()?, local_ref)
    }

    /// Pushes each of `refs`, a commit and a branch, over HTTPS to the
    /// GitHub repository's branch, replacing what's there. All or none of
    /// them are pushed. A branch in `leases`, with the commit it's
    /// expected at, is only replaced while it's still there.
    pub fn push_commits(
        &self,
        refs: &[(String, String)],
        leases: &[(String, String)],
    ) -> Result<()> {
        let url = self.fetch_url();
        let mut args = vec!["push".to_owned(), "--quiet".into(), "--atomic".into()];
        args.extend(
            leases
                .iter()
                .map(|(branch, sha)| format!("--force-with-lease=refs/heads/{branch}:{sha}")),
        );
        args.push(url);
        // A leased branch's refspec has no `+`, which would override the
        // lease.
        args.extend(refs.iter().map(|(sha, branch)| {
            let force = match leases.iter().any(|(b, _)| b == branch) {
                true => "",
                false => "+",
            };
            format!("{force}{sha}:refs/heads/{branch}")
        }));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.git(&args)?;
        Ok(())
    }

    /// Which of `branches` exist on the GitHub repository.
    pub fn remote_branches(&self, branches: &[String]) -> Result<BTreeSet<String>> {
        let mut found = BTreeSet::new();
        if branches.is_empty() {
            return Ok(found);
        }
        let mut args = vec!["ls-remote".to_owned(), "--heads".into(), self.fetch_url()];
        args.extend(branches.iter().map(|b| format!("refs/heads/{b}")));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        for line in self.git(&args)?.lines() {
            if let Some(branch) = line
                .split_once('\t')
                .and_then(|(_, r)| r.strip_prefix("refs/heads/"))
            {
                found.insert(branch.to_owned());
            }
        }
        Ok(found)
    }

    /// The commits that those of `branches` that exist on the GitHub
    /// repository are at, by branch.
    pub fn remote_heads(&self, branches: &[String]) -> Result<BTreeMap<String, String>> {
        let mut found = BTreeMap::new();
        if branches.is_empty() {
            return Ok(found);
        }
        let mut args = vec!["ls-remote".to_owned(), "--heads".into(), self.fetch_url()];
        args.extend(branches.iter().map(|b| format!("refs/heads/{b}")));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        for line in self.git(&args)?.lines() {
            if let Some((sha, branch)) = line
                .split_once('\t')
                .and_then(|(sha, r)| Some((sha, r.strip_prefix("refs/heads/")?)))
            {
                found.insert(branch.to_owned(), sha.to_owned());
            }
        }
        Ok(found)
    }

    /// Whether `name` is a valid git branch name.
    pub fn valid_branch_name(&self, name: &str) -> bool {
        self.git_ok(&["check-ref-format", "--branch", name])
    }

    /// Deletes the GitHub repository's `branches`, all or none of them. One
    /// that comes with a commit is only deleted while it's still there.
    pub fn delete_branches(&self, branches: &[(String, Option<String>)]) -> Result<()> {
        if branches.is_empty() {
            return Ok(());
        }
        let mut args = vec!["push".to_owned(), "--quiet".into(), "--atomic".into()];
        args.extend(branches.iter().filter_map(|(b, at)| {
            let at = at.as_ref()?;
            Some(format!("--force-with-lease=refs/heads/{b}:{at}"))
        }));
        args.push(self.fetch_url());
        args.extend(branches.iter().map(|(b, _)| format!(":refs/heads/{b}")));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.git(&args)?;
        Ok(())
    }

    /// The commit checked out in the clone.
    pub fn head(&self) -> Result<String> {
        Ok(self.git(&["rev-parse", "HEAD"])?.trim().to_owned())
    }

    /// Fast-forwards the clone's checkout, a branch or a detached HEAD, to
    /// `sha`. Fails rather than merging, or overwriting local changes.
    pub fn merge_ff_only(&self, sha: &str) -> Result<()> {
        self.git(&["merge", "--quiet", "--ff-only", sha])?;
        Ok(())
    }

    pub fn is_ancestor(&self, ancestor: &str, of: &str) -> bool {
        self.git_ok(&["merge-base", "--is-ancestor", ancestor, of])
    }

    /// The SHAs and messages of the commits in `from..to`, oldest first.
    pub fn commits(&self, from: &str, to: &str) -> Result<Vec<(String, String)>> {
        let out = self.git(&[
            "log",
            "--reverse",
            "--format=%H%x00%B%x00",
            &format!("{from}..{to}"),
        ])?;
        let mut fields = out.split('\0').map(str::trim);
        let mut commits = Vec::new();
        while let (Some(sha), Some(message)) = (fields.next(), fields.next()) {
            commits.push((sha.to_owned(), message.to_owned()));
        }
        Ok(commits)
    }

    /// The commits that `head` has and none of `without` has, each after its
    /// parents.
    pub fn own_commits(&self, head: &str, without: &[String]) -> Result<Vec<Commit>> {
        // Plumbing, so the user's log settings don't apply.
        let mut args = vec![
            "rev-list",
            "--no-commit-header",
            "--topo-order",
            "--reverse",
        ];
        args.extend(["--format=%H%x00%P%x00%B%x00", head, "--not"]);
        args.extend(without.iter().map(String::as_str));
        let out = self.git(&args)?;
        let mut fields = out.split('\0').map(str::trim);
        let mut commits = Vec::new();
        while let (Some(sha), Some(parents), Some(message)) =
            (fields.next(), fields.next(), fields.next())
        {
            commits.push(Commit {
                sha: sha.to_owned(),
                parents: parents.split(' ').map(str::to_owned).collect(),
                message: message.to_owned(),
            });
        }
        Ok(commits)
    }

    /// The commits in `limit..head` whose patch `upstream` already has an
    /// equivalent of, oldest first.
    pub fn applied_upstream(&self, upstream: &str, head: &str, limit: &str) -> Result<Vec<String>> {
        let out = self.git(&["cherry", upstream, head, limit])?;
        Ok(out
            .lines()
            .filter_map(|l| l.strip_prefix("- ").map(str::to_owned))
            .collect())
    }

    /// The commits that a branch had at `old` and lost when it was rewritten
    /// to `new`, newest first, without those on `trunk`. None when `old`
    /// isn't in this clone anymore.
    pub fn removed_commits(&self, old: &str, new: &str, trunk: &str) -> Result<Vec<String>> {
        if !self.has_commit(old) {
            return Ok(Vec::new());
        }
        let out = self.git(&["rev-list", old, &format!("^{new}"), &format!("^{trunk}")])?;
        Ok(out.lines().map(str::to_owned).collect())
    }

    /// The `removed_commits` that `tip` still has, so that pushing it would
    /// bring them back.
    pub fn restored_commits(
        &self,
        old: &str,
        new: &str,
        tip: &str,
        trunk: &str,
    ) -> Result<Vec<String>> {
        let mut removed = self.removed_commits(old, new, trunk)?;
        if !removed.is_empty() {
            let has = self.removed_commits(tip, new, trunk)?;
            let has: BTreeSet<&String> = has.iter().collect();
            removed.retain(|sha| has.contains(sha));
        }
        Ok(removed)
    }

    /// Whether all that `new` has beyond `old` and `trunk` are copies of
    /// `old`'s commits, as after a rebase. A merge commit isn't one, since
    /// it may hold changes of its own. Neither is a commit that differs only
    /// in whitespace, which `git cherry` would take for a copy, or only in
    /// its message.
    pub fn only_replays(&self, old: &str, new: &str, trunk: &str) -> bool {
        self.unseen_commits(old, new, trunk)
            .is_ok_and(|unseen| !unseen)
    }

    /// Whether `new` has commits beyond `old` and `trunk` that aren't copies
    /// of `old`'s.
    fn unseen_commits(&self, old: &str, new: &str, trunk: &str) -> Result<bool> {
        let (old_, new_, trunk_) = (format!("^{old}"), format!("^{new}"), format!("^{trunk}"));
        if !self
            .git(&["rev-list", "--merges", new, &old_, &trunk_])?
            .is_empty()
        {
            return Ok(true);
        }
        // The SHA, patch-id and message of each commit.
        let commits = |tip: &str, without: &str| -> Result<Vec<(String, Option<String>, String)>> {
            self.git(&["rev-list", "--no-merges", tip, without, &trunk_])?
                .lines()
                .map(|sha| {
                    let patch = self.diff_patch_id(&format!("{sha}^"), sha)?;
                    // Plumbing, so the user's log settings don't apply.
                    let args = ["rev-list", "-1", "--no-commit-header", "--format=%B", sha];
                    let message = self.git(&args)?;
                    Ok((sha.to_owned(), patch, message))
                })
                .collect()
        };
        let added = commits(new, &old_)?;
        if added.is_empty() {
            return Ok(false);
        }
        let seen = commits(old, &new_)?;
        Ok(added.iter().any(|(sha, patch, message)| {
            !seen.iter().any(|(old, old_patch, old_message)| {
                message == old_message && (patch == old_patch || self.replays(old, sha))
            })
        }))
    }

    /// Whether replaying the commit `old` onto the parent of `new` gives
    /// exactly `new`'s files. Their patch-ids differ even so when the lines
    /// around the change aren't the same in both places. `false` when git
    /// can't tell, e.g. one older than 2.40, which has no `--merge-base`.
    fn replays(&self, old: &str, new: &str) -> bool {
        let base = format!("--merge-base={old}^");
        let onto = format!("{new}^");
        // Fails on a conflict.
        let Ok(replayed) = self.git(&["merge-tree", "--write-tree", &base, &onto, old]) else {
            return false;
        };
        self.git(&["rev-parse", &format!("{new}^{{tree}}")])
            .is_ok_and(|tree| tree.trim() == replayed.trim())
    }

    /// Runs git in the worktree at `path` and returns its stdout.
    fn git_in(&self, path: &Path, args: &[&str]) -> Result<String> {
        let path = path.to_str().context("the worktree path isn't UTF-8")?;
        let mut all = vec!["-C", path];
        all.extend_from_slice(args);
        self.git(&all)
    }

    /// The commit checked out in the worktree at `path`.
    pub fn worktree_head(&self, path: &Path) -> Result<String> {
        Ok(self.git_in(path, &["rev-parse", "HEAD"])?.trim().to_owned())
    }

    /// The full SHA of the commit that `rev` names in the worktree at `path`.
    pub fn worktree_commit(&self, path: &Path, rev: &str) -> Result<String> {
        let rev = format!("{rev}^{{commit}}");
        let args = ["rev-parse", "--verify", "--end-of-options", &rev];
        Ok(self.git_in(path, &args)?.trim().to_owned())
    }

    /// Why the worktree at `path` isn't ready to land, e.g. the files with
    /// uncommitted changes; `None` when it is.
    pub fn worktree_unfinished(&self, path: &Path) -> Result<Option<String>> {
        let ops = [
            ("rebase-merge", "rebase"),
            ("rebase-apply", "rebase"),
            ("MERGE_HEAD", "merge"),
            ("CHERRY_PICK_HEAD", "cherry-pick"),
        ];
        for (file, op) in ops {
            let file = self.git_in(path, &["rev-parse", "--git-path", file])?;
            if path.join(file.trim()).exists() {
                return Ok(Some(format!("a {op} is in progress")));
            }
        }
        let status = self.git_in(path, &["status", "--porcelain"])?;
        Ok((!status.trim().is_empty())
            .then(|| format!("there are uncommitted changes:\n{}", status.trim_end())))
    }

    /// The unstaged changes in the worktree at `path`: the files whose
    /// working copy differs from the index, and the untracked files that
    /// aren't ignored, as additions, in the order diffs list them. Symlinks
    /// and submodules are left out.
    pub fn worktree_changes(&self, path: &Path) -> Result<Vec<WorktreeFile>> {
        // Without optional locks, git doesn't take the index's lock to
        // refresh it, which could make the agent's own git commands fail.
        let diff = self.git_in(path, &["--no-optional-locks", "diff", "--raw", "-z"])?;
        let mut changes = parse_raw_diff(&diff)?;
        let untracked = self.git_in(
            path,
            &[
                "--no-optional-locks",
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
            ],
        )?;
        changes.extend(
            untracked
                .split('\0')
                .filter(|p| !p.is_empty())
                .map(|p| FileChange {
                    status: ChangeStatus::Added,
                    old_path: None,
                    new_path: Some(p.to_owned()),
                    old_blob: None,
                    new_blob: None,
                }),
        );
        changes.sort_by(|a, b| file_order::cmp(a.path(), b.path()));
        let ids: Vec<String> = changes.iter().filter_map(|c| c.old_blob.clone()).collect();
        let mut olds = self.blobs(&ids)?;
        let mut files = Vec::new();
        for mut change in changes {
            let new = match &change.new_path {
                Some(p) => {
                    let p = path.join(p);
                    match std::fs::symlink_metadata(&p) {
                        // Symlinks, and submodules' directories.
                        Ok(m) if !m.is_file() => continue,
                        Ok(_) => Some(to_blob(std::fs::read(&p)?)),
                        // Deleted since git looked.
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                        Err(e) => return Err(e.into()),
                    }
                }
                None => None,
            };
            let old = change.old_blob.take().and_then(|id| olds.remove(&id));
            // The index may only have stale timestamps for the file.
            if old == new {
                continue;
            }
            change.new_blob = None;
            files.push(WorktreeFile { change, old, new });
        }
        Ok(files)
    }

    /// How many files `worktree_changes` would list, roughly: it doesn't
    /// read the files, so symlinks and submodules count too.
    pub fn worktree_unstaged_count(&self, path: &Path) -> Result<usize> {
        let changed = self.git_in(path, &["--no-optional-locks", "diff", "--name-only", "-z"])?;
        let untracked = self.git_in(
            path,
            &[
                "--no-optional-locks",
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
            ],
        )?;
        let paths: std::collections::HashSet<&str> = changed
            .split('\0')
            .chain(untracked.split('\0'))
            .filter(|p| !p.is_empty())
            .collect();
        Ok(paths.len())
    }

    /// How many files in the worktree at `path` differ from its commit:
    /// changed, staged or not, or untracked.
    pub fn worktree_uncommitted_count(&self, path: &Path) -> Result<usize> {
        let status = self.git_in(
            path,
            &[
                "--no-optional-locks",
                "status",
                "--porcelain",
                "--no-renames",
                "--untracked-files=all",
            ],
        )?;
        Ok(status.lines().filter(|l| !l.is_empty()).count())
    }

    /// How many commits the worktree at `path` has that none of `known`
    /// has. Commits of `known` the clone doesn't have are left out.
    pub fn worktree_commits_beyond(&self, path: &Path, known: &[String]) -> Result<usize> {
        let mut args = vec!["rev-list", "--count", "HEAD", "--not"];
        args.extend(
            known
                .iter()
                .filter(|sha| self.has_commit(sha))
                .map(String::as_str),
        );
        let count = self.git_in(path, &args)?;
        count
            .trim()
            .parse()
            .with_context(|| format!("git rev-list --count printed {count:?}"))
    }

    /// Rebases the commits after `upstream` in the worktree at `path` onto
    /// `onto`. A rebase that stops, e.g. at a conflict, is aborted and
    /// returns false.
    pub fn worktree_rebase(&self, path: &Path, onto: &str, upstream: &str) -> Result<bool> {
        if self
            .git_in(path, &["rebase", "--quiet", "--onto", onto, upstream])
            .is_ok()
        {
            return Ok(true);
        }
        self.git_in(path, &["rebase", "--abort"])?;
        Ok(false)
    }

    /// Checks out `base` on a new branch in a new worktree at `path`.
    pub fn worktree_add(&self, path: &Path, branch: &str, base: &str) -> Result<()> {
        let path = path.to_str().context("the worktree path isn't UTF-8")?;
        self.git(&["worktree", "add", "--quiet", "-b", branch, path, base])?;
        Ok(())
    }

    /// Removes a worktree, changes and all, and deletes its branch. Either
    /// may be gone already.
    pub fn worktree_remove(&self, path: &Path, branch: &str) -> Result<()> {
        self.worktree_remove_only(path)?;
        self.branch_delete(branch)
    }

    /// Removes a worktree, changes and all, but not its branch. It may be
    /// gone already.
    pub fn worktree_remove_only(&self, path: &Path) -> Result<()> {
        let path = path.to_str().context("the worktree path isn't UTF-8")?;
        if Path::new(path).exists() {
            self.git(&["worktree", "remove", "--force", "--force", path])?;
        } else {
            self.git(&["worktree", "prune"])?;
        }
        Ok(())
    }

    /// Points `branch`'s upstream at `upstream_ref`, a ref in this clone
    /// (a `.` remote), so `@{u}` resolves to it in the branch's worktrees.
    pub fn set_upstream(&self, branch: &str, upstream_ref: &str) -> Result<()> {
        self.git(&["config", &format!("branch.{branch}.remote"), "."])?;
        self.git(&["config", &format!("branch.{branch}.merge"), upstream_ref])?;
        Ok(())
    }

    /// Deletes a local branch, merged or not. It may be gone already.
    pub fn branch_delete(&self, branch: &str) -> Result<()> {
        if self.git_ok(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ]) {
            self.git(&["branch", "-D", branch])?;
        }
        Ok(())
    }

    /// The clone's worktrees, the main one included, with the branch each
    /// has checked out; `None` for a detached HEAD.
    pub fn worktrees(&self) -> Result<Vec<(PathBuf, Option<String>)>> {
        let out = self.git(&["worktree", "list", "--porcelain", "-z"])?;
        let mut worktrees = Vec::new();
        for line in out.split('\0') {
            if let Some(path) = line.strip_prefix("worktree ") {
                worktrees.push((PathBuf::from(path), None));
            } else if let Some(branch) = line.strip_prefix("branch refs/heads/")
                && let Some((_, b)) = worktrees.last_mut()
            {
                *b = Some(branch.to_owned());
            }
        }
        Ok(worktrees)
    }

    pub fn merge_base(&self, a: &str, b: &str) -> Option<String> {
        self.git(&["merge-base", a, b])
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    /// The stable patch-id of the diff from `from` to `to`, which is the
    /// same for two diffs that change the same lines in the same way,
    /// whatever their line numbers. `None` when they don't differ.
    /// Whitespace counts: it can change what code does, e.g. Python's
    /// indentation. `--verbatim` implies `--stable`, whatever the user's
    /// `patchid.stable`.
    pub fn diff_patch_id(&self, from: &str, to: &str) -> Result<Option<String>> {
        // diff-tree is plumbing, so the user's diff settings don't apply.
        // Read as bytes: a file that isn't UTF-8 still has a patch-id.
        // `--full-index` is needed: patch-id hashes a binary diff's
        // `index` line, and abbreviated blob ids could make two different
        // edits of one binary file look the same.
        let args = [
            "diff-tree",
            "-p",
            "--full-index",
            "--no-commit-id",
            from,
            to,
        ];
        let out = self
            .command()
            .args(args)
            .stdin(Stdio::null())
            .output()
            .context("failed to run git")?;
        if !out.status.success() {
            bail!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let diff = out.stdout;
        let mut child = self
            .command()
            .args(["patch-id", "--verbatim"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().unwrap();
        // patch-id writes only once it has read the diff, so a pipe that
        // fills can't stall it while the diff is written here.
        let written = stdin.write_all(&diff);
        drop(stdin);
        let out = child.wait_with_output()?;
        written?;
        if !out.status.success() {
            bail!(
                "git patch-id failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8(out.stdout)?
            .split_whitespace()
            .next()
            .map(str::to_owned))
    }

    /// The refs under `prefix` with the commits they point at.
    pub fn refs(&self, prefix: &str) -> Result<BTreeMap<String, String>> {
        let out = self.git(&["for-each-ref", "--format=%(refname) %(objectname)", prefix])?;
        Ok(out
            .lines()
            .filter_map(|l| l.split_once(' '))
            .map(|(r, o)| (r.to_owned(), o.to_owned()))
            .collect())
    }

    /// Points `set` refs at their commits and deletes the `delete` refs, all
    /// in one transaction.
    pub fn update_refs(&self, set: &[(String, String)], delete: &[String]) -> Result<()> {
        let mut input = String::from("start\n");
        for (r, sha) in set {
            input += &format!("update {r} {sha}\n");
        }
        for r in delete {
            input += &format!("delete {r}\n");
        }
        input += "commit\n";
        let mut child = self
            .command()
            .args(["update-ref", "--stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(input.as_bytes())?;
        let out = child.wait_with_output()?;
        if !out.status.success() {
            bail!(
                "git update-ref failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// The files that differ between the trees of two commits, in the
    /// order diffs list them. Only trees are compared here; the page diffs
    /// the contents.
    pub fn changed_files(&self, from: &str, to: &str) -> Result<Vec<FileChange>> {
        let out = self.git(&[
            "diff-tree",
            "-r",
            "-z",
            "-M",
            "--raw",
            "--no-commit-id",
            from,
            to,
        ])?;
        let mut files = parse_raw_diff(&out)?;
        files.sort_by(|a, b| file_order::cmp(a.path(), b.path()));
        Ok(files)
    }

    /// The contents of blobs.
    pub fn blobs(&self, ids: &[String]) -> Result<BTreeMap<String, Blob>> {
        let mut child = self
            .command()
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut stdin = child.stdin.take().unwrap();
        let input: String = ids.iter().map(|id| format!("{id}\n")).collect();
        let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut blobs = BTreeMap::new();
        for id in ids {
            let mut header = String::new();
            stdout.read_line(&mut header)?;
            let fields: Vec<&str> = header.split_whitespace().collect();
            if fields.get(1) == Some(&"missing") {
                continue;
            }
            let [_, kind, size] = fields[..] else {
                bail!("unexpected cat-file output: {header}");
            };
            let size: u64 = size.parse()?;
            let mut data = vec![0; size as usize + 1];
            stdout.read_exact(&mut data)?;
            data.pop();
            if kind != "blob" {
                continue;
            }
            blobs.insert(id.clone(), to_blob(data));
        }
        writer.join().unwrap()?;
        child.wait()?;
        Ok(blobs)
    }
}

/// A commit and what planning pull requests needs to know of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit {
    pub sha: String,
    pub parents: Vec<String>,
    pub message: String,
}

impl Commit {
    pub fn is_merge(&self) -> bool {
        self.parents.len() > 1
    }

    /// The abbreviated SHA and the subject.
    pub fn summary(&self) -> String {
        let subject = self.message.lines().next().unwrap_or_default();
        format!("{} {subject}", crate::agent::short(&self.sha))
    }
}

impl CommitGraph for Repo {
    fn first_parent_range(&self, from: &str, to: &str) -> Option<Vec<String>> {
        if !self.git_ok(&["merge-base", "--is-ancestor", from, to]) {
            return None;
        }
        let out = self
            .git(&[
                "rev-list",
                "--reverse",
                "--first-parent",
                &format!("{from}..{to}"),
            ])
            .ok()?;
        Some(out.lines().map(str::to_owned).collect())
    }

    fn has(&self, sha: &str) -> bool {
        self.has_commit(sha)
    }
}

const NULL_OID: &str = "0000000000000000000000000000000000000000";

/// A file's contents as the page gets them: without the text when it is
/// binary or too big.
fn to_blob(data: Vec<u8>) -> Blob {
    let size = data.len() as u64;
    let text = if size <= MAX_TEXT_BLOB && !data.contains(&0) {
        String::from_utf8(data).ok()
    } else {
        None
    };
    Blob { text, size }
}

fn parse_raw_diff(out: &str) -> Result<Vec<FileChange>> {
    let mut fields = out.split('\0').filter(|f| !f.is_empty());
    let mut files = Vec::new();
    while let Some(meta) = fields.next() {
        // :old_mode new_mode old_oid new_oid status
        let parts: Vec<&str> = meta.trim_start_matches(':').split(' ').collect();
        let [old_mode, new_mode, old_oid, new_oid, status] = parts[..] else {
            bail!("unexpected diff-tree output: {meta}");
        };
        let mut path = || {
            fields
                .next()
                .map(str::to_owned)
                .ok_or_else(|| anyhow!("truncated diff-tree output"))
        };
        let (status, old_path, new_path) = match status.chars().next() {
            Some('A') => (ChangeStatus::Added, None, Some(path()?)),
            Some('D') => (ChangeStatus::Deleted, Some(path()?), None),
            Some('R') => (ChangeStatus::Renamed, Some(path()?), Some(path()?)),
            Some('C') => (ChangeStatus::Copied, Some(path()?), Some(path()?)),
            Some('T') => {
                let p = path()?;
                (ChangeStatus::TypeChanged, Some(p.clone()), Some(p))
            }
            _ => {
                let p = path()?;
                (ChangeStatus::Modified, Some(p.clone()), Some(p))
            }
        };
        // Submodules (mode 160000) have commits, not blobs.
        let blob =
            |mode: &str, oid: &str| (oid != NULL_OID && mode != "160000").then(|| oid.to_owned());
        files.push(FileChange {
            status,
            old_blob: old_path.as_ref().and_then(|_| blob(old_mode, old_oid)),
            new_blob: new_path.as_ref().and_then(|_| blob(new_mode, new_oid)),
            old_path,
            new_path,
        });
    }
    Ok(files)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(
            github_slug("git@github.com:a/b.git").as_deref(),
            Some("a/b")
        );
        assert_eq!(
            github_slug("https://github.com/a/b").as_deref(),
            Some("a/b")
        );
        assert_eq!(
            github_slug("https://github.com/a/b.git/").as_deref(),
            Some("a/b")
        );
        assert_eq!(
            github_slug("ssh://git@github.com/a/b.git").as_deref(),
            Some("a/b")
        );
        assert_eq!(github_slug("https://gitlab.com/a/b"), None);
    }

    /// The `GIT_CONFIG_*` settings `command()` passes to git.
    fn config_env(repo: &Repo) -> BTreeMap<String, String> {
        repo.command()
            .get_envs()
            .filter_map(|(k, v)| {
                let k = k.to_str()?;
                let v = v?.to_str()?;
                k.starts_with("GIT_CONFIG_")
                    .then(|| (k.to_owned(), v.to_owned()))
            })
            .collect()
    }

    #[test]
    fn git_gives_up_on_stalled_transfers_and_keeps_the_token() {
        let f = fixture();
        let env = config_env(&f.clone);
        assert_eq!(
            env,
            BTreeMap::from([
                ("GIT_CONFIG_COUNT".into(), "2".into()),
                ("GIT_CONFIG_KEY_0".into(), "http.lowSpeedLimit".into()),
                ("GIT_CONFIG_VALUE_0".into(), "1000".into()),
                ("GIT_CONFIG_KEY_1".into(), "http.lowSpeedTime".into()),
                ("GIT_CONFIG_VALUE_1".into(), "60".into()),
            ])
        );
        let env = config_env(&f.clone.clone().with_token("tok"));
        assert_eq!(env["GIT_CONFIG_COUNT"], "3");
        assert_eq!(env["GIT_CONFIG_KEY_0"], "http.lowSpeedLimit");
        assert_eq!(env["GIT_CONFIG_KEY_1"], "http.lowSpeedTime");
        assert_eq!(
            env["GIT_CONFIG_KEY_2"],
            "http.https://github.com/.extraHeader"
        );
        assert!(env["GIT_CONFIG_VALUE_2"].starts_with("Authorization: Basic "));
    }

    /// Listens on a local port that accepts connections and never
    /// answers, like a dead connection, and returns the port. The
    /// listener thread is left running; it ends with the test process.
    fn silent_server() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let mut open = Vec::new();
            for stream in listener.incoming() {
                open.push(stream);
            }
        });
        port
    }

    #[test]
    fn a_fetch_from_a_server_that_never_answers_fails() {
        let port = silent_server();
        let f = fixture();
        let mut repo = f.clone.clone();
        repo.low_speed_time = 2;
        let start = std::time::Instant::now();
        let result = repo.git(&[
            "fetch",
            "--quiet",
            &format!("http://127.0.0.1:{port}/owner/name.git"),
            "main",
        ]);
        let took = start.elapsed();
        // Check that it was the stall abort, not some other quick failure
        // such as git being unable to reach the listener at all.
        let err = format!("{:#}", result.expect_err("the fetch succeeded"));
        assert!(err.contains("too slow"), "{err}");
        assert!(
            took >= std::time::Duration::from_secs(2) && took < std::time::Duration::from_secs(20),
            "the fetch took {took:?}"
        );
    }

    #[test]
    fn fetching_commits_from_a_server_that_never_answers_gives_up_once() {
        let port = silent_server();
        let f = fixture();
        let mut repo = f.clone.clone();
        repo.low_speed_time = 3;
        // Send the GitHub URL that fetch_commits uses to the silent server
        // instead of the fixture's upstream.
        repo.git(&[
            "config",
            "--unset",
            &format!("url.{}.insteadOf", f.upstream.display()),
        ])
        .unwrap();
        repo.git(&[
            "config",
            &format!("url.http://127.0.0.1:{port}/.insteadOf"),
            "https://github.com/",
        ])
        .unwrap();
        let a = "1234567890123456789012345678901234567890".to_owned();
        let b = "abcdefabcdefabcdefabcdefabcdefabcdefabcd".to_owned();
        let start = std::time::Instant::now();
        let failed = repo.fetch_commits(&[a.clone(), b.clone()]);
        let took = start.elapsed();
        assert_eq!(failed, [a, b]);
        // One stalled fetch, not one more for each commit, which would
        // take at least three times `low_speed_time`.
        assert!(
            took < std::time::Duration::from_secs(2 * u64::from(repo.low_speed_time)),
            "fetch_commits took {took:?}"
        );
    }

    pub(crate) struct Fixture {
        pub(crate) _dir: tempfile::TempDir,
        pub(crate) upstream: PathBuf,
        pub(crate) clone: Repo,
    }

    pub(crate) fn run(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    pub(crate) fn commit(dir: &Path, file: &str, contents: &str) -> String {
        std::fs::write(dir.join(file), contents).unwrap();
        run(dir, &["add", file]);
        run(dir, &["commit", "-q", "-m", file]);
        run(dir, &["rev-parse", "HEAD"])
    }

    /// An "upstream" repository and a clone of it whose remote is renamed to
    /// look like GitHub, with HTTPS fetches redirected to the upstream
    /// directory.
    pub(crate) fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let upstream = dir.path().join("upstream");
        let clone = dir.path().join("clone");
        std::fs::create_dir(&upstream).unwrap();
        run(&upstream, &["init", "-q", "-b", "main"]);
        // GitHub lets clients fetch any commit by SHA.
        run(
            &upstream,
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );
        commit(&upstream, "a", "1\n");
        run(
            dir.path(),
            &["clone", "-q", upstream.to_str().unwrap(), "clone"],
        );
        run(
            &clone,
            &[
                "remote",
                "set-url",
                "origin",
                "git@github.com:owner/name.git",
            ],
        );
        run(
            &clone,
            &[
                "config",
                &format!("url.{}.insteadOf", upstream.display()),
                "https://github.com/owner/name.git",
            ],
        );
        let clone = Repo::open(&clone, "origin").unwrap();
        Fixture {
            _dir: dir,
            upstream,
            clone,
        }
    }

    /// A change made on `base`, the same change rebased onto a newer
    /// `main`, and a different change on that `main`, in `f`'s clone.
    pub(crate) struct Rebased {
        pub base: String,
        pub change: String,
        pub main: String,
        pub rebased: String,
        pub changed: String,
    }

    pub(crate) fn rebased(f: &Fixture) -> Rebased {
        let dir = &f.clone.path;
        let base = run(dir, &["rev-parse", "HEAD"]);
        let change = commit(dir, "b", "x\n");
        run(dir, &["checkout", "-q", &base]);
        let main = commit(dir, "c", "y\n");
        run(dir, &["cherry-pick", &change]);
        let rebased = run(dir, &["rev-parse", "HEAD"]);
        run(dir, &["checkout", "-q", &main]);
        let changed = commit(dir, "b", "z\n");
        Rebased {
            base,
            change,
            main,
            rebased,
            changed,
        }
    }

    #[test]
    fn patch_ids_of_diffs() {
        let f = fixture();
        let r = rebased(&f);
        let id = |from: &str, to: &str| f.clone.diff_patch_id(from, to).unwrap();
        let change = id(&r.base, &r.change);
        assert!(change.is_some());
        assert_eq!(change, id(&r.main, &r.rebased));
        assert_ne!(change, id(&r.main, &r.changed));
        assert_eq!(id(&r.main, &r.main), None);
        // A change that differs only in whitespace is another change.
        let dir = &f.clone.path;
        run(dir, &["checkout", "-q", &r.main]);
        let spaced = commit(dir, "b", " x\n");
        assert_ne!(change, id(&r.main, &spaced));
        // A file that isn't UTF-8 has one too.
        std::fs::write(dir.join("latin1"), b"caf\xe9\n").unwrap();
        run(dir, &["add", "latin1"]);
        run(dir, &["commit", "-qm", "latin1"]);
        let latin1 = run(dir, &["rev-parse", "HEAD"]);
        assert!(id(&spaced, &latin1).is_some());
        assert!(f.clone.diff_patch_id(&r.main, "0000").is_err());
    }

    #[test]
    fn open_reads_the_slug() {
        let f = fixture();
        assert_eq!(f.clone.slug, "owner/name");
        assert!(Repo::open(&f.clone.path, "nope").is_err());
    }

    #[test]
    fn debug_does_not_leak_the_token() {
        let f = fixture();
        let repo = f.clone.with_token("hunter2");
        let debug = format!("{repo:?}");
        assert!(!debug.contains("hunter2"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }

    #[test]
    fn token_goes_to_git_config_env() {
        let f = fixture();
        let repo = f.clone.with_token("secret");
        let header = repo
            .git(&["config", "--get", "http.https://github.com/.extraheader"])
            .unwrap();
        assert_eq!(
            header.trim(),
            "Authorization: Basic eC1hY2Nlc3MtdG9rZW46c2VjcmV0"
        );
    }

    #[test]
    fn fetches_unreachable_commits_by_sha() {
        let f = fixture();
        let clone = f.clone.with_token("secret");
        run(&f.upstream, &["checkout", "-q", "-b", "pr"]);
        let c1 = commit(&f.upstream, "b", "1\n");
        let c2 = commit(&f.upstream, "b", "2\n");
        // Rewrite the branch so that c2 is unreachable upstream.
        run(&f.upstream, &["reset", "-q", "--hard", &c1]);
        let c3 = commit(&f.upstream, "b", "3\n");

        let bogus = "1234567890123456789012345678901234567890".to_owned();
        let failed = clone.fetch_commits(&[c2.clone(), c3.clone(), bogus.clone()]);
        assert_eq!(failed, [bogus]);
        assert!(clone.has_commit(&c2));
        assert!(clone.has_commit(&c3));

        assert_eq!(clone.first_parent_range(&c1, &c3), Some(vec![c3.clone()]));
        assert_eq!(clone.first_parent_range(&c2, &c3), None);
    }

    #[test]
    fn refs_and_merge_bases() {
        let f = fixture();
        let main = run(&f.upstream, &["rev-parse", "HEAD"]);
        run(&f.upstream, &["checkout", "-q", "-b", "pr"]);
        let v1 = commit(&f.upstream, "b", "1\n");
        run(&f.upstream, &["checkout", "-q", "main"]);
        commit(&f.upstream, "c", "1\n");

        let target = format!("{REF_PREFIX}/1/target");
        f.clone.fetch_branch("main", &target).unwrap();
        assert!(f.clone.fetch_commits(std::slice::from_ref(&v1)).is_empty());
        assert_eq!(f.clone.merge_base(&v1, &target), Some(main));

        let v1_ref = format!("{REF_PREFIX}/1/v1");
        f.clone
            .update_refs(&[(v1_ref.clone(), v1.clone())], &[])
            .unwrap();
        let refs = f.clone.refs(REF_PREFIX).unwrap();
        assert_eq!(refs.get(&v1_ref), Some(&v1));
        f.clone
            .update_refs(&[], std::slice::from_ref(&v1_ref))
            .unwrap();
        assert!(!f.clone.refs(REF_PREFIX).unwrap().contains_key(&v1_ref));
    }

    /// `set_upstream` makes `@{u}` the given ref in the branch's
    /// worktree, and deleting the branch removes its `branch.*` config.
    #[test]
    fn set_upstream_resolves_in_the_worktree() {
        let f = fixture();
        let main = run(&f.upstream, &["rev-parse", "HEAD"]);
        let target = format!("{REF_PREFIX}/1/target");
        f.clone
            .update_refs(&[(target.clone(), main.clone())], &[])
            .unwrap();
        let worktree = f._dir.path().join("w");
        f.clone.worktree_add(&worktree, "b", &main).unwrap();
        f.clone.set_upstream("b", &target).unwrap();
        assert_eq!(
            run(&worktree, &["rev-parse", "--symbolic-full-name", "@{u}"]),
            target
        );
        assert_eq!(run(&worktree, &["rev-parse", "@{u}"]), main);
        f.clone.worktree_remove(&worktree, "b").unwrap();
        assert!(f.clone.git(&["config", "--get", "branch.b.merge"]).is_err());
        assert!(
            f.clone
                .git(&["config", "--get", "branch.b.remote"])
                .is_err()
        );
    }

    #[test]
    fn changed_files_and_blobs() {
        let f = fixture();
        let base = run(&f.upstream, &["rev-parse", "HEAD"]);
        commit(&f.upstream, "b", "hello\n");
        std::fs::write(f.upstream.join("bin"), b"\0\x01").unwrap();
        run(&f.upstream, &["add", "bin"]);
        run(&f.upstream, &["rm", "-q", "a"]);
        run(&f.upstream, &["commit", "-q", "-m", "x"]);
        let head = run(&f.upstream, &["rev-parse", "HEAD"]);
        f.clone.fetch_commits(std::slice::from_ref(&head));

        let files = f.clone.changed_files(&base, &head).unwrap();
        let summary: Vec<_> = files
            .iter()
            .map(|c| (c.status, c.path().to_owned()))
            .collect();
        assert_eq!(
            summary,
            [
                (ChangeStatus::Deleted, "a".to_owned()),
                (ChangeStatus::Added, "b".to_owned()),
                (ChangeStatus::Added, "bin".to_owned()),
            ]
        );
        let ids: Vec<String> = files
            .iter()
            .flat_map(|c| c.old_blob.iter().chain(&c.new_blob))
            .cloned()
            .collect();
        let blobs = f.clone.blobs(&ids).unwrap();
        assert_eq!(
            blobs[files[0].old_blob.as_ref().unwrap()].text.as_deref(),
            Some("1\n")
        );
        assert_eq!(
            blobs[files[1].new_blob.as_ref().unwrap()].text.as_deref(),
            Some("hello\n")
        );
        assert_eq!(blobs[files[2].new_blob.as_ref().unwrap()].text, None);
    }

    #[test]
    fn worktrees() {
        let f = fixture();
        let tip = f
            .clone
            .fetch_default_branch("refs/grenadine/agent/trunk")
            .unwrap();
        assert_eq!(tip, run(&f.upstream, &["rev-parse", "HEAD"]));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wt");
        f.clone
            .worktree_add(&path, "grenadine/agent/x", &tip)
            .unwrap();
        assert_eq!(std::fs::read_to_string(path.join("a")).unwrap(), "1\n");
        assert_eq!(
            run(&path, &["branch", "--show-current"]),
            "grenadine/agent/x"
        );
        let detached = dir.path().join("detached");
        run(
            &f.clone.path,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                detached.to_str().unwrap(),
            ],
        );
        let listed = f.clone.worktrees().unwrap();
        assert_eq!(listed.len(), 3, "{listed:?}");
        assert_eq!(listed[0].1.as_deref(), Some("main"));
        assert!(listed.contains(&(
            path.canonicalize().unwrap(),
            Some("grenadine/agent/x".into())
        )));
        assert!(listed.contains(&(detached.canonicalize().unwrap(), None)));

        // Uncommitted changes don't stop the removal.
        std::fs::write(path.join("b"), "2\n").unwrap();
        f.clone.worktree_remove(&path, "grenadine/agent/x").unwrap();
        assert!(!path.exists());
        assert!(!f.clone.git_ok(&[
            "rev-parse",
            "--verify",
            "--quiet",
            "refs/heads/grenadine/agent/x"
        ]));
        // Removing it again is fine.
        f.clone.worktree_remove(&path, "grenadine/agent/x").unwrap();
    }

    #[test]
    fn worktree_changes() {
        let f = fixture();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wt");
        f.clone.worktree_add(&path, "x", "HEAD").unwrap();
        commit(&path, "b", "b\n");
        commit(&path, "c", "c\n");
        commit(&path, "d", "d\n");
        assert!(f.clone.worktree_changes(&path).unwrap().is_empty());
        assert_eq!(f.clone.worktree_unstaged_count(&path).unwrap(), 0);

        std::fs::write(path.join("a"), "1\n2\n").unwrap();
        std::fs::remove_file(path.join("b")).unwrap();
        // Staged changes aren't shown, only what changed since.
        std::fs::write(path.join("c"), "c\nstaged\n").unwrap();
        run(&path, &["add", "c"]);
        std::fs::write(path.join("c"), "c\nstaged\nunstaged\n").unwrap();
        std::fs::write(path.join("d"), "d\n").unwrap();
        run(&path, &["add", "d"]);
        std::fs::write(path.join("new"), "new\n").unwrap();
        std::fs::write(path.join("bin"), b"\0\x01").unwrap();
        std::fs::write(path.join(".gitignore"), "ignored\n").unwrap();
        std::fs::write(path.join("ignored"), "x\n").unwrap();
        std::os::unix::fs::symlink("a", path.join("link")).unwrap();

        // The listed files, and the symlink.
        assert_eq!(f.clone.worktree_unstaged_count(&path).unwrap(), 7);
        let files = f.clone.worktree_changes(&path).unwrap();
        let text = |b: &Option<Blob>| b.as_ref().map(|b| b.text.clone());
        let summary: Vec<_> = files
            .iter()
            .map(|w| {
                (
                    w.change.status,
                    w.change.path().to_owned(),
                    text(&w.old),
                    text(&w.new),
                )
            })
            .collect();
        let s = |t: &str| Some(Some(t.to_owned()));
        assert_eq!(
            summary,
            // Untracked files are listed among the others, in path order.
            [
                (
                    ChangeStatus::Added,
                    ".gitignore".to_owned(),
                    None,
                    s("ignored\n")
                ),
                (
                    ChangeStatus::Modified,
                    "a".to_owned(),
                    s("1\n"),
                    s("1\n2\n")
                ),
                (ChangeStatus::Deleted, "b".to_owned(), s("b\n"), None),
                (ChangeStatus::Added, "bin".to_owned(), None, Some(None)),
                (
                    ChangeStatus::Modified,
                    "c".to_owned(),
                    s("c\nstaged\n"),
                    s("c\nstaged\nunstaged\n")
                ),
                (ChangeStatus::Added, "new".to_owned(), None, s("new\n")),
            ]
        );
        assert!(
            files
                .iter()
                .all(|w| w.change.old_blob.is_none() && w.change.new_blob.is_none())
        );
    }

    #[test]
    fn worktree_changes_list_headers_before_their_sources() {
        let f = fixture();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wt");
        f.clone.worktree_add(&path, "x", "HEAD").unwrap();
        commit(&path, "foo.cpp", "int x;\n");
        std::fs::write(path.join("foo.cpp"), "int y;\n").unwrap();
        // Untracked, so git lists it after the tracked foo.cpp.
        std::fs::write(path.join("foo.h"), "int y;\n").unwrap();

        let files = f.clone.worktree_changes(&path).unwrap();
        let paths: Vec<_> = files.iter().map(|w| w.change.path()).collect();
        assert_eq!(paths, ["foo.h", "foo.cpp"]);
    }

    #[test]
    fn changed_files_list_headers_before_their_sources() {
        let f = fixture();
        let base = run(&f.upstream, &["rev-parse", "HEAD"]);
        for name in ["foo.cpp", "foo.h", "foo_test.cpp", "main.cpp"] {
            std::fs::write(f.upstream.join(name), "x\n").unwrap();
        }
        run(&f.upstream, &["add", "."]);
        run(&f.upstream, &["commit", "-q", "-m", "x"]);
        let head = run(&f.upstream, &["rev-parse", "HEAD"]);
        f.clone.fetch_commits(std::slice::from_ref(&head));

        let files = f.clone.changed_files(&base, &head).unwrap();
        let paths: Vec<_> = files.iter().map(FileChange::path).collect();
        assert_eq!(paths, ["foo.h", "foo.cpp", "foo_test.cpp", "main.cpp"]);
    }
}
