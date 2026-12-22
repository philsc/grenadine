//! Agent sessions driven from the UI. Each session works in its own git
//! worktree; every prompt runs one turn with the session's `Backend` (the
//! Claude Code backend is in `claude.rs`), and the turn's output becomes
//! the session's transcript. Each prompt comes with a permission mode;
//! the backend asks about the tool uses that the mode doesn't decide on
//! its own, and the user answers on the page.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use futures::future::BoxFuture;
use grenadine_core::api::{
    AgentBackend, AgentBackendInfo, AgentEvent, AgentEventKind, AgentModelInfo, AgentSession,
    AgentStatus, ApprovalOption, ApprovePrPushes, Attachment, AutoReviewState, BusySession,
    GENERAL, Landed, LandedPr, NewAgent, PermissionMode, PrDetail, PrKey, PromptImage, ServerEvent,
    SessionKind, TERMINAL_TITLE, WrapUp, WrapUpTarget, leading_command, with_skill,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, BufReader};
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::claude;
use crate::db::AssociatedPr;
use crate::devin;
use crate::git::{PushRef, REF_PREFIX, Repo};
use crate::github::{PrStatus, RefField, StackLookup};
use crate::pr_plan::{
    Above, Based, Commit, Planned, PrSpec, StackOp, chain, chain_above, commit_list, default_specs,
    list, not_associated, plan_prs, plan_stack, reachable, runs,
};
use crate::reflow::{COMMIT_WIDTH, overlong_hint, reflow, wrap_description};
use crate::sync::{ClonedRepo, State};

/// The ref the trunk's tip is fetched into before a session branches off it.
pub(crate) const TRUNK_REF: &str = "refs/grenadine/agent/trunk";
/// The ref a pull request's target branch is fetched into while a session's
/// commits are pushed. One ref per repository is enough because pushing
/// holds the repository's git lock.
const TARGET_REF: &str = "refs/grenadine/agent/target";
/// Where the heads of the PRs a session joins, and of the ones that moved
/// when it pushed, are put under each PR's number, for the agent to merge.
pub(crate) const STACK_REF: &str = "refs/grenadine/agent/stack";

/// The most images one prompt may come with.
pub const MAX_IMAGES: usize = 20;

/// The largest image a prompt may come with, in bytes. The Claude API
/// takes images up to 5 MB.
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// The image types Claude takes, with the extensions they're stored with.
const IMAGE_TYPES: [(&str, &str); 4] = [
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/gif", "gif"),
    ("image/webp", "webp"),
];

/// How long a deleted session's processes get to exit before they're
/// killed.
pub const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a backend that couldn't list its models goes before it's
/// asked again, so that one that hangs doesn't hold up every request.
const LISTING_RETRY: Duration = Duration::from_secs(5 * 60);

/// How much of a backend's stderr is kept to explain a crash.
const STDERR_TAIL: usize = 4096;

/// What Claude is asked when there's uncommitted work to wrap up.
const COMMIT_PROMPT: &str = "Wrap up: commit all of your changes with descriptive commit \
     messages that follow this repository's conventions. Don't change anything else.";

/// What Claude is asked when there's uncommitted work to open PRs for.
const PR_COMMIT_PROMPT: &str = "Wrap up: commit all of your changes with descriptive commit \
     messages that follow this repository's conventions. A change to a pull request that is \
     open already goes into a commit of its own on top. Other commits each become a pull request \
     in a stack, so make each one a self-contained change that builds and passes the tests on its \
     own. Don't change anything else.";

/// A wrap-up in progress.
#[derive(Clone, Debug)]
struct Pending {
    target: WrapUpTarget,
    /// The mode and model Claude's turns for the wrap-up go with.
    mode: PermissionMode,
    model: Option<String>,
    /// Claude was already asked to get the worktree ready once.
    asked: bool,
}

/// Where a wrap-up stands after a try at landing.
#[derive(Debug, PartialEq)]
enum Step {
    Landed {
        landed: Landed,
        /// What landing did besides opening or updating the PRs, e.g.
        /// closing a PR the mapping dropped.
        notes: Vec<String>,
    },
    /// Claude has to fix the worktree first, as `prompt` tells it.
    Ask { reason: String, prompt: String },
    /// The agent picks the new pull requests' branch names first, as
    /// `prompt` asks it to.
    NameBranches { prompt: String },
    /// The commits can be pushed. Only `plan_push` ends with this.
    Push(PushPlan),
}

/// The user's answer to a permission request.
#[derive(Debug, Default)]
pub struct Decision {
    pub allow: bool,
    pub message: Option<String>,
    /// The mode an approved plan goes on in.
    pub mode: Option<PermissionMode>,
    /// The id of the offered option the user picked, if the request
    /// offered any.
    pub option: Option<String>,
    /// The answers to `AskUserQuestion`, by question.
    pub answers: Option<BTreeMap<String, Vec<String>>>,
    /// For `handoff`: the session to start, as the user edited it.
    pub handoff: Option<NewAgent>,
}

/// An agent backend: what runs sessions' turns and background jobs.
/// Adding one takes an impl of this and an arm in `Agents::backend`; what
/// it offers that never changes, like its permission modes, is on
/// `AgentBackend`.
pub trait Backend: Send + Sync {
    /// The models it offers; an error while they can't be listed.
    fn models(&self) -> BoxFuture<'_, Result<Vec<AgentModelInfo>>>;

    /// Runs `turn` of `session` and returns the status the session ends
    /// up in; `sink` gets what the turn's output means for the transcript.
    fn turn<'a>(
        &'a self,
        state: &'a Arc<State>,
        session: &'a AgentSession,
        turn: Turn<'a>,
        sink: TurnSink<'a>,
    ) -> BoxFuture<'a, Result<AgentStatus>>;

    /// Runs `job` in `cwd`, on a model of its own for the job's kind, and
    /// returns the answer, in the shape of the job's schema.
    fn structured<'a>(
        &'a self,
        job: &'a JobSpec<'a>,
        cwd: &'a Path,
    ) -> BoxFuture<'a, Result<Value>>;
}

/// One prompt's turn: what it says and how it runs.
pub struct Turn<'a> {
    pub prompt: &'a str,
    pub images: &'a [String],
    /// What the agent is told about the files attached to the prompt, if
    /// any; it goes in the prompt, before its text.
    pub attached: Option<&'a str>,
    pub mode: &'a PermissionMode,
    /// `None` or `default` keeps the backend's default.
    pub model: Option<String>,
    /// The session's grenadine MCP endpoint.
    pub mcp_url: &'a str,
    /// What the agent is told beyond the prompt: Claude gets them
    /// appended to its system prompt, Devin as the prompt's first block.
    pub notes: &'a [String],
}

/// What a background job is for. Each backend runs each kind on a model
/// of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    /// A title for a new session's first prompt.
    Summary,
    /// What a deleted session left behind.
    Scan,
    /// Which cleanup items are stale.
    Prune,
    /// A handoff from a session's transcript, for the user.
    Handoff,
    /// Whether a finished turn's last message asks the user for
    /// something.
    NeedsInput,
}

impl JobKind {
    /// What it's called in errors.
    pub fn name(self) -> &'static str {
        match self {
            JobKind::Summary => "summary",
            JobKind::Scan => "scan",
            JobKind::Prune => "prune",
            JobKind::Handoff => "handoff",
            JobKind::NeedsInput => "needs-input check",
        }
    }
}

/// What a background job may use besides its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobTools {
    /// Nothing.
    None,
    /// Reading files, and the read-only commands that `cleanup` lists.
    ReadOnly,
}

/// What a background job may spend on each backend, in the backend's
/// cost unit.
#[derive(Clone, Copy, Debug)]
pub struct Budget {
    /// On Claude Code, in USD.
    pub usd: f64,
    /// On Devin, in ACU.
    pub acu: f64,
}

/// A background job, like a summary or a cleanup scan, that answers in a
/// JSON schema's shape without a session: what it's for, what it may use
/// and spend, and where it runs.
pub struct JobSpec<'a> {
    pub kind: JobKind,
    pub schema: &'a Value,
    pub input: &'a str,
    pub tools: JobTools,
    pub budget: Budget,
    /// A directory it may read besides where it runs, on a backend that
    /// can.
    pub add_dir: Option<&'a Path>,
    /// The clone it runs in, so that it can ask git about the repo; Devin,
    /// which has no `--setting-sources user`, loads the clone's own rules
    /// and hooks there. Without one, it runs in a private directory of its
    /// own: the backends load instructions, settings and even hooks from
    /// where they run, and a shared directory like /tmp could hold anyone's.
    pub clone: Option<&'a Path>,
    /// How long it may take before it's killed.
    pub timeout: Duration,
}

/// The error of a job on a backend that isn't offered, e.g. because it
/// can't list its models right now.
#[derive(Debug)]
pub struct NotOffered(pub AgentBackend);

impl std::fmt::Display for NotOffered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} isn't offered", self.0.label())
    }
}

impl std::error::Error for NotOffered {}

/// The error of listing a backend's models when its executable isn't
/// there, with what the listing said.
#[derive(Debug)]
pub struct NotInstalled(pub String);

impl std::fmt::Display for NotInstalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for NotInstalled {}

/// Whether `e` came from trying to spawn an executable that isn't
/// there.
fn is_missing(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|s| s.downcast_ref::<std::io::Error>())
        .any(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// A fresh directory, gone again once it's dropped, for a background
/// process to run in. The backends load instructions, settings and hooks
/// from where they run and from its parents, so it's in a parent only
/// this user can write to, never in a shared one like /tmp.
pub fn private_dir() -> Result<tempfile::TempDir> {
    let parent = private_parent(
        std::env::var_os("XDG_RUNTIME_DIR"),
        std::env::var_os("XDG_CACHE_HOME"),
        std::env::var_os("HOME"),
    )?;
    Ok(tempfile::Builder::new()
        .prefix("grenadine-")
        .tempdir_in(&parent)?)
}

/// Where `private_dir` makes its directories: the runtime directory if
/// it's this user's alone, else `grenadine/jobs` in the cache directory,
/// which only this user may use.
fn private_parent(
    runtime: Option<std::ffi::OsString>,
    cache: Option<std::ffi::OsString>,
    home: Option<std::ffi::OsString>,
) -> Result<PathBuf> {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let set = |v: Option<std::ffi::OsString>| v.filter(|v| !v.is_empty()).map(PathBuf::from);
    // SAFETY: getuid can't fail and touches no memory.
    let uid = unsafe { libc::getuid() };
    if let Some(runtime) = set(runtime)
        && let Ok(m) = std::fs::metadata(&runtime)
        && m.is_dir()
        && m.uid() == uid
        && m.mode() & 0o077 == 0
    {
        return Ok(runtime);
    }
    let cache = set(cache)
        .or_else(|| set(home).map(|h| h.join(".cache")))
        .context("neither XDG_RUNTIME_DIR nor HOME is set")?;
    let dir = cache.join("grenadine").join("jobs");
    std::fs::create_dir_all(&dir).with_context(|| format!("can't create {}", dir.display()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("can't make {} private", dir.display()))?;
    Ok(dir)
}

/// A backend's models: listed once and kept, or the listing's failure
/// kept for `LISTING_RETRY`. A listing without any models counts as a
/// failure, since there's nothing to keep. Whoever asks while it lists waits for that
/// listing.
#[derive(Default)]
pub struct ModelList(tokio::sync::Mutex<Option<Listing>>);

enum Listing {
    Listed(Vec<AgentModelInfo>),
    /// A failure; `missing` marks the executable not being there.
    Failed {
        at: Instant,
        error: String,
        missing: bool,
    },
}

impl ModelList {
    /// The models, from `list` unless they're known; `name` is the
    /// backend's, for the log.
    pub async fn get<F>(&self, name: &str, list: impl FnOnce() -> F) -> Result<Vec<AgentModelInfo>>
    where
        F: Future<Output = Result<Vec<AgentModelInfo>>>,
    {
        let mut listing = self.0.lock().await;
        match &*listing {
            Some(Listing::Listed(models)) => return Ok(models.clone()),
            Some(Listing::Failed { at, error, missing }) if at.elapsed() < LISTING_RETRY => {
                if *missing {
                    return Err(NotInstalled(error.clone()).into());
                }
                bail!("{error}")
            }
            _ => {}
        }
        let listed = list().await.and_then(|m| {
            if m.is_empty() {
                bail!("it listed none")
            } else {
                Ok(m)
            }
        });
        match listed {
            Ok(models) => {
                *listing = Some(Listing::Listed(models.clone()));
                Ok(models)
            }
            Err(e) => {
                let missing = is_missing(&e);
                let error = format!("{e:#}");
                if missing {
                    tracing::debug!("listing {name}'s models: {error}");
                } else {
                    tracing::warn!("listing {name}'s models: {error}");
                }
                *listing = Some(Listing::Failed {
                    at: Instant::now(),
                    error: error.clone(),
                    missing,
                });
                if missing {
                    return Err(NotInstalled(error).into());
                }
                bail!("{error}")
            }
        }
    }
}

/// Stops a turn the way Ctrl-C would. Interrupting a turn again stops it
/// again.
#[derive(Clone)]
pub struct Stopper(Arc<dyn Fn() + Send + Sync>);

impl Stopper {
    pub fn new(stop: impl Fn() + Send + Sync + 'static) -> Stopper {
        Stopper(Arc::new(stop))
    }

    /// Sends `child` SIGINT.
    pub fn sigint(child: &tokio::process::Child) -> Stopper {
        let pid = child.id();
        Stopper::new(move || {
            if let Some(pid) = pid {
                interrupt_pid(pid);
            }
        })
    }

    pub fn stop(&self) {
        (self.0)()
    }
}

/// A command that runs a backend's `exe` for a turn of `session`: in its
/// worktree, in its systemd slice if it has one, outside the server's
/// process group, with its stdio piped, killed when it's dropped.
pub fn backend_command(
    state: &State,
    session: &AgentSession,
    exe: &Path,
) -> tokio::process::Command {
    // `systemd-run --scope` execs `exe`, so the PID stays its own.
    let mut cmd = if let Some(slice) = state.agents.slice_of(&session.id) {
        let mut cmd = tokio::process::Command::new("systemd-run");
        cmd.args(["--user", "--scope", "--quiet", "--collect"])
            .arg(format!("--slice={slice}"))
            .arg("--")
            .arg(exe);
        cmd
    } else {
        tokio::process::Command::new(exe)
    };
    cmd.current_dir(&session.worktree)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // `gh` posts a review to its own repository even from another
    // directory, so the commands `auto_review::posts_review` lets through
    // can leave the repository out.
    if session.kind == SessionKind::AutoReview {
        cmd.env("GH_REPO", &session.repo);
    }
    // Keep it out of the terminal's process group, like git in
    // `Repo::command`, so Ctrl-C on the server doesn't reach it directly.
    // SAFETY: setsid is async-signal-safe and the closure touches no
    // memory outside the call.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd
}

/// Reads all of a backend's `stderr`; the task returns its end, to
/// explain a crash.
pub fn stderr_tail(
    mut stderr: impl AsyncRead + Unpin + Send + 'static,
) -> tokio::task::JoinHandle<String> {
    tokio::spawn(async move {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf).await;
        let text = String::from_utf8_lossy(&buf).trim().to_owned();
        let start = text.len().saturating_sub(STDERR_TAIL);
        let start = (start..=text.len())
            .find(|&i| text.is_char_boundary(i))
            .unwrap_or(0);
        text[start..].to_owned()
    })
}

/// A backend's output, line by line. When the server shuts down
/// meanwhile, the turn is stopped once and the output read on until it
/// ends.
pub struct OutputLines<R> {
    lines: tokio::io::Lines<BufReader<R>>,
    stopper: Stopper,
    stopping: bool,
}

impl<R: AsyncRead + Unpin> OutputLines<R> {
    pub fn new(out: R, stopper: Stopper) -> OutputLines<R> {
        OutputLines {
            lines: BufReader::new(out).lines(),
            stopper,
            stopping: false,
        }
    }

    /// The next line; `None` once the output ends.
    pub async fn next(&mut self, state: &State) -> Result<Option<String>> {
        loop {
            tokio::select! {
                line = self.lines.next_line() => return Ok(line?),
                _ = state.shutdown.cancelled(), if !self.stopping => {
                    self.stopping = true;
                    self.stopper.stop();
                }
            }
        }
    }
}

pub struct Agents {
    /// The Claude Code backend.
    claude: claude::Claude,
    /// The Devin backend.
    devin: devin::Devin,
    antigravity: crate::antigravity::Antigravity,
    /// Worktrees go to `<dir>/<owner>/<name>/<id>`.
    worktrees: PathBuf,
    /// The images sent with prompts go to `<dir>/<id>/<name>`, where `dir`
    /// is `images` next to `worktrees`.
    images: PathBuf,
    /// Files uploaded for prompts that aren't sent yet, `uploads` next to
    /// `worktrees`; see `attachments`.
    uploads: PathBuf,
    /// The files sent with prompts, `attachments` next to `worktrees`.
    attachments: PathBuf,
    /// Held from a new session's draft lookup until its row is inserted,
    /// so a second start of the same draft waits for the first one's
    /// claim of its uploads and then finds its session.
    pub starting: tokio::sync::Mutex<()>,
    /// Where Claude Code reaches this server, e.g. `http://127.0.0.1:8765`.
    base_url: String,
    /// Whether each session's processes go into their own systemd user
    /// slice.
    slices: bool,
    live: std::sync::Mutex<HashMap<String, Live>>,
    /// The sessions being deleted, by ID.
    deleting: Arc<std::sync::Mutex<HashMap<String, Deletions>>>,
    /// The scans of deleted sessions for what they left behind.
    pub scans: crate::cleanup::Scans,
    /// Whether each new session's first prompt is summarized, and each
    /// finished turn's last message checked for whether it asks the user
    /// for something.
    pub summaries: std::sync::atomic::AtomicBool,
    /// The shells opened from the sessions' pages.
    pub terminals: crate::terminal::Terminals,
    /// The sessions' cached unstaged-change counts.
    pub unstaged: crate::unstaged::Unstaged,
}

/// A permission request waiting for the user's answer.
struct PendingRequest {
    /// Answers the request's waiter.
    tx: oneshot::Sender<Decision>,
    /// The answers the backend offers beyond allow/deny.
    options: Vec<ApprovalOption>,
}

/// What only exists while the server runs: the event channel open pages
/// listen to, queued prompts and the pending permission requests.
struct Live {
    events: broadcast::Sender<AgentEvent>,
    /// Authenticates the session's MCP endpoint.
    secret: String,
    /// Prompts waiting for their turn.
    queue: VecDeque<Queued>,
    /// Whether a task is running the queued prompts.
    running: bool,
    /// Stops the current turn.
    stopper: Option<Stopper>,
    /// Takes hints into the current turn, while its backend can take
    /// them; see `Agents::open_hints`.
    hints: Option<mpsc::UnboundedSender<Hint>>,
    /// The user stopped the current turn.
    interrupted: bool,
    /// The agent has answered, and its process goes on for a background
    /// task. A resolved permission request goes back to this wait.
    background: bool,
    /// Permission requests by tool use ID.
    pending: HashMap<String, PendingRequest>,
    /// The mode and model the running turn goes with, for follow-ups a
    /// denied request queues and for handoffs. The mode follows the
    /// agent's own changes.
    turn: Option<(PermissionMode, Option<String>)>,
    /// The wrap-up in progress, if any.
    wrap_up: Option<Pending>,
    /// An update_prs or land_on_checkout call is landing the session's
    /// work. Devin sends a tool call again when it runs over 120 s, so a
    /// second call must not land the same work at the same time.
    landing: bool,
    /// A background job is writing a handoff the user asked for.
    writing_handoff: bool,
    /// The automatic review that the session did is being finished.
    finishing_review: bool,
    /// The user's handoff proposals being answered or answered since the
    /// server started, so that one starts at most one session.
    answered_handoffs: HashSet<String>,
    /// Goes up whenever what the agent last asked the user is settled: a
    /// turn starts, the work lands, or the user says it's done. A check
    /// of a turn's last message only counts while this stays the same.
    asks: u64,
    /// The session's work was landed since its latest turn started.
    landed: bool,
}

/// What the user sent to steer a running turn: a prompt with the names
/// of its images and its attached files, and the mode and model it would
/// have gone with as a turn of its own.
#[derive(Debug)]
pub struct Hint {
    pub prompt: String,
    pub images: Vec<String>,
    pub attachments: Vec<Attachment>,
    /// The turn it steers can't change its mode or model, but a hint
    /// that comes too late for it is queued with these.
    pub mode: PermissionMode,
    pub model: Option<String>,
}

/// A prompt with the names of its images and its attached files, and the
/// mode and model its turn goes with.
struct Queued {
    prompt: String,
    images: Vec<String>,
    attachments: Vec<Attachment>,
    mode: PermissionMode,
    model: Option<String>,
    /// Only make the worktree and open a terminal in it, for a
    /// terminal-only session; there's no prompt and no agent runs.
    prepare: bool,
    /// Whether the user wrote the prompt, rather than the server, as for
    /// a wrap-up's or a review's.
    from_user: bool,
}

impl Live {
    /// Queues `hint` with the mode and model the user sent it with,
    /// unless the user stopped the turn.
    fn requeue(&mut self, hint: Hint) {
        if self.interrupted {
            return;
        }
        self.queue.push_back(Queued {
            prompt: hint.prompt,
            images: hint.images,
            attachments: hint.attachments,
            mode: hint.mode,
            model: hint.model,
            prepare: false,
            from_user: true,
        });
    }

    fn new() -> Live {
        Live {
            events: broadcast::channel(1024).0,
            secret: random_hex(16),
            queue: VecDeque::new(),
            running: false,
            stopper: None,
            hints: None,
            interrupted: false,
            background: false,
            pending: HashMap::new(),
            turn: None,
            wrap_up: None,
            landing: false,
            writing_handoff: false,
            finishing_review: false,
            answered_handoffs: HashSet::new(),
            asks: 0,
            landed: false,
        }
    }
}

fn random_bytes<const N: usize>() -> [u8; N] {
    use std::io::Read as _;
    let mut buf = [0; N];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .expect("can't read /dev/urandom");
    buf
}

pub(crate) fn random_hex(n: usize) -> String {
    random_bytes::<32>()[..n]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// An id for a permission request the backend gave none, `prefix` and 64
/// random bits. Counters such as JSON-RPC ids start over when the backend
/// reconnects, and a repeated id would take an earlier request's answer.
pub fn approval_id(prefix: &str) -> String {
    format!("{prefix}-{}", random_hex(8))
}

/// A random (version 4) UUID, the format Claude Code's session IDs need.
pub fn uuid() -> String {
    let mut b = random_bytes::<16>();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

/// Whether `id` could be a session ID; keeps paths and URLs well-formed.
pub fn valid_id(id: &str) -> bool {
    id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// The session's title: the prompt's first line, shortened.
fn title(prompt: &str) -> String {
    let line = prompt.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let line = line.trim();
    match line.char_indices().nth(80) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_owned(),
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Asks a process to stop the way Ctrl-C would.
fn interrupt_pid(pid: u32) {
    // SAFETY: kill has no memory-safety preconditions.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGINT);
    }
}

/// Whether processes can be put into systemd user slices.
pub fn systemd_available() -> bool {
    std::process::Command::new("systemd-run")
        .args(["--user", "--scope", "--quiet", "--collect", "--", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// The slice that holds the sessions and sits right below the user's
/// systemd manager. It's two levels above a session's slice, since the
/// dashes in [`slice`]'s names nest them: `grenadine.slice` holds
/// `grenadine-agent.slice`, which holds the sessions' slices. The weight
/// has to be on this one: `grenadine-agent.slice` has no siblings to be
/// ranked among, and its parent would still compete at the default.
const AGENTS_SLICE: &str = "grenadine.slice";

/// The sessions' share of a busy CPU, against systemd's default of 100
/// for what else runs under the user's systemd manager, e.g. its
/// services and the scopes of a desktop's or tmux's programs. A few
/// sessions building and testing at once otherwise make a server that
/// runs there slow to answer the page. A session's terminals run in its
/// slice too, so what the user starts in one has the same share.
const AGENTS_CPU_WEIGHT: u32 = 20;

/// Makes the sessions' processes yield the CPU to what else runs under
/// the user's systemd manager when it is busy; with idle cores they run
/// as fast as before. The weight is on the slice above them all because
/// a weight only ranks a slice among its siblings: one on each session's
/// slice or scope would rank the sessions among themselves.
///
/// For the same reason it doesn't reach outside the manager. A login
/// session's scope is a sibling of the whole manager, which keeps its
/// own weight, and the system's services are further out still, so
/// against them the sessions still get all of the manager's share; see
/// [`cpu_weight_caveat`].
///
/// The setting is the manager's, so it lasts until the manager stops, at
/// the latest the next boot; every start of the server sets it again.
/// That also replaces a weight the user gave the slice themselves with
/// `systemctl --user set-property`: there is no setting yet to pick
/// another weight or none.
pub fn lower_agents_cpu_weight() -> Result<()> {
    let out = std::process::Command::new("systemctl")
        .args(["--user", "set-property", "--runtime", AGENTS_SLICE])
        .arg(format!("CPUWeight={AGENTS_CPU_WEIGHT}"))
        .stdin(Stdio::null())
        .output()
        .context("can't run systemctl")?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

/// Why [`lower_agents_cpu_weight`]'s setting doesn't put this process
/// ahead of the sessions, if something says it doesn't.
///
/// A server started from a plain SSH or console login isn't under the
/// user's systemd manager: it is in the login session's scope, beside the
/// manager. And systemd accepts a weight that does nothing when the
/// manager wasn't given the `cpu` controller, as older systemds' weren't by
/// default.
pub fn cpu_weight_caveat() -> Option<&'static str> {
    let own = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let Some(manager) = user_manager_cgroup(&own) else {
        return Some(
            "the server runs outside the systemd user manager, so busy sessions can still slow it down; start it with `systemd-run --user --scope` to put it ahead of them",
        );
    };
    let controllers = Path::new("/sys/fs/cgroup")
        .join(manager.trim_start_matches('/'))
        .join("cgroup.controllers");
    let controllers = std::fs::read_to_string(controllers).ok()?;
    (!controllers.split_whitespace().any(|c| c == "cpu")).then_some(
        "the systemd user manager doesn't control the CPU, so the sessions' lower CPU weight does nothing; delegate `cpu` to user@.service to let it",
    )
}

/// The cgroup of the systemd user manager, `user@<uid>.service`, that
/// `/proc/<pid>/cgroup`'s text names a cgroup inside of, if it does.
fn user_manager_cgroup(cgroups: &str) -> Option<&str> {
    cgroups
        .lines()
        .filter_map(|line| line.splitn(3, ':').nth(2))
        .find_map(|path| {
            let mut end = 0;
            for part in path.split('/').skip(1) {
                end += 1 + part.len();
                if part.starts_with("user@") && part.ends_with(".service") {
                    return Some(&path[..end]);
                }
            }
            None
        })
}

/// The systemd user slice the session's processes run in. A cgroup holds on
/// to daemons that leave claude's process group, like Bazel's server, so
/// stopping the slice stops them too. Dashes nest slices, so the ID loses
/// them; every session's slice is then inside `grenadine-agent.slice`.
fn slice(id: &str) -> String {
    format!("grenadine-agent-{}.slice", id.replace('-', ""))
}

/// A process's state and controlling terminal, from `/proc/<pid>/stat`.
fn proc_stat(pid: u32) -> Option<(char, i64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name before them can contain anything, even `)`.
    let mut fields = stat[stat.rfind(')')? + 1..].split_whitespace();
    let state = fields.next()?.chars().next()?;
    // ppid, pgrp, session, then tty_nr.
    let tty = fields.nth(3)?.parse().ok()?;
    Some((state, tty))
}

fn alive(pid: u32) -> bool {
    proc_stat(pid).is_some_and(|(state, _)| !matches!(state, 'Z' | 'X'))
}

/// Stops the processes working in `dir` that have no terminal, first
/// asking, then killing the ones that don't exit in time. A person's shell
/// there has a terminal and keeps going. `dir` has its symlinks resolved,
/// like the working directories. Returns the output bases of the Bazel
/// servers among them.
fn stop_processes_in(dir: &Path) -> Vec<PathBuf> {
    let me = std::process::id();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut pids: Vec<u32> = entries
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .filter(|&pid| {
            pid != me
                && proc_stat(pid).is_some_and(|(_, tty)| tty == 0)
                && std::fs::read_link(format!("/proc/{pid}/cwd"))
                    .is_ok_and(|cwd| cwd.starts_with(dir))
        })
        .collect();
    let output_bases = pids
        .iter()
        .filter_map(|pid| std::fs::read(format!("/proc/{pid}/cmdline")).ok())
        .flat_map(|cmdline| {
            cmdline
                .split(|&b| b == 0)
                .filter_map(|arg| arg.strip_prefix(b"--output_base="))
                .map(|base| PathBuf::from(std::ffi::OsStr::from_bytes(base)))
                .collect::<Vec<_>>()
        })
        .collect();
    let signal = |pids: &[u32], signal| {
        for &pid in pids {
            // SAFETY: kill has no memory-safety preconditions.
            unsafe {
                libc::kill(pid as libc::pid_t, signal);
            }
        }
    };
    signal(&pids, libc::SIGTERM);
    let deadline = Instant::now() + STOP_TIMEOUT;
    loop {
        pids.retain(|&pid| alive(pid));
        if pids.is_empty() || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    signal(&pids, libc::SIGKILL);
    output_bases
}

/// Where Bazel puts output bases unless told otherwise.
fn bazel_output_user_roots() -> Vec<PathBuf> {
    let Ok(user) = std::env::var("USER") else {
        return Vec::new();
    };
    let caches = [
        std::env::var_os("XDG_CACHE_HOME")
            .filter(|c| !c.is_empty())
            .map(PathBuf::from),
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")),
    ];
    let mut roots: Vec<_> = caches
        .into_iter()
        .flatten()
        .map(|c| c.join("bazel").join(format!("_bazel_{user}")))
        .collect();
    roots.dedup();
    roots
}

/// The output bases in `roots` whose workspace `belongs`. Bazel names the
/// workspace in each one's `DO_NOT_BUILD_HERE`.
fn output_bases(roots: &[PathBuf], belongs: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut bases: Vec<PathBuf> = roots
        .iter()
        .filter_map(|root| std::fs::read_dir(root).ok())
        .flatten()
        .filter_map(|e| {
            let base = e.ok()?.path();
            let workspace = std::fs::read_to_string(base.join("DO_NOT_BUILD_HERE")).ok()?;
            belongs(Path::new(workspace.trim_end())).then_some(base)
        })
        .collect();
    bases.sort();
    bases.dedup();
    bases
}

/// Removes `dir` even though Bazel made parts of it read-only.
fn remove_tree(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fn make_writable(dir: &Path) {
        // Symlinks aren't followed, so nothing outside `dir` changes.
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            return;
        };
        if !meta.is_dir() {
            return;
        }
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700 {
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o700));
        }
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            make_writable(&e.path());
        }
    }
    if std::fs::remove_dir_all(dir).is_ok() {
        return Ok(());
    }
    make_writable(dir);
    std::fs::remove_dir_all(dir)
}

fn remove_output_bases(bases: Vec<PathBuf>) {
    for base in bases {
        match remove_tree(&base) {
            Ok(()) => tracing::info!("removed Bazel output base {}", base.display()),
            Err(e) => tracing::warn!("can't remove Bazel output base {}: {e}", base.display()),
        }
    }
}

/// Removes the Bazel output bases of worktrees in `worktrees` that are
/// gone, e.g. those of sessions deleted before their output bases were.
pub fn remove_orphaned_output_bases(worktrees: &Path) {
    let Ok(worktrees) = worktrees
        .canonicalize()
        .or_else(|_| std::path::absolute(worktrees))
    else {
        return;
    };
    remove_output_bases(output_bases(&bazel_output_user_roots(), |workspace| {
        workspace.starts_with(&worktrees) && !workspace.exists()
    }));
}

/// The branch a new session with `id` works on.
fn session_branch(id: &str) -> String {
    format!("grenadine/agent/{}", &id[..8])
}

/// Removes the worktrees in `worktrees` that no session owns, e.g. those
/// of sessions whose repo wasn't configured when they were deleted, with
/// their branches, and the general sessions' directories that no session
/// owns, then the directories that are left empty. Must run
/// before sessions can be created, which add their worktree first.
pub fn remove_orphaned_worktrees(
    db: &crate::db::Db,
    repos: &BTreeMap<String, Arc<crate::sync::ClonedRepo>>,
    worktrees: &Path,
) -> Result<()> {
    let Ok(root) = worktrees.canonicalize() else {
        return Ok(());
    };
    // Git keeps the path the worktree was added at, which needn't be the
    // canonical one.
    let added = std::path::absolute(worktrees)?;
    // Even sessions this build can't run own what they own.
    let owned: std::collections::BTreeSet<String> = db
        .agents_unchecked()?
        .into_iter()
        .map(|(s, _)| s.branch)
        .collect();
    for (slug, cloned) in repos {
        let repo = &cloned.repo;
        let dirs = [root.join(slug), added.join(slug)];
        let listed = repo.worktrees()?;
        let mut checked_out: std::collections::BTreeSet<String> =
            listed.iter().filter_map(|(_, b)| b.clone()).collect();
        for (path, branch) in listed {
            let Some(id) = path.file_name().and_then(|id| id.to_str()).filter(|id| {
                valid_id(id) && path.parent().is_some_and(|p| dirs.iter().any(|d| d == p))
            }) else {
                continue;
            };
            if db.agent_unchecked(id)?.is_some() {
                continue;
            }
            if let Err(e) = repo.worktree_remove_only(&path) {
                tracing::warn!("can't remove worktree {}: {e:#}", path.display());
                continue;
            }
            tracing::info!("removed orphaned worktree {}", path.display());
            if let Some(branch) = branch {
                checked_out.remove(&branch);
            }
            // Its agent may have switched it to another branch, or
            // detached it; the session's branch is the one to delete.
            let branch = session_branch(id);
            if owned.contains(&branch) || checked_out.contains(&branch) {
                continue;
            }
            match repo.branch_delete(&branch) {
                Ok(()) => tracing::info!("deleted orphaned branch {branch}"),
                Err(e) => tracing::warn!("can't delete branch {branch}: {e:#}"),
            }
        }
    }
    // General sessions' directories aren't worktrees of any clone.
    for dir in std::fs::read_dir(root.join(GENERAL))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = dir.path();
        let Some(id) = path
            .file_name()
            .and_then(|id| id.to_str())
            .filter(|id| valid_id(id))
        else {
            continue;
        };
        if db.agent_unchecked(id)?.is_some() {
            continue;
        }
        match remove_tree(&path) {
            Ok(()) => tracing::info!("removed orphaned directory {}", path.display()),
            Err(e) => tracing::warn!("can't remove {}: {e}", path.display()),
        }
    }
    // Only the `owner/name` levels; the worktrees themselves are gone. A
    // general session's directory may well be empty, and isn't one of them.
    for owner in std::fs::read_dir(&root).into_iter().flatten().flatten() {
        if owner.file_name() == GENERAL {
            let _ = std::fs::remove_dir(owner.path());
            continue;
        }
        for name in std::fs::read_dir(owner.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let _ = std::fs::remove_dir(name.path());
        }
        let _ = std::fs::remove_dir(owner.path());
    }
    Ok(())
}

impl Agents {
    /// Marks the sessions that were running when the server last stopped as
    /// interrupted. `claude` is the executable Claude Code sessions run.
    /// With `slices`, each session's processes go into their own systemd
    /// user slice. With `scans`, deleting a session scans its transcript
    /// for what it left behind. With `summaries`, each new session's first
    /// prompt is summarized, and each finished turn's last message is
    /// checked for whether it asks the user for something.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        db: &crate::db::Db,
        claude: PathBuf,
        devin: devin::DevinConfig,
        antigravity: crate::antigravity::AntigravityConfig,
        worktrees: PathBuf,
        base_url: String,
        slices: bool,
        scans: bool,
        summaries: bool,
    ) -> Result<Agents> {
        db.interrupt_agents()?;
        db.interrupt_auto_reviews(now())?;
        db.fail_open_needs_input_checks()?;
        // The backend runs in the worktrees, so a relative path would
        // resolve differently there.
        let worktrees = std::path::absolute(&worktrees)?;
        Ok(Agents {
            claude: claude::Claude::new(claude),
            devin: devin::Devin::new(devin),
            antigravity: crate::antigravity::Antigravity::new(antigravity),
            images: worktrees.with_file_name("images"),
            uploads: worktrees.with_file_name("uploads"),
            attachments: worktrees.with_file_name("attachments"),
            starting: tokio::sync::Mutex::default(),
            worktrees,
            base_url,
            slices,
            deleting: Arc::default(),
            live: std::sync::Mutex::default(),
            scans: crate::cleanup::Scans::new(scans),
            summaries: summaries.into(),
            terminals: crate::terminal::Terminals::default(),
            unstaged: crate::unstaged::Unstaged::default(),
        })
    }

    /// The systemd user slice the session's processes go into, if they go
    /// into one.
    pub fn slice_of(&self, id: &str) -> Option<String> {
        self.slices.then(|| slice(id))
    }

    /// Whether the sessions' processes go into their own systemd user
    /// slices.
    pub fn slices(&self) -> bool {
        self.slices
    }

    /// Where the sessions' worktrees are.
    pub fn worktrees(&self) -> &Path {
        &self.worktrees
    }

    /// What runs the turns and background jobs of `backend`.
    pub fn backend(&self, backend: AgentBackend) -> &dyn Backend {
        match backend {
            AgentBackend::Claude => &self.claude,
            AgentBackend::Devin => &self.devin,
            AgentBackend::Antigravity => &self.antigravity,
        }
    }

    /// Where the images sent with prompts go.
    pub fn images(&self) -> &Path {
        &self.images
    }

    /// Where files uploaded for prompts wait to be sent.
    pub fn uploads(&self) -> &Path {
        &self.uploads
    }

    /// Where the files sent with prompts go, in a directory per session.
    pub fn attachments(&self) -> &Path {
        &self.attachments
    }

    /// Runs `f` on the session's live state, creating it if needed.
    fn with_live<T>(&self, id: &str, f: impl FnOnce(&mut Live) -> T) -> T {
        let mut live = self.live.lock().unwrap();
        f(live.entry(id.to_owned()).or_insert_with(Live::new))
    }

    /// Settles what the session's agent last asked the user, so that a
    /// check of it still running doesn't count, and runs `f` before any
    /// turn can start.
    pub fn settle_ask<T>(&self, id: &str, f: impl FnOnce() -> T) -> T {
        let mut live = self.live.lock().unwrap();
        if let Some(l) = live.get_mut(id) {
            l.asks += 1;
        }
        f()
    }

    /// Runs `f` if nothing has settled what the session's agent last
    /// asked since `asks` was read and no turn is running or queued,
    /// before any turn can start.
    pub fn if_unsettled<T>(&self, id: &str, asks: u64, f: impl FnOnce() -> T) -> Option<T> {
        self.with_existing_live(id, |l| {
            (l.asks == asks && !l.running && l.queue.is_empty()).then(f)
        })
        .flatten()
    }

    /// Whether the session has live state.
    #[cfg(test)]
    pub fn has_live(&self, id: &str) -> bool {
        self.live.lock().unwrap().contains_key(id)
    }

    /// Runs `f` on the session's live state if it has any, e.g. not once
    /// the session is deleted.
    fn with_existing_live<T>(&self, id: &str, f: impl FnOnce(&mut Live) -> T) -> Option<T> {
        self.live.lock().unwrap().get_mut(id).map(f)
    }

    /// Lets `interrupt` stop the current turn with `stopper`. An
    /// interrupt that came before the turn's process existed stops it now.
    pub fn set_stopper(&self, id: &str, stopper: Stopper) {
        let interrupted = self.with_live(id, |l| {
            l.stopper = Some(stopper.clone());
            l.interrupted
        });
        if interrupted {
            stopper.stop();
        }
    }

    /// Lets the user's prompts go into the current turn as hints, which
    /// the receiver gets, until `close_hints`.
    pub fn open_hints(&self, id: &str) -> mpsc::UnboundedReceiver<Hint> {
        let (tx, rx) = mpsc::unbounded_channel();
        self.with_live(id, |l| l.hints = Some(tx));
        rx
    }

    /// Whether the user stopped the current turn.
    pub fn interrupted(&self, id: &str) -> bool {
        self.with_live(id, |l| l.interrupted)
    }

    /// The secret the session's MCP endpoint expects.
    pub fn secret(&self, id: &str) -> String {
        self.with_live(id, |l| l.secret.clone())
    }

    pub fn subscribe(&self, id: &str) -> broadcast::Receiver<AgentEvent> {
        self.with_live(id, |l| l.events.subscribe())
    }

    /// The backends sessions can pick, with their models: each backend
    /// whose executable is there, its models empty and `error` saying
    /// why when they can't be listed.
    pub async fn backends(&self) -> Vec<AgentBackendInfo> {
        let listed =
            futures::future::join_all(AgentBackend::ALL.map(|b| self.backend(b).models())).await;
        AgentBackend::ALL
            .into_iter()
            .zip(listed)
            .filter_map(|(backend, listed)| match listed {
                Ok(models) => Some(backend.info(models)),
                Err(e) if e.is::<NotInstalled>() => None,
                Err(e) => {
                    let mut info = backend.info(Vec::new());
                    info.error = Some(format!("{e:#}"));
                    Some(info)
                }
            })
            .collect()
    }

    /// Whether sessions can pick `backend`, as `backends` has it.
    pub async fn offered(&self, backend: AgentBackend) -> bool {
        match self.backend(backend).models().await {
            Err(e) => !e.is::<NotInstalled>(),
            Ok(_) => true,
        }
    }

    /// Runs `job` on `backend` and returns its answer, in the shape of its
    /// schema. A backend that isn't offered doesn't run it.
    pub async fn structured(&self, backend: AgentBackend, job: &JobSpec<'_>) -> Result<Value> {
        if !self.offered(backend).await {
            return Err(NotOffered(backend).into());
        }
        // It goes away with the job, however that ends.
        let dir = private_dir()
            .with_context(|| format!("can't create a directory for the {}", job.kind.name()))?;
        let cwd = job.clone.unwrap_or(dir.path());
        self.backend(backend).structured(job, cwd).await
    }

    /// Whether `backend` lets prompts ask for `model`: its default, or
    /// one it lists. While it can't list them, there's no telling, so any
    /// that can't pass for a flag goes and the backend itself rejects one
    /// it doesn't have.
    ///
    /// Only `backend` is asked, and a backend that can't list its models
    /// still takes prompts that keep its default.
    pub async fn offers(&self, backend: AgentBackend, model: Option<&str>) -> bool {
        let Some(m) = model else { return true };
        match self.backend(backend).models().await {
            Ok(models) if !models.is_empty() => models.iter().any(|i| i.value == m),
            _ => !m.is_empty() && !m.starts_with('-'),
        }
    }
}

/// Stores an event (unless it's ephemeral) and sends it to open pages. The
/// live lock is held throughout so that pages see events in `seq` order.
pub fn emit(state: &State, id: &str, kind: AgentEventKind) -> Result<()> {
    let mut live = state.agents.live.lock().unwrap();
    let live = live.entry(id.to_owned()).or_insert_with(Live::new);
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let seq = if kind.is_ephemeral() {
        None
    } else {
        Some(state.db.append_agent_event(id, &kind, at)?)
    };
    let _ = live.events.send(AgentEvent {
        seq,
        at: Some(at),
        kind,
    });
    Ok(())
}

/// Stores how full the context window is and sends it to open pages.
fn record_usage(state: &State, id: &str, tokens: Option<u64>, window: Option<u64>) -> Result<()> {
    state.db.set_agent_usage(id, tokens, window)?;
    emit(state, id, AgentEventKind::Usage { tokens, window })
}

pub fn set_status(state: &State, id: &str, status: AgentStatus) {
    if let Err(e) = state.db.set_agent_status(id, status) {
        tracing::warn!("agent {id}: {e:#}");
    }
    state.agents.unstaged.queue(id);
    state.send(ServerEvent::AgentsChanged);
}

/// Creates the session's worktree, or a plain directory for a general
/// session, and starts working on its first prompt.
pub async fn create(state: &Arc<State>, req: NewAgent) -> Result<AgentSession> {
    create_session(state, req, SessionKind::Interactive, None, None).await
}

/// Creates a session as `create` does, of `kind`, titled `title` or
/// else after its first prompt, and handed off from the session
/// `handed_off_from` if given. Only interactive sessions get a summary
/// of their prompt.
pub async fn create_session(
    state: &Arc<State>,
    req: NewAgent,
    kind: SessionKind,
    title: Option<String>,
    handed_off_from: Option<&str>,
) -> Result<AgentSession> {
    if req.terminal_only {
        if kind != SessionKind::Interactive {
            bail!("only interactive sessions can start terminal-only");
        }
        if !req.prompt.trim().is_empty() || !req.images.is_empty() || !req.attachments.is_empty() {
            bail!("a terminal-only session starts without a prompt");
        }
    } else if req.prompt.trim().is_empty() {
        bail!("the prompt is empty");
    }
    let id = uuid();
    let worktree = state.agents.worktrees.join(&req.repo).join(&id);
    // Checked now so these still fail on the form; the fetch and worktree
    // add happen when the first turn runs, under `Creating`.
    check_start(state, &req.repo, req.pr)?;
    let (branch, status) = if req.repo == GENERAL {
        (String::new(), AgentStatus::Idle)
    } else {
        (session_branch(&id), AgentStatus::Creating)
    };

    let session = AgentSession {
        id: id.clone(),
        backend: req.backend,
        repo: req.repo,
        pr: req.pr,
        title: title.unwrap_or_else(|| {
            if req.terminal_only {
                TERMINAL_TITLE.to_owned()
            } else {
                self::title(&req.prompt)
            }
        }),
        summary: None,
        branch,
        worktree: worktree.to_string_lossy().into_owned(),
        base_sha: String::new(),
        status,
        created_at: now(),
        cost: 0.0,
        cost_unit: req.backend.cost_unit(),
        context_tokens: None,
        context_window: None,
        model: None,
        landed: None,
        prs: None,
        unstaged: 0,
        kind,
        draft: req.draft.clone(),
        handed_off_from: handed_off_from.map(str::to_owned),
        terminal_only: req.terminal_only,
        needs_input: false,
    };
    let starting = state.agents.starting.lock().await;
    // A second start with the same draft returns the first one's session.
    if let Some(d) = &req.draft
        && let Some(session) = state.db.agent_by_draft(d)?
    {
        return Ok(session);
    }
    // Claimed before the session shows up: the page drops a started
    // draft's uploads once it sees the draft's session.
    let attachments = crate::attachments::claim(
        &state.agents.uploads,
        &state.agents.attachments,
        &id,
        &req.attachments,
    )
    .await?;
    if let Err(e) = state.db.create_agent(&session) {
        crate::attachments::unclaim(
            &state.agents.uploads,
            &state.agents.attachments,
            &id,
            &attachments,
        )
        .await;
        // Should an insert the lock didn't keep out have claimed the
        // draft, its session is the one.
        if let Some(d) = &req.draft
            && unique_violation(&e)
        {
            return state.db.agent_by_draft(d)?.ok_or(e);
        }
        return Err(e);
    }
    drop(starting);
    if session.pr.is_some() {
        if let Err(e) = associate_on_start(state, &session) {
            tracing::warn!("agent {id}: can't associate it with its PR: {e:#}");
        }
        // The next poll fills in the title right away.
        state.poke.notify_one();
    }
    state.send(ServerEvent::AgentsChanged);
    if req.terminal_only {
        emit(state, &id, AgentEventKind::TerminalOnly)?;
        let start = state.agents.with_live(&id, |l| {
            l.queue.push_back(Queued {
                prompt: String::new(),
                images: Vec::new(),
                attachments: Vec::new(),
                mode: req.permission_mode,
                model: req.model,
                prepare: true,
                from_user: false,
            });
            !std::mem::replace(&mut l.running, true)
        });
        if start {
            tokio::spawn(run(state.clone(), id));
        }
        return Ok(session);
    }
    let images = save_images(state, &id, &req.images).await?;
    if kind == SessionKind::Interactive {
        let pr = session.pr.map(|number| PrKey {
            repo: session.repo.clone(),
            number,
        });
        crate::summary::start(state, &id, session.backend, &req.prompt, pr.as_ref());
    }
    send_with_files(
        state,
        &id,
        req.prompt,
        images,
        attachments,
        req.permission_mode,
        req.model,
        true,
    );
    Ok(session)
}

/// Fails unless a session can start in `repo`, from `pr` if given: a
/// configured repository, or `GENERAL` without a PR.
pub fn check_start(state: &State, repo: &str, pr: Option<u64>) -> Result<()> {
    if repo == GENERAL {
        if pr.is_some() {
            bail!("a general session can't start from a PR");
        }
        return Ok(());
    }
    if !state.repos.contains_key(repo) {
        bail!("{repo} is not a configured repository");
    }
    pr_head(state, repo, pr)?;
    Ok(())
}

/// Associates a session that starts from a PR with that PR and, when the
/// open PRs stacked on it make a single chain, with all of these. Where
/// they fork, or one has no synced head yet, which a sync is started for,
/// it's the PR alone, and the start note tells the agent about
/// `manage_prs`.
fn associate_on_start(state: &Arc<State>, session: &AgentSession) -> Result<()> {
    let Some(number) = session.pr else {
        return Ok(());
    };
    let key = |number| PrKey {
        repo: session.repo.clone(),
        number,
    };
    let Some(pr) = state.db.pr(&key(number))? else {
        return Ok(());
    };
    let mut prs = vec![synced_pr(&pr)?];
    sync_stack(state, &pr)?;
    if let Some(Above::Linear(above)) = pr.stack.as_ref().map(|s| chain_above(s, number)) {
        let mut chain = Vec::new();
        for n in above {
            match state.db.pr(&key(n))?.map(|detail| synced_pr(&detail)) {
                Some(Ok(pr)) => chain.push(pr),
                None | Some(Err(_)) => {
                    state.sync_once(key(n));
                    chain.clear();
                    break;
                }
            }
        }
        prs.append(&mut chain);
    }
    state.db.associate_prs(&session.id, &session.repo, 0, &prs)
}

/// The commit a session's worktree begins from: for one that starts from
/// a PR, the head of the top PR it's associated with, else `pr_head`.
fn start_head(state: &State, session: &AgentSession) -> Result<Option<String>> {
    if session.pr.is_some()
        && let Some(top) = state.db.associated_prs(&session.id)?.pop()
        && let Some(head) = top.seen
    {
        return Ok(Some(head));
    }
    pr_head(state, &session.repo, session.pr)
}

/// The commit a session starting on `pr` begins from: the head of its
/// newest version with commits. `None` for a session starting on the
/// trunk.
fn pr_head(state: &State, repo: &str, pr: Option<u64>) -> Result<Option<String>> {
    let Some(number) = pr else { return Ok(None) };
    let key = PrKey {
        repo: repo.to_owned(),
        number,
    };
    let pr = state
        .db
        .pr(&key)?
        .ok_or_else(|| anyhow!("{repo}#{number} hasn't synced yet"))?;
    let head = pr
        .versions
        .iter()
        .rev()
        .find(|v| !v.missing)
        .ok_or_else(|| anyhow!("{repo}#{number} has no commits"))?;
    Ok(Some(head.sha.clone()))
}

/// Whether `e` is SQLite's UNIQUE constraint, e.g. a second session
/// insert claiming the same draft.
fn unique_violation(e: &anyhow::Error) -> bool {
    e.downcast_ref::<rusqlite::Error>().is_some_and(|e| {
        matches!(
            e,
            rusqlite::Error::SqliteFailure(f, _)
                if f.code == rusqlite::ErrorCode::ConstraintViolation
        )
    })
}

/// Creates `session`'s worktree and branch and records the commit they
/// start from, for a session whose worktree wasn't built when its row
/// was inserted. An earlier attempt that failed or died may have left
/// the worktree or the branch behind, so they go first.
async fn ensure_worktree(state: &Arc<State>, session: &AgentSession) -> Result<()> {
    let cloned = state
        .repos
        .get(&session.repo)
        .ok_or_else(|| anyhow!("{} is not a configured repository", session.repo))?
        .clone();
    let base = start_head(state, session)?;
    let _guard = cloned.git_lock.lock().await;
    // A delete that won the race for the lock shouldn't leave the
    // worktree and branch behind.
    if state.db.agent(&session.id)?.is_none() {
        bail!("the session is gone");
    }
    let repo = cloned.repo.clone();
    let worktree = PathBuf::from(&session.worktree);
    let branch = session.branch.clone();
    let pr = session.pr;
    let base = tokio::task::spawn_blocking(move || -> Result<String> {
        repo.worktree_remove(&worktree, &branch)?;
        let base = match base {
            Some(sha) => {
                if !repo.fetch_commits(std::slice::from_ref(&sha)).is_empty() {
                    bail!("can't fetch {sha}");
                }
                sha
            }
            None => repo.fetch_default_branch(TRUNK_REF)?,
        };
        if let Some(parent) = worktree.parent() {
            std::fs::create_dir_all(parent)?;
        }
        repo.worktree_add(&worktree, &branch, &base)?;
        if let Some(number) = pr {
            // `@{u}` in the worktree is the PR's target branch, so
            // `git merge-base @{u} HEAD` names the PR's base.
            repo.set_upstream(&branch, &format!("{REF_PREFIX}/{number}/target"))?;
        }
        Ok(base)
    })
    .await??;
    state.db.set_agent_base(&session.id, &base)?;
    state.send(ServerEvent::AgentsChanged);
    Ok(())
}

/// Queues a prompt; it runs once the turns before it are done, with
/// `model` or else the backend's default.
pub fn send(
    state: &Arc<State>,
    id: &str,
    prompt: String,
    mode: PermissionMode,
    model: Option<String>,
) {
    enqueue(
        state,
        id,
        Queued {
            prompt,
            images: Vec::new(),
            attachments: Vec::new(),
            mode,
            model,
            prepare: false,
            from_user: false,
        },
    );
}

/// Sends `prompt` like `send`, but only to a session with no turn running
/// or queued. Returns whether it sent it; a deleted session gets nothing.
pub fn send_if_idle(
    state: &Arc<State>,
    id: &str,
    prompt: String,
    mode: PermissionMode,
    model: Option<String>,
) -> bool {
    let start = state.agents.with_existing_live(id, |l| {
        if l.running || !l.queue.is_empty() || l.writing_handoff {
            return false;
        }
        l.queue.push_back(Queued {
            prompt,
            images: Vec::new(),
            attachments: Vec::new(),
            mode,
            model,
            prepare: false,
            from_user: false,
        });
        l.running = true;
        true
    }) == Some(true);
    if start {
        tokio::spawn(run(state.clone(), id.to_owned()));
    }
    start
}

/// Whether the session has a turn running or queued. A deleted session
/// has none.
pub fn is_busy(state: &State, id: &str) -> bool {
    state
        .agents
        .with_existing_live(id, |l| {
            l.running || !l.queue.is_empty() || l.writing_handoff
        })
        .unwrap_or(false)
}

/// Sends a prompt the user wrote, with the images `save_images` saved
/// for it and the files `attachments::claim` claimed for it. Unless
/// `queue` is set or it starts with a command, it goes into the running
/// turn as a hint, if the turn takes hints. Otherwise it's queued, and while a handoff is being
/// written, it waits for the handoff.
#[allow(clippy::too_many_arguments)]
pub fn send_with_files(
    state: &Arc<State>,
    id: &str,
    prompt: String,
    images: Vec<String>,
    attachments: Vec<Attachment>,
    mode: PermissionMode,
    model: Option<String>,
    queue: bool,
) {
    let hint = Hint {
        prompt,
        images,
        attachments,
        mode,
        model,
    };
    // A command runs only as a prompt of its own: in a hint, the agent
    // would take it for text.
    let hint = if queue || leading_command(&hint.prompt).is_some() {
        hint
    } else {
        // The turn's backend takes it from here, or the hint is back.
        let refused = state.agents.with_live(id, |l| match &l.hints {
            Some(tx) if !l.interrupted => tx.send(hint).err().map(|e| e.0),
            _ => Some(hint),
        });
        let Some(hint) = refused else {
            return;
        };
        hint
    };
    let Hint {
        prompt,
        images,
        attachments,
        mode,
        model,
    } = hint;
    enqueue(
        state,
        id,
        Queued {
            prompt,
            images,
            attachments,
            mode,
            model,
            prepare: false,
            from_user: true,
        },
    );
}

/// Queues `queued` and starts the session's turns if none run. While a
/// handoff is being written, it waits for the handoff.
fn enqueue(state: &Arc<State>, id: &str, queued: Queued) {
    let start = state.agents.with_live(id, |l| {
        l.queue.push_back(queued);
        if l.running || l.writing_handoff {
            return false;
        }
        l.running = true;
        true
    });
    if start {
        tokio::spawn(run(state.clone(), id.to_owned()));
    }
}

/// Why the agent can't take `images`, if it can't.
pub fn check_images(images: &[PromptImage]) -> Option<String> {
    if images.len() > MAX_IMAGES {
        return Some(format!("a prompt can have at most {MAX_IMAGES} images"));
    }
    for image in images {
        if extension(&image.media_type).is_none() {
            return Some(format!("{} images aren't supported", image.media_type));
        }
        // Base64 takes 4 characters for every 3 bytes.
        if image.data.len() / 4 * 3 > MAX_IMAGE_BYTES {
            return Some(format!(
                "images can be at most {} MB",
                MAX_IMAGE_BYTES / 1024 / 1024
            ));
        }
    }
    None
}

/// The extension images of `media_type` are stored with.
fn extension(media_type: &str) -> Option<&'static str> {
    IMAGE_TYPES
        .iter()
        .find(|(t, _)| *t == media_type)
        .map(|(_, ext)| *ext)
}

/// The media type of the image stored as `name`.
pub(crate) fn media_type(name: &str) -> Option<&'static str> {
    let (_, ext) = name.rsplit_once('.')?;
    IMAGE_TYPES.iter().find(|(_, e)| *e == ext).map(|(t, _)| *t)
}

/// Stores the images sent with one of the session's prompts, which
/// `check_images` took, and returns their names.
pub async fn save_images(state: &State, id: &str, images: &[PromptImage]) -> Result<Vec<String>> {
    if images.is_empty() {
        return Ok(Vec::new());
    }
    let dir = state.agents.images.join(id);
    tokio::fs::create_dir_all(&dir).await?;
    let mut names = Vec::new();
    for image in images {
        let ext = extension(&image.media_type)
            .ok_or_else(|| anyhow!("{} images aren't supported", image.media_type))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&image.data)
            .context("the image isn't valid base64")?;
        let name = format!("{}.{ext}", random_hex(16));
        tokio::fs::write(dir.join(&name), bytes).await?;
        names.push(name);
    }
    Ok(names)
}

/// The file of the session's image `name` and its media type, if `name`
/// could be one of its images.
pub fn image_file(state: &State, id: &str, name: &str) -> Option<(PathBuf, &'static str)> {
    let (stem, _) = name.rsplit_once('.')?;
    if !valid_id(id) || stem.len() != 32 || !stem.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((state.agents.images.join(id).join(name), media_type(name)?))
}

/// Removes the directories in `dir` of sessions that are gone, e.g. the
/// images or attachments of sessions deleted while the server was down.
pub fn remove_orphaned_session_dirs(db: &crate::db::Db, dir: &Path) -> Result<()> {
    let Ok(dirs) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    let owned: std::collections::BTreeSet<String> = db
        .agents_unchecked()?
        .into_iter()
        .map(|(s, _)| s.id)
        .collect();
    for dir in dirs.flatten() {
        let name = dir.file_name().to_string_lossy().into_owned();
        if valid_id(&name) && !owned.contains(&name) {
            remove_tree(&dir.path())?;
        }
    }
    Ok(())
}

/// Takes the session's running turn's hints away from the user, and
/// returns the ones `hints` hasn't got yet to the queue, as prompts of
/// their own, with the mode and model the user sent them with. Those of
/// a turn the user stopped go with the queue.
pub fn close_hints(state: &State, id: &str, hints: &mut mpsc::UnboundedReceiver<Hint>) {
    state.agents.with_live(id, |l| {
        l.hints = None;
        while let Ok(hint) = hints.try_recv() {
            l.requeue(hint);
        }
    });
    hints.close();
}

/// Queues a hint the current turn couldn't take, so that it runs as the
/// next turn instead of being lost.
pub fn requeue_hint(state: &State, id: &str, hint: Hint) {
    state.agents.with_live(id, |l| l.requeue(hint));
}

/// Stops the current turn and drops the queued prompts.
pub fn interrupt(state: &State, id: &str) {
    let (stopper, pending) = state.agents.with_live(id, |l| {
        l.queue.clear();
        l.hints = None;
        l.interrupted = l.running;
        (l.stopper.clone(), std::mem::take(&mut l.pending))
    });
    if let Some(stopper) = stopper {
        stopper.stop();
    }
    for (tool_use, pending) in pending {
        let _ = pending.tx.send(Decision {
            allow: false,
            message: Some("The user interrupted the turn.".into()),
            ..Decision::default()
        });
        let _ = emit(
            state,
            id,
            AgentEventKind::ApprovalResolved {
                id: tool_use,
                allow: false,
                message: None,
                answers: None,
                expired: false,
            },
        );
    }
}

/// Registers a permission request; the receiver gets the user's answer.
/// `options` are the answers the backend offers beyond allow/deny.
pub fn request_approval(
    state: &State,
    id: &str,
    tool_use: &str,
    tool_name: &str,
    input: &Value,
    options: Vec<ApprovalOption>,
) -> Result<oneshot::Receiver<Decision>> {
    let (tx, rx) = oneshot::channel();
    state.agents.with_live(id, |l| {
        l.pending.insert(
            tool_use.to_owned(),
            PendingRequest {
                tx,
                options: options.clone(),
            },
        );
    });
    let requested = emit(
        state,
        id,
        AgentEventKind::ApprovalRequested {
            id: tool_use.to_owned(),
            tool_name: tool_name.to_owned(),
            input: input.to_string(),
            options,
        },
    );
    // A request the page never heard of can't be answered.
    if let Err(e) = requested {
        state.agents.with_live(id, |l| l.pending.remove(tool_use));
        return Err(e);
    }
    set_status(state, id, AgentStatus::AwaitingApproval);
    Ok(rx)
}

/// The answer with id `option` that the waiting permission request
/// `tool_use` offers, if it offers one.
pub fn offered_option(
    state: &State,
    id: &str,
    tool_use: &str,
    option: &str,
) -> Option<ApprovalOption> {
    state.agents.with_live(id, |l| {
        l.pending
            .get(tool_use)?
            .options
            .iter()
            .find(|o| o.id == option)
            .cloned()
    })
}

/// Queues `prompt` next, before the ones already waiting, with the
/// running turn's model, and its mode unless `mode` says otherwise.
pub fn queue_next(state: &State, id: &str, prompt: String, mode: Option<PermissionMode>) {
    state.agents.with_live(id, |l| {
        // An interrupted turn doesn't send the denial's feedback again.
        if l.interrupted {
            return;
        }
        let (turn_mode, model) = l
            .turn
            .clone()
            .unwrap_or_else(|| (PermissionMode::plan(), None));
        l.queue.push_front(Queued {
            prompt,
            images: Vec::new(),
            attachments: Vec::new(),
            mode: mode.clone().unwrap_or(turn_mode),
            model,
            prepare: false,
            from_user: false,
        });
    });
}

/// Forgets a permission request when its waiter stops waiting. One
/// nobody answered expires, so its card stops offering answers, unless
/// it's a plan.
struct PendingGuard<'a> {
    state: &'a State,
    id: &'a str,
    tool_use: &'a str,
    tool_name: &'a str,
}

/// Whether an unanswered request of `tool_name` expires once nobody waits
/// for it. A plan stays open: answering it starts a new turn.
fn expires(tool_name: &str) -> bool {
    tool_name != "ExitPlanMode"
}

/// The status of a session whose turn is going on with no permission
/// request left: still waiting on a background task after an answer,
/// e.g. when the task is a subagent that asked, or else working.
fn working(state: &State, id: &str) -> AgentStatus {
    if state.agents.with_live(id, |l| l.background) {
        AgentStatus::Background
    } else {
        AgentStatus::Running
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        // `approve` and `interrupt` take the request out before they
        // answer it, so finding it here means nobody did.
        let (unanswered, still_pending) = self.state.agents.with_live(self.id, |l| {
            let unanswered = l.pending.remove(self.tool_use).is_some();
            (unanswered, !l.pending.is_empty())
        });
        if !unanswered || !expires(self.tool_name) {
            return;
        }
        expire_approval(self.state, self.id, self.tool_use);
        // The turn may have ended already; only a session still waiting
        // on this request goes back to running.
        let waiting = matches!(
            self.state.db.agent(self.id),
            Ok(Some(s)) if s.status == AgentStatus::AwaitingApproval
        );
        if waiting && !still_pending {
            set_status(self.state, self.id, working(self.state, self.id));
        }
    }
}

/// Tells the page that nobody can answer the request `tool_use` anymore.
fn expire_approval(state: &State, id: &str, tool_use: &str) {
    let expired = emit(
        state,
        id,
        AgentEventKind::ApprovalResolved {
            id: tool_use.to_owned(),
            allow: false,
            message: None,
            answers: None,
            expired: true,
        },
    );
    if let Err(e) = expired {
        tracing::warn!("agent {id}: {e:#}");
    }
}

/// Expires the permission requests the transcripts still show as
/// waiting, which nobody can answer after a restart. Plans stay open.
pub fn expire_orphaned_approvals(state: &State) -> Result<()> {
    let mut open: Vec<(String, String)> = Vec::new();
    for (session, kind) in state.db.approval_events()? {
        match kind {
            AgentEventKind::ApprovalRequested { id, tool_name, .. } if expires(&tool_name) => {
                open.push((session, id))
            }
            AgentEventKind::ApprovalResolved { id, .. } => {
                // Ids could repeat before they were random, so a
                // resolution closes the latest request with its id.
                if let Some(i) = open.iter().rposition(|(s, o)| *s == session && *o == id) {
                    open.remove(i);
                }
            }
            _ => {}
        }
    }
    for (session, tool_use) in open {
        expire_approval(state, &session, &tool_use);
    }
    Ok(())
}

/// Drops the hints the transcripts still show as on their way to the
/// agent: the turns they were sent into ended with the server.
pub fn drop_orphaned_hints(state: &State) -> Result<()> {
    let mut open: Vec<(String, String)> = Vec::new();
    for (session, kind) in state.db.hint_events()? {
        match kind {
            AgentEventKind::Hint { id, .. } => open.push((session, id)),
            AgentEventKind::HintDelivered { id } | AgentEventKind::HintDropped { id } => {
                open.retain(|(s, o)| !(*s == session && *o == id));
            }
            _ => {}
        }
    }
    for (session, hint) in open {
        if let Err(e) = emit(state, &session, AgentEventKind::HintDropped { id: hint }) {
            tracing::warn!("agent {session}: {e:#}");
        }
    }
    Ok(())
}

/// Asks the user about the tool use `tool_use`, as `request_approval`
/// does, and waits for the answer; `None` when the request couldn't be
/// made or the server shuts down first. However the wait ends, including
/// when it's dropped with the turn or the connection that waits, the
/// request is forgotten, so it no longer counts as pending.
pub async fn await_approval(
    state: &State,
    id: &str,
    tool_use: &str,
    tool_name: &str,
    input: &Value,
    options: Vec<ApprovalOption>,
) -> Option<Decision> {
    await_approval_of(state, id, tool_use, tool_name, input, &[], options).await
}

/// `await_approval`, for a request that gives `also` as other accounts
/// of the command `input` runs, as some agents' requests do. An
/// unattended review lets the command through only if each of them
/// posts its review too.
pub async fn await_approval_of(
    state: &State,
    id: &str,
    tool_use: &str,
    tool_name: &str,
    input: &Value,
    also: &[String],
    options: Vec<ApprovalOption>,
) -> Option<Decision> {
    if matches!(state.db.agent(id), Ok(Some(s)) if s.kind == SessionKind::AutoReview) {
        use crate::auto_review::{POST_ALLOWED, POST_INLINE, posts_review, posts_review_from_file};
        let (allow, message) =
            if own_review_command(state, id, tool_name, input, also, posts_review) {
                (true, POST_ALLOWED)
            } else if own_review_command(state, id, tool_name, input, also, posts_review_from_file)
            {
                (false, POST_INLINE)
            } else {
                (false, UNATTENDED_DENIAL)
            };
        return Some(answer_unasked(
            state, id, tool_use, tool_name, input, allow, message,
        ));
    }
    let rx = match request_approval(state, id, tool_use, tool_name, input, options) {
        Ok(rx) => rx,
        Err(e) => {
            tracing::warn!("agent {id}: {e:#}");
            return None;
        }
    };
    let _guard = PendingGuard {
        state,
        id,
        tool_use,
        tool_name,
    };
    tokio::select! {
        d = rx => d.ok(),
        _ = state.shutdown.cancelled() => None,
    }
}

/// What an unattended session is told when it asks for a tool.
pub const UNATTENDED_DENIAL: &str = "This is an unattended review that nobody can answer or \
     approve tools for. Go on without this tool.";

/// Whether the unattended review `id` asks to run a command that
/// `check` passes for its pull request, by every account of the command.
fn own_review_command(
    state: &State,
    id: &str,
    tool_name: &str,
    input: &Value,
    also: &[String],
    check: fn(&str, &PrKey) -> bool,
) -> bool {
    let Ok(Some(review)) = state.db.auto_review_of(id) else {
        return false;
    };
    let Some(command) = input["command"].as_str() else {
        return false;
    };
    tool_name == "Bash"
        && std::iter::once(command)
            .chain(also.iter().map(String::as_str))
            .all(|c| check(c, &review.key))
}

/// Answers a request without asking the user, showing the request and
/// `allow` with `message` in the transcript as if the user had answered.
pub fn answer_unasked(
    state: &State,
    id: &str,
    tool_use: &str,
    tool_name: &str,
    input: &Value,
    allow: bool,
    message: &str,
) -> Decision {
    for kind in [
        AgentEventKind::ApprovalRequested {
            id: tool_use.to_owned(),
            tool_name: tool_name.to_owned(),
            input: input.to_string(),
            options: Vec::new(),
        },
        AgentEventKind::ApprovalResolved {
            id: tool_use.to_owned(),
            allow,
            message: Some(message.to_owned()),
            answers: None,
            expired: false,
        },
    ] {
        if let Err(e) = emit(state, id, kind) {
            tracing::warn!("agent {id}: {e:#}");
        }
    }
    Decision {
        allow,
        message: Some(message.to_owned()),
        ..Decision::default()
    }
}

/// Passes the user's answer on to the waiting permission request. Returns
/// false when no such request is waiting.
pub fn approve(state: &State, id: &str, tool_use: &str, decision: Decision) -> Result<bool> {
    let (tx, still_pending) = state.agents.with_live(id, |l| {
        let tx = l.pending.remove(tool_use).map(|p| p.tx);
        (tx, !l.pending.is_empty())
    });
    let Some(tx) = tx else {
        return Ok(false);
    };
    let allow = decision.allow;
    let message = if allow {
        None
    } else {
        decision.message.clone()
    };
    let answers = if allow {
        decision.answers.clone()
    } else {
        None
    };
    if tx.send(decision).is_err() {
        return Ok(false);
    }
    emit(
        state,
        id,
        AgentEventKind::ApprovalResolved {
            id: tool_use.to_owned(),
            allow,
            message,
            answers,
            expired: false,
        },
    )?;
    if !still_pending {
        set_status(state, id, working(state, id));
    }
    Ok(true)
}

/// Has the session count as busy while it's being deleted.
struct Deleting {
    deleting: Arc<std::sync::Mutex<HashMap<String, Deletions>>>,
    id: String,
}

/// What's under way to delete a session.
struct Deletions {
    /// The session's title, since its row goes before the rest is done.
    title: String,
    guards: usize,
}

impl Deleting {
    fn new(state: &State, session: &AgentSession) -> Deleting {
        let deleting = state.agents.deleting.clone();
        deleting
            .lock()
            .unwrap()
            .entry(session.id.clone())
            .or_insert_with(|| Deletions {
                title: session.summary.as_ref().unwrap_or(&session.title).clone(),
                guards: 0,
            })
            .guards += 1;
        Deleting {
            deleting,
            id: session.id.clone(),
        }
    }
}

impl Drop for Deleting {
    fn drop(&mut self) {
        let mut deleting = self.deleting.lock().unwrap();
        if let Some(d) = deleting.get_mut(&self.id) {
            d.guards -= 1;
            if d.guards == 0 {
                deleting.remove(&self.id);
            }
        }
    }
}

/// Stops the session and removes it along with its worktree and branch, or
/// a general session's directory. Returns false when there is no such
/// session. A session whose backend this build doesn't know goes too, but
/// isn't scanned.
pub async fn delete(state: &Arc<State>, id: &str) -> Result<bool> {
    let Some((session, known)) = state.db.agent_unchecked(id)? else {
        return Ok(false);
    };
    // Without its clone the worktree and branch would stay behind with
    // nothing left to find them by.
    let general = session.repo == GENERAL;
    let cloned = state.repos.get(&session.repo).cloned();
    if !general && cloned.is_none() && Path::new(&session.worktree).exists() {
        bail!(
            "{repo} isn't configured; restart the server with --repo for {repo} to delete this session",
            repo = session.repo
        );
    }
    // Before the interrupt, so that the session is busy throughout. It ends
    // once the scan counts.
    let _deleting = Deleting::new(state, &session);
    // The transcript goes with the session; the scan reads it after.
    let events = state.db.agent_events(id)?;
    let scanned = session.clone();
    // Before the interrupt, which would end the review on its own.
    let reviewing = session.kind == SessionKind::AutoReview;
    if reviewing {
        state.db.cancel_auto_review(id, now())?;
    }
    interrupt(state, id);
    // The worktree's processes that have a terminal are left alone below,
    // but these shells go with the session.
    state.agents.terminals.close_all(id).await;
    // Whatever claude started can outlive it, e.g. Bazel's server, which
    // would hold on to its memory for hours.
    if state.agents.slices {
        let _ = tokio::process::Command::new("systemctl")
            .args(["--user", "stop", "--quiet"])
            .arg(slice(id))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    // The server's own git runs under this lock, e.g. a worktree add,
    // and stopping its processes halfway leaves its ref locks behind.
    let guard = match &cloned {
        Some(c) => Some(c.git_lock.lock().await),
        None => None,
    };
    let worktree = PathBuf::from(&session.worktree);
    let worktree = worktree.canonicalize().unwrap_or(worktree);
    let stopped = {
        let worktree = worktree.clone();
        tokio::task::spawn_blocking(move || stop_processes_in(&worktree)).await?
    };
    if let Some(cloned) = &cloned {
        let _guard = guard;
        let repo = cloned.repo.clone();
        let worktree = PathBuf::from(&session.worktree);
        tokio::task::spawn_blocking(move || repo.worktree_remove(&worktree, &session.branch))
            .await??;
    } else if general {
        let dir = PathBuf::from(&session.worktree);
        match tokio::task::spawn_blocking(move || remove_tree(&dir)).await? {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(anyhow!(e).context(format!("can't remove {}", session.worktree)));
            }
            _ => {}
        }
    }
    // Bazel keeps each workspace's build in an output base outside the
    // worktree, and workspaces can be anywhere in it. The stopped servers
    // name their output bases, which matters when they aren't in the
    // default place. Removing several GB takes a while, so it goes on in
    // a thread, which unlike spawn_blocking doesn't hold up shutting down.
    let mut roots = bazel_output_user_roots();
    roots.extend(
        stopped
            .iter()
            .filter_map(|b| b.parent().map(Path::to_owned)),
    );
    let removing = Deleting::new(state, &scanned);
    std::thread::spawn(move || {
        let _removing = removing;
        remove_output_bases(output_bases(&roots, |workspace| {
            workspace.starts_with(&worktree)
        }))
    });
    for (what, dir) in [
        ("images", &state.agents.images),
        ("attachments", &state.agents.attachments),
    ] {
        match tokio::fs::remove_dir_all(dir.join(id)).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!("can't remove the {what} of agent {id}: {e}");
            }
            _ => {}
        }
    }
    if reviewing {
        // The review's page shows the session as it is now, with its
        // latest cost; a turn that was interrupted above may not have
        // recorded that it ended.
        let mut saved = match state.db.agent_unchecked(id)? {
            Some((s, _)) => s,
            None => scanned.clone(),
        };
        if matches!(
            saved.status,
            AgentStatus::Creating | AgentStatus::Running | AgentStatus::AwaitingApproval
        ) {
            saved.status = AgentStatus::Interrupted;
        }
        saved.unstaged = 0;
        state.db.auto_review_session_deleted(&saved)?;
    }
    state.db.delete_agent(id)?;
    state.agents.live.lock().unwrap().remove(id);
    state.agents.terminals.forget(id);
    state.agents.unstaged.forget(id);
    state.send(ServerEvent::AgentsChanged);
    if reviewing {
        state.send(ServerEvent::AutoReviewsChanged);
        // If it was running, its slot is free for a queued review.
        crate::auto_review::kick(state);
    }
    // A review only reads its worktree, so it leaves nothing behind.
    if known && !reviewing {
        crate::cleanup::scan(state, scanned, events);
    }
    Ok(true)
}

/// Runs the queued prompts one turn at a time until the queue is empty,
/// then goes on with a wrap-up that waited for them.
async fn run(state: Arc<State>, id: String) {
    let mut last = AgentStatus::Idle;
    let mut last_turn = None;
    // Whether the user wrote the last turn's prompt.
    let mut from_user = false;
    loop {
        // Only a wrap-up that waited for this task is the task's to go on
        // with; one that comes once it stops running is wrap_up's.
        let (prompt, waiting, asks, landed) = state.agents.with_live(&id, |l| {
            let prompt = l.queue.pop_front();
            l.running = prompt.is_some();
            l.interrupted = false;
            l.background = false;
            l.turn = prompt.as_ref().map(|q| (q.mode.clone(), q.model.clone()));
            let landed = l.landed;
            if prompt.is_some() {
                // Whatever the agent asked before, the new turn answers
                // or replaces. Under the lock, so that a check of the
                // turn before can't mark the session after this.
                l.asks += 1;
                l.landed = false;
                crate::needs_input::set(&state, &id, false);
            }
            (prompt, l.wrap_up.is_some(), l.asks, landed)
        });
        let Some(queued) = prompt else {
            if !waiting {
                crate::auto_review::session_done(&state, &id, last, last_turn.clone());
                // A wrap-up's own turn that landed the work only reports
                // that.
                if last == AgentStatus::Idle && last_turn.is_some() && (from_user || !landed) {
                    crate::needs_input::start(&state, &id, asks);
                }
                return;
            }
            if last == AgentStatus::Idle {
                continue_wrap_up(&state, &id).await;
            } else if state.agents.with_live(&id, |l| l.wrap_up.take()).is_some() {
                let agent = match state.db.agent(&id) {
                    Ok(Some(s)) => s.backend.agent_name(),
                    _ => AgentBackend::default().agent_name(),
                };
                wrap_up_failed(&state, &id, format!("{agent}'s turn didn't finish"));
            }
            return;
        };
        last_turn = Some((queued.mode.clone(), queued.model.clone()));
        from_user = queued.from_user;
        let status = match turn(&state, &id, queued).await {
            Ok(status) => status,
            Err(e) => {
                tracing::warn!("agent {id}: {e:#}");
                let _ = emit(&state, &id, AgentEventKind::Error(format!("{e:#}")));
                AgentStatus::Failed
            }
        };
        let interrupted = state.agents.with_live(&id, |l| {
            l.stopper = None;
            l.hints = None;
            l.turn = None;
            l.background = false;
            l.interrupted
        });
        // Shutting down stops the turn, which may then look as if it
        // failed.
        let stopped = status != AgentStatus::Idle && state.shutdown.is_cancelled();
        let status = if interrupted || stopped {
            AgentStatus::Interrupted
        } else {
            status
        };
        // A deleted session has no row to update.
        if state.db.agent(&id).ok().flatten().is_some() {
            set_status(&state, &id, status);
        }
        last = status;
        // The queued prompts are lost, rather than started as the server
        // goes.
        if state.shutdown.is_cancelled() {
            state.agents.with_live(&id, |l| {
                l.queue.clear();
                l.running = false;
            });
            return;
        }
    }
}

/// Starts landing the session's work, after the turns already queued.
/// Returns false when the session is busy with another wrap-up.
pub async fn wrap_up(state: &Arc<State>, id: &str, req: WrapUp) -> bool {
    let start = state.agents.with_live(id, |l| {
        if l.wrap_up.is_some() {
            return None;
        }
        l.wrap_up = Some(Pending {
            target: req.target,
            mode: req.permission_mode,
            model: req.model,
            asked: false,
        });
        // A running task goes on with the wrap-up once its turns are done.
        Some(!l.running)
    });
    match start {
        None => false,
        Some(start) => {
            if start {
                continue_wrap_up(state, id).await;
            }
            true
        }
    }
}

/// Tries to land the work of the session's wrap-up, if one is in
/// progress. When the worktree isn't ready, Claude is asked to fix it once
/// and the wrap-up goes on after that turn.
async fn continue_wrap_up(state: &Arc<State>, id: &str) {
    let Some(pending) = state.agents.with_live(id, |l| l.wrap_up.clone()) else {
        return;
    };
    // A landing tool call lands the same work; it wins.
    if state.agents.with_live(id, |l| l.landing) {
        state.agents.with_live(id, |l| l.wrap_up = None);
        wrap_up_failed(
            state,
            id,
            "the agent is landing this session's work already; wrap up again once it's done".into(),
        );
        return;
    }
    let name_branches = pending.target == WrapUpTarget::PullRequest;
    let request = PrsRequest::default();
    let outcome = match land(state, id, pending.target, request, name_branches).await {
        Ok(Step::Landed { landed, notes }) => {
            for note in &notes {
                tracing::info!("agent {id}: {note}");
            }
            record_landed(state, id, &landed).map(|()| landed)
        }
        Ok(Step::Ask { prompt, .. }) if !pending.asked => {
            state.agents.with_live(id, |l| {
                if let Some(w) = &mut l.wrap_up {
                    w.asked = true;
                }
            });
            send(state, id, prompt, pending.mode, pending.model);
            return;
        }
        // The agent names the new pull requests' branches itself: its
        // update_prs call lands them, so the wrap-up is done here.
        Ok(Step::NameBranches { prompt }) => {
            state.agents.with_live(id, |l| l.wrap_up = None);
            send(state, id, prompt, pending.mode, pending.model);
            return;
        }
        Ok(Step::Ask { reason, .. }) => Err(anyhow!("{reason}")),
        Ok(Step::Push(_)) => Err(pushed_unopened()),
        Err(e) => Err(e),
    };
    state.agents.with_live(id, |l| l.wrap_up = None);
    match outcome {
        Ok(landed) => {
            let _ = emit(state, id, AgentEventKind::Landed(landed));
        }
        Err(e) => {
            tracing::warn!("agent {id}: wrapping up: {e:#}");
            wrap_up_failed(state, id, format!("{e:#}"));
        }
    }
}

/// Reports that the session's wrap-up failed for `reason`. That's the
/// user's to act on, so the session needs input until a turn or the user
/// settles it, unless a turn has taken over already.
fn wrap_up_failed(state: &State, id: &str, reason: String) {
    let _ = emit(state, id, AgentEventKind::WrapUpFailed(reason));
    let marked = state
        .agents
        .with_existing_live(id, |l| {
            (!l.running && l.queue.is_empty()).then(|| crate::needs_input::set(state, id, true))
        })
        .flatten();
    if marked == Some(true) {
        state.send(ServerEvent::AgentsChanged);
    }
}

/// Why a landing that pushed its commits but opened none of its PRs
/// failed.
fn pushed_unopened() -> anyhow::Error {
    anyhow!("the PR wasn't opened")
}

/// `s` with its first letter capitalized.
fn capitalized(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// What the agent is told when the worktree isn't ready to land: why, and
/// what to do before calling `tool` again, as `prompt`'s instruction
/// without the "Wrap up: " it carries for the backend.
fn ask_again(reason: &str, prompt: &str, tool: &str) -> anyhow::Error {
    let instruction = prompt.strip_prefix("Wrap up: ").unwrap_or(prompt);
    anyhow!(
        "{}\n\n{} Then call `{tool}` again.",
        capitalized(reason),
        capitalized(instruction)
    )
}

/// Marks the session as landing until it's dropped, see `begin_landing`.
pub struct Landing {
    state: Arc<State>,
    id: String,
}

impl Drop for Landing {
    fn drop(&mut self) {
        if let Some(l) = self.state.agents.live.lock().unwrap().get_mut(&self.id) {
            l.landing = false;
        }
    }
}

/// The mode and model the session's running turn goes with; `None`
/// between turns.
pub fn turn_settings(state: &State, id: &str) -> Option<(PermissionMode, Option<String>)> {
    state.agents.with_live(id, |l| l.turn.clone())
}

/// Makes the running turn go on in `mode`, which its agent switched to
/// on its own or the user approved its plan in; between turns there's
/// nothing to change.
pub fn set_turn_mode(state: &State, id: &str, mode: &PermissionMode) {
    state.agents.with_live(id, |l| {
        if let Some((turn_mode, _)) = &mut l.turn {
            *turn_mode = mode.clone();
        }
    });
}

/// The sessions a restart of the server would interrupt: those running a
/// turn, also one that waits for the user's approval, with prompts queued,
/// landing their work, having a handoff written, doing an automatic review
/// that isn't finished, being deleted, also after they're gone while their
/// Bazel output bases are removed, or scanned for what they left behind,
/// or with a command running in a terminal.
pub fn busy_sessions(state: &State) -> Vec<BusySession> {
    let terminals = state.agents.terminals.busy();
    let mut ids: std::collections::BTreeSet<String> = {
        let live = state.agents.live.lock().unwrap();
        live.iter()
            .filter(|(_, l)| {
                l.running
                    || !l.queue.is_empty()
                    || l.wrap_up.is_some()
                    || l.landing
                    || l.writing_handoff
                    || l.finishing_review
            })
            .map(|(id, _)| id.clone())
            .collect()
    };
    ids.extend(terminals.keys().cloned());
    // The deletions first: one ends when its scan has started.
    let deleting: HashMap<String, String> = {
        let deleting = state.agents.deleting.lock().unwrap();
        let titles = deleting.iter().map(|(id, d)| (id.clone(), d.title.clone()));
        titles.collect()
    };
    ids.extend(deleting.keys().cloned());
    let scanning = crate::cleanup::scanning(state);
    ids.extend(scanning.keys().cloned());
    let mut starting = Vec::new();
    match state.db.auto_reviews() {
        Ok(reviews) => {
            for r in reviews {
                if r.state != AutoReviewState::Running {
                    continue;
                }
                match r.session {
                    Some(id) => {
                        ids.insert(id);
                    }
                    None => starting.push(BusySession {
                        id: String::new(),
                        title: format!("Review #{}: {}", r.key.number, r.title),
                        terminals: 0,
                    }),
                }
            }
        }
        Err(e) => tracing::warn!("can't list the auto-reviews: {e:#}"),
    }
    ids.into_iter()
        .map(|id| {
            let title = match state.db.agent(&id) {
                Ok(Some(s)) => s.summary.unwrap_or(s.title),
                _ => match scanning.get(&id) {
                    Some(title) => format!("Cleanup scan: {title}"),
                    None => match deleting.get(&id) {
                        Some(title) => format!("Deleting: {title}"),
                        None => String::new(),
                    },
                },
            };
            let terminals = terminals.get(&id).copied().unwrap_or(0);
            BusySession {
                id,
                title,
                terminals,
            }
        })
        .chain(starting)
        .collect()
}

/// Has the session count as busy while its automatic review is finished.
pub fn set_finishing_review(state: &State, id: &str, finishing: bool) {
    state
        .agents
        .with_existing_live(id, |l| l.finishing_review = finishing);
}

/// Has the session count as busy until the guard is dropped.
#[cfg(test)]
pub(crate) fn busy_for_test(state: &Arc<State>, id: &str) -> impl Drop + use<> {
    struct Busy(Arc<State>, String);
    impl Drop for Busy {
        fn drop(&mut self) {
            self.0.agents.with_live(&self.1, |l| l.running = false);
        }
    }
    state.agents.with_live(id, |l| l.running = true);
    Busy(state.clone(), id.to_owned())
}

/// Marks the session as having a handoff written for the user. False,
/// without marking it, while a turn runs or is queued or a handoff is
/// being written already.
pub fn begin_handoff(state: &State, id: &str) -> bool {
    state.agents.with_live(id, |l| {
        if l.running || !l.queue.is_empty() || l.writing_handoff {
            return false;
        }
        l.writing_handoff = true;
        true
    })
}

/// Takes back `begin_handoff`'s mark and starts the prompts queued
/// meanwhile. A deleted session is left alone.
pub fn end_handoff(state: &Arc<State>, id: &str) {
    let start = state.agents.with_existing_live(id, |l| {
        l.writing_handoff = false;
        if l.running || l.queue.is_empty() {
            return false;
        }
        l.running = true;
        true
    });
    if start == Some(true) {
        tokio::spawn(run(state.clone(), id.to_owned()));
    }
}

/// Claims the answer to the session's handoff `proposal`; false when
/// it's claimed already.
pub fn claim_handoff(state: &State, id: &str, proposal: &str) -> bool {
    state
        .agents
        .with_live(id, |l| l.answered_handoffs.insert(proposal.to_owned()))
}

/// Gives `claim_handoff`'s claim back, for an answer that failed.
pub fn release_handoff(state: &State, id: &str, proposal: &str) {
    state.agents.with_live(id, |l| {
        l.answered_handoffs.remove(proposal);
    });
}

/// Makes `turn_settings` say `turn`, as a running turn would.
#[cfg(test)]
pub fn set_turn_settings(state: &State, id: &str, turn: (PermissionMode, Option<String>)) {
    state.agents.with_live(id, |l| l.turn = Some(turn));
}

/// Marks the session's work as landing and returns the guard clearing the
/// mark when it's dropped. It fails while the user wraps the session up
/// or another landing call is in progress.
pub fn begin_landing(state: &Arc<State>, id: &str) -> Result<Landing> {
    state.agents.with_live(id, |l| {
        if l.wrap_up.is_some() {
            bail!(
                "the user is wrapping up this session from Grenadine already; wait for that to \
                 finish"
            );
        }
        if l.landing {
            bail!(
                "another update_prs or land_on_checkout call is landing this session's work \
                 already; wait for it to finish"
            );
        }
        l.landing = true;
        Ok(Landing {
            state: state.clone(),
            id: id.to_owned(),
        })
    })
}

/// Lands the session's work on `target` right away, for the session's own
/// `update_prs` and `land_on_checkout` MCP tools. Unlike `wrap_up`, which
/// runs once the turns in front of it are done, this runs inside the turn
/// that calls it, so it must not wait for one. Its caller holds a
/// `Landing` from `begin_landing`. Its errors are the tool's result, told
/// to the agent.
pub async fn land_now(
    state: &Arc<State>,
    id: &str,
    target: WrapUpTarget,
    request: PrsRequest,
    _landing: &Landing,
) -> Result<(Landed, Vec<String>)> {
    let session = state
        .db
        .agent(id)?
        .ok_or_else(|| anyhow!("the session is gone"))?;
    if session.kind == SessionKind::AutoReview {
        bail!("an unattended review's work is never landed");
    }
    let tool = match target {
        WrapUpTarget::PullRequest => "update_prs",
        WrapUpTarget::Checkout => "land_on_checkout",
    };
    match land(state, id, target, request, false).await? {
        Step::Landed { landed, notes } => {
            record_landed(state, id, &landed)?;
            if !landed_nothing(&landed) {
                emit(state, id, AgentEventKind::Landed(landed.clone()))?;
            }
            Ok((landed, notes))
        }
        Step::Ask { reason, prompt } => Err(ask_again(&reason, &prompt, tool)),
        Step::NameBranches { .. } | Step::Push(_) => Err(pushed_unopened()),
    }
}

/// What `update_prs` was called with.
#[derive(Clone, Debug, Default)]
pub struct PrsRequest {
    /// Maps the session's commits to its pull requests.
    pub prs: Option<Vec<PrSpec>>,
    /// The PRs to close, also ones the session didn't open.
    pub close: Vec<u64>,
    /// The tool use to ask the user about; `None` when it was the user
    /// who asked for the push.
    pub tool_use: Option<String>,
}

/// Whether a landing left no work anywhere: a call of `update_prs` that
/// only closed or left PRs.
fn landed_nothing(landed: &Landed) -> bool {
    *landed == Landed::from_prs(Vec::new())
}

/// Records where the session's work went. Its PRs are associated with it
/// already, by `land_on_prs`.
fn record_landed(state: &Arc<State>, id: &str, landed: &Landed) -> Result<()> {
    // The session keeps what it landed before a call that landed nothing.
    if !landed_nothing(landed) {
        state.db.set_agent_landed(id, landed)?;
    }
    // With the work landed, what the agent asked before is settled.
    state.agents.with_existing_live(id, |l| l.landed = true);
    crate::needs_input::clear(state, id);
    // Wrapping up again lands only what came after.
    match landed {
        Landed::Checkout { sha } => state.db.set_agent_base(id, sha)?,
        Landed::PullRequest { .. } | Landed::Stack { .. } => {
            if let Some(session) = state.db.agent(id)? {
                for pr in landed.prs() {
                    // The PR is new or was just pushed to, and the poll
                    // may take a while to reach it, or may leave it alone
                    // since no inbox shows it; its page shows it now.
                    state.resync(PrKey {
                        repo: session.repo.clone(),
                        number: pr.number,
                    });
                }
                // The next poll fills in the titles right away.
                state.poke.notify_one();
            }
        }
    }
    state.send(ServerEvent::AgentsChanged);
    Ok(())
}

/// One try at landing the session's work on `target`. With
/// `name_branches`, a plan that opens pull requests asks the agent to
/// name their branches first.
async fn land(
    state: &Arc<State>,
    id: &str,
    target: WrapUpTarget,
    request: PrsRequest,
    name_branches: bool,
) -> Result<Step> {
    let session = state
        .db
        .agent(id)?
        .ok_or_else(|| anyhow!("the session is gone"))?;
    if session.repo == GENERAL {
        bail!("a general session isn't in a repository, so it has nothing to land");
    }
    let cloned = state
        .repos
        .get(&session.repo)
        .ok_or_else(|| anyhow!("{} is not a configured repository", session.repo))?
        .clone();
    match target {
        WrapUpTarget::Checkout => {
            let _guard = cloned.git_lock.lock().await;
            let repo = cloned.repo.clone();
            tokio::task::spawn_blocking(move || land_on_checkout(&repo, &session)).await?
        }
        WrapUpTarget::PullRequest => {
            land_on_prs(state, &session, &cloned, request, name_branches).await
        }
    }
}

/// Fills in the head last seen of the session's PRs where it isn't
/// recorded, for a session from before it was: the PR's newest version
/// that the worktree ever had, which is the one the session last pushed
/// or, if it pushed nothing, started from. It's stored right away, so
/// that what the agent fetches from here on doesn't count.
async fn fill_in_seen(
    state: &State,
    session: &AgentSession,
    repo: &Repo,
    prs: &mut [AssociatedPr],
) -> Result<()> {
    let mut wanted = Vec::new();
    for (i, pr) in prs.iter().enumerate() {
        if pr.seen.is_none() {
            let versions = state.db.versions(&PrKey {
                repo: session.repo.clone(),
                number: pr.number,
            })?;
            let shas: Vec<String> = versions.into_iter().rev().map(|v| v.sha).collect();
            wanted.push((i, shas));
        }
    }
    if wanted.iter().all(|(_, shas)| shas.is_empty()) {
        return Ok(());
    }
    let repo = repo.clone();
    let worktree = PathBuf::from(&session.worktree);
    let found: Vec<(usize, String)> = tokio::task::spawn_blocking(move || {
        wanted
            .into_iter()
            .filter_map(|(i, shas)| {
                let sha = shas
                    .into_iter()
                    .find(|sha| repo.has_commit(sha) && repo.worktree_had(&worktree, sha))?;
                Some((i, sha))
            })
            .collect()
    })
    .await?;
    for (i, sha) in found {
        prs[i].seen = Some(sha);
    }
    state.db.associate_prs(&session.id, &session.repo, 0, prs)
}

/// Where the session's PRs stand on GitHub, by number. Empty when GitHub
/// can't be asked: the PRs then count as open and stacked as they were,
/// the safest guess; a step that needs GitHub fails later.
async fn statuses(
    state: &State,
    session: &AgentSession,
    prs: &[AssociatedPr],
) -> BTreeMap<u64, PrStatus> {
    if prs.is_empty() {
        return BTreeMap::new();
    }
    let keys: Vec<PrKey> = prs
        .iter()
        .map(|pr| PrKey {
            repo: session.repo.clone(),
            number: pr.number,
        })
        .collect();
    match state.github.pr_statuses(&keys).await {
        Ok(found) => found.into_iter().map(|(k, s)| (k.number, s)).collect(),
        Err(e) => {
            tracing::warn!(
                "agent {}: can't fetch the session's PRs' states: {e:#}",
                session.id
            );
            BTreeMap::new()
        }
    }
}

/// What a call of `update_prs` does with each of the session's PRs, from
/// where these stand on GitHub.
#[derive(Clone, Debug, Default)]
struct Sorted {
    /// The PRs that stay the session's, bottom first.
    kept: Vec<AssociatedPr>,
    /// The ones to close.
    closing: Vec<AssociatedPr>,
    /// The ones the session leaves as they are.
    left: Vec<AssociatedPr>,
    merged: Vec<AssociatedPr>,
    /// The branch that each merged one went into on GitHub, by its own.
    went: BTreeMap<String, String>,
    /// The ones someone closed.
    closed: Vec<AssociatedPr>,
    /// The branch the stack goes into; `None` for the default branch.
    base: Option<String>,
}

/// Where `base` is once each branch in `through` is taken for the one it
/// went into.
fn follow(through: &BTreeMap<String, String>, base: &str) -> String {
    let mut base = base;
    // Bounded, should the bases go round in a circle.
    for _ in 0..through.len() {
        match through.get(base) {
            Some(next) => base = next,
            None => break,
        }
    }
    base.to_owned()
}

/// Sorts the session's `prs` for a call that names `specs` and `close`,
/// and checks that those it keeps are one chain.
fn sort_prs(
    state: &State,
    session: &AgentSession,
    prs: Vec<AssociatedPr>,
    statuses: &BTreeMap<u64, PrStatus>,
    specs: Option<&[PrSpec]>,
    close: &[u64],
) -> Result<Sorted> {
    let mut out = Sorted::default();
    let mut open = Vec::new();
    for pr in &prs {
        match statuses.get(&pr.number).map(|s| s.state.as_str()) {
            Some("MERGED") => out.merged.push(pr.clone()),
            Some("CLOSED") => out.closed.push(pr.clone()),
            _ => open.push(pr.clone()),
        }
    }
    let named: Option<Vec<u64>> = specs.map(|s| s.iter().filter_map(|s| s.pr).collect());
    for n in named.iter().flatten().chain(close) {
        if out.merged.iter().any(|pr| pr.number == *n) {
            bail!("#{n} merged already, so it can't be changed; leave it out");
        }
        if out.closed.iter().any(|pr| pr.number == *n) {
            bail!("#{n} was closed, so it can't be changed; leave it out");
        }
        if !open.iter().any(|pr| pr.number == *n) {
            bail!("{}", not_associated(*n));
        }
    }
    if let Some(n) = close
        .iter()
        .find(|n| named.iter().flatten().any(|m| m == *n))
    {
        bail!("#{n} is in both `prs` and `close`; name it in one of them");
    }

    // Each open PR's base as GitHub has it. The PR one of the session's
    // merged ones carried is stacked on what that one was stacked on.
    let mut through: BTreeMap<String, String> = BTreeMap::new();
    for pr in &out.merged {
        if let Some(status) = statuses.get(&pr.number) {
            through.insert(pr.branch.clone(), status.base_ref.clone());
        }
    }
    out.went = through.clone();
    let mut raw_bases: BTreeMap<u64, String> = BTreeMap::new();
    for (i, pr) in open.iter().enumerate() {
        let base = match (statuses.get(&pr.number), i) {
            (Some(status), _) => Some(status.base_ref.clone()),
            (None, 0) => state
                .db
                .pr(&PrKey {
                    repo: session.repo.clone(),
                    number: pr.number,
                })?
                .map(|d| d.base_ref),
            (None, _) => Some(open[i - 1].branch.clone()),
        };
        if let Some(base) = base {
            raw_bases.insert(pr.number, base);
        }
    }
    let based = |through: &BTreeMap<String, String>, prs: &[AssociatedPr]| -> Vec<Based> {
        prs.iter()
            .map(|pr| Based {
                number: pr.number,
                branch: pr.branch.clone(),
                base: raw_bases
                    .get(&pr.number)
                    .map(|b| follow(through, b))
                    .unwrap_or_default(),
            })
            .collect()
    };
    let current = runs(&based(&through, &open));
    let order: Vec<u64> = current.iter().flatten().copied().collect();
    open.sort_by_key(|pr| order.iter().position(|n| *n == pr.number));

    for pr in open {
        let keep = match &named {
            Some(named) => named.contains(&pr.number),
            None => true,
        };
        if close.contains(&pr.number) {
            out.closing.push(pr);
        } else if keep {
            out.kept.push(pr);
        } else if pr.opened {
            out.closing.push(pr);
        } else {
            out.left.push(pr);
        }
    }

    // What's stacked on a PR that gets closed moves down to its base.
    for pr in &out.closing {
        if let Some(base) = raw_bases.get(&pr.number) {
            through.insert(pr.branch.clone(), base.clone());
        }
    }
    let kept = runs(&based(&through, &out.kept));
    if kept.len() > 1 {
        if current.len() > 1 {
            bail!(
                "{}",
                broken_chain(&prs, &out, &based(&out.went, &out.kept), &current)
            );
        }
        bail!(
            "leaving out {} would split this session's pull requests: {} would no longer be \
             stacked on one another. A pull request this session didn't open stays open when \
             it's left out of `prs`, so also leave out the ones below it or above it, or name it \
             in `close` to close it",
            list(&numbers(&out.left)),
            kept.iter()
                .map(|run| list(run))
                .collect::<Vec<_>>()
                .join(" and ")
        );
    }
    let resolved = |pr: &AssociatedPr| {
        raw_bases
            .get(&pr.number)
            .map(|base| follow(&through, base))
            .filter(|base| !base.is_empty())
    };
    out.base = match (kept.first(), out.left.last()) {
        (Some(run), _) => out
            .kept
            .iter()
            .find(|pr| pr.number == run[0])
            .and_then(resolved),
        // Only new PRs: they go on top of the ones left alone.
        (None, Some(top)) => Some(top.branch.clone()),
        // Where the top one of those that are gone went, past the others.
        (None, None) => {
            let base = |pr: &AssociatedPr| {
                let status = statuses.get(&pr.number).map(|s| &s.base_ref);
                raw_bases.get(&pr.number).or(status).cloned()
            };
            for pr in &out.closed {
                through.extend(base(pr).map(|base| (pr.branch.clone(), base)));
            }
            prs.iter()
                .rev()
                .find_map(base)
                .map(|base| follow(&through, &base))
        }
    };
    Ok(out)
}

/// Starts syncing the PRs stacked with `pr` that never were. `update_prs`
/// tells other PRs' commits from the session's by their synced versions.
fn sync_stack(state: &Arc<State>, pr: &PrDetail) -> Result<()> {
    for other in pr.stack.iter().flat_map(|stack| &stack.prs) {
        let key = PrKey {
            repo: pr.summary.key.repo.clone(),
            number: other.number,
        };
        if state.db.pr(&key)?.is_none() {
            state.sync_once(key);
        }
    }
    Ok(())
}

/// The heads that PRs other than the session's have and had, with their
/// numbers, for a call that leaves `left`. A head that's also one of the
/// session's PRs' isn't among them.
fn others_heads(
    state: &State,
    session: &AgentSession,
    known: &[AssociatedPr],
    left: &[AssociatedPr],
) -> Result<BTreeMap<String, u64>> {
    let own: BTreeSet<u64> = state
        .db
        .agent_pr_list(&session.id)?
        .into_iter()
        .filter(|pr| pr.key.repo == session.repo)
        .map(|pr| pr.key.number)
        .filter(|n| !numbers(left).contains(n))
        .collect();
    let mut others = BTreeMap::new();
    let mut ours: BTreeSet<String> = known
        .iter()
        .filter(|pr| own.contains(&pr.number))
        .filter_map(|pr| pr.seen.clone())
        .collect();
    for (number, sha) in state.db.pr_heads(&session.repo)? {
        if own.contains(&number) {
            ours.insert(sha);
        } else {
            others.insert(sha, number);
        }
    }
    others.retain(|sha, _| !ours.contains(sha));
    Ok(others)
}

fn numbers(prs: &[AssociatedPr]) -> Vec<u64> {
    prs.iter().map(|pr| pr.number).collect()
}

/// Why the session's PRs `current`ly aren't one chain anymore, and what
/// the agent can do about it. `prs` is all of them in the order the
/// session had them, `kept` the ones it wants to keep.
fn broken_chain(
    prs: &[AssociatedPr],
    sorted: &Sorted,
    kept: &[Based],
    current: &[Vec<u64>],
) -> String {
    let mut changes = Vec::new();
    for pr in kept {
        let Some(at) = prs.iter().position(|p| p.number == pr.number) else {
            continue;
        };
        if let Some(closed) = sorted.closed.iter().find(|c| c.branch == pr.base) {
            changes.push(format!(
                "#{}, which #{} is stacked on, was closed",
                closed.number, pr.number
            ));
        } else if let Some(below) = prs[..at]
            .iter()
            .rev()
            .find(|p| !sorted.merged.iter().any(|m| m.number == p.number))
            && below.branch != pr.base
        {
            changes.push(format!(
                "#{} now merges into `{}`, so it's no longer stacked on #{}",
                pr.number, pr.base, below.number
            ));
        }
    }
    let mut text = format!(
        "Nothing was pushed: this session's open pull requests aren't one chain anymore, each \
         stacked on the one before it, because of a change made outside this session. {}. They \
         are now {}. Leave out of `prs` the ones on one side of the break, or hand them off to \
         another session with the handoff tool.",
        match changes.is_empty() {
            true => "Their base branches changed".to_owned(),
            false => changes.join("; "),
        },
        current
            .iter()
            .map(|run| {
                run.iter()
                    .map(|n| format!("#{n}"))
                    .collect::<Vec<_>>()
                    .join(" <- ")
            })
            .collect::<Vec<_>>()
            .join(" and "),
    );
    let open = [&sorted.kept[..], &sorted.closing, &sorted.left].concat();
    let (opened, joined): (Vec<_>, Vec<_>) = open.into_iter().partition(|pr| pr.opened);
    if !joined.is_empty() {
        text += &format!(" {} stay open when left out.", list(&numbers(&joined)));
    }
    if !opened.is_empty() {
        text += &format!(
            " This session opened {}, so leaving one of these out closes it and deletes its \
             branch: ask the user before you do that.",
            list(&numbers(&opened))
        );
    }
    text
}

/// Pushes the session's commits to its pull requests' branches, opens the
/// new ones, and closes and leaves the ones the call says to.
async fn land_on_prs(
    state: &Arc<State>,
    session: &AgentSession,
    cloned: &Arc<ClonedRepo>,
    request: PrsRequest,
    name_branches: bool,
) -> Result<Step> {
    let id = &session.id;
    let mut prs = state.db.associated_prs(id)?;
    fill_in_seen(state, session, &cloned.repo, &mut prs).await?;
    let statuses = self::statuses(state, session, &prs).await;
    let sorted = sort_prs(
        state,
        session,
        prs.clone(),
        &statuses,
        request.prs.as_deref(),
        &request.close,
    )?;
    let closes_all = sorted.kept.is_empty()
        && !request.close.is_empty()
        && request.prs.as_ref().is_none_or(Vec::is_empty);
    let unnamed: Vec<u64> = numbers(&sorted.closing)
        .into_iter()
        .filter(|n| !request.close.contains(n))
        .collect();
    if closes_all && !unnamed.is_empty() {
        bail!(
            "`prs` is empty, so {}, which this session opened, would be closed too; list a pull \
             request in `prs` to keep it, or in `close` to close it",
            list(&unnamed)
        );
    }
    let push = if closes_all {
        PushPlan {
            trunk: sorted.base.clone().unwrap_or_default(),
            planned: Vec::new(),
            rewritten: Vec::new(),
            rebased: None,
        }
    } else {
        let known = state.db.known_prs(id)?;
        let input = PlanInput {
            session: session.clone(),
            heads: statuses
                .iter()
                .map(|(number, s)| (*number, s.head_oid.clone()))
                .collect(),
            others: others_heads(state, session, &known, &sorted.left)?,
            known,
            sorted: sorted.clone(),
            specs: request.prs,
            name_branches,
        };
        let _guard = cloned.git_lock.lock().await;
        let repo = cloned.repo.clone();
        match tokio::task::spawn_blocking(move || plan_push(&repo, &input)).await?? {
            Step::Push(plan) => plan,
            step => return Ok(step),
        }
    };
    let PushPlan {
        trunk,
        planned,
        rewritten,
        rebased,
    } = push;
    // Each entry's base: the branch of the one below it, or the trunk.
    let mut below = trunk.clone();
    let bases: Vec<String> = planned
        .iter()
        .map(|p| std::mem::replace(&mut below, p.branch.clone()))
        .collect();
    if let Some(tool_use) = &request.tool_use {
        let changes = Changes {
            planned: &planned,
            bases: &bases,
            rewritten: &rewritten,
            sorted: &sorted,
            statuses: &statuses,
        };
        if let Some(texts) = ask_to_push(state, session, tool_use, &changes).await? {
            // The card may have been open for long.
            let now = self::statuses(state, session, &prs).await;
            // GitHub not answering says nothing about the PRs.
            let unknown: Vec<u64> = numbers(&prs)
                .into_iter()
                .filter(|n| statuses.contains_key(n) != now.contains_key(n))
                .collect();
            if !unknown.is_empty() {
                bail!(
                    "Nothing was pushed: GitHub didn't say where {} stood both before and after \
                     the user was asked, so that may have changed. Call `update_prs` again",
                    list(&unknown)
                );
            }
            let stands = |s: &BTreeMap<u64, PrStatus>| -> Vec<(u64, String, String)> {
                s.iter()
                    .map(|(n, s)| (*n, s.state.clone(), s.base_ref.clone()))
                    .collect()
            };
            if stands(&now) != stands(&statuses) {
                bail!(
                    "Nothing was pushed: a pull request was merged, closed or retargeted while \
                     the user was asked. Call `update_prs` again"
                );
            }
            for p in &planned {
                let Some(pr) = &p.pr else { continue };
                let Some(before) = texts.get(&pr.number) else {
                    continue;
                };
                let now = pr_texts_on_github(state, session, pr.number).await?;
                let edited = (p.title.is_some(), p.description.is_some());
                if let Some(what) = changed_text(before, &now, edited) {
                    bail!(
                        "Nothing was pushed: the {what} of #{} changed while the user was asked. \
                         Read it again and call `update_prs` with the change made to it",
                        pr.number
                    );
                }
            }
        }
    }
    // Only a push moves the heads the session last saw.
    if !planned.is_empty() {
        let _guard = cloned.git_lock.lock().await;
        let repo = cloned.repo.clone();
        let to_push = planned.clone();
        let before = tokio::task::spawn_blocking(move || push_planned(&repo, &to_push)).await??;
        for (i, p) in planned.iter().enumerate() {
            let Some(pr) = &p.pr else { continue };
            let pr = AssociatedPr {
                pushed: pr.pushed || before.get(&p.branch) != Some(&p.sha),
                seen: Some(p.sha.clone()),
                ..pr.clone()
            };
            state.db.associate_prs(id, &session.repo, i, &[pr])?;
        }
    }
    // The push updated the PRs already open; each entry without one gets
    // a PR into the branch of the one below it.
    let mut prs: Vec<LandedPr> = Vec::new();
    let mut notes = Vec::new();
    let mut opened = 0;
    for (i, (p, base)) in planned.iter().zip(&bases).enumerate() {
        let (title, body) = match &p.pr {
            Some(_) => (None, None),
            None => {
                let (title, body) = pr_text(&p.message);
                (Some(title), Some(body))
            }
        };
        let title = p.title.as_ref().map(|t| t.trim().to_owned()).or(title);
        let body = match &p.description {
            Some(d) => {
                let body = wrap_description(d);
                let of = format!(" of the description for {}", short(&p.sha));
                notes.extend(overlong_hint(&of, &body));
                Some(body)
            }
            None => body,
        };
        match &p.pr {
            Some(pr) => {
                prs.push(LandedPr {
                    number: pr.number,
                    url: pr.url.clone(),
                    branch: pr.branch.clone(),
                });
                if title.is_none() && body.is_none() {
                    continue;
                }
                let key = PrKey {
                    repo: session.repo.clone(),
                    number: pr.number,
                };
                // The commits are pushed, so the rest goes on.
                if let Err(e) = state
                    .github
                    .update_pr_text(&key, title.as_deref(), body.as_deref())
                    .await
                {
                    notes.push(format!(
                        "Couldn't change #{}'s title or description: {e:#}",
                        pr.number
                    ));
                }
            }
            None => {
                let created = state
                    .github
                    .create_pr(
                        &session.repo,
                        &p.branch,
                        base,
                        &title.unwrap_or_default(),
                        &body.unwrap_or_default(),
                    )
                    .await;
                match created {
                    Ok((number, url)) => {
                        opened += 1;
                        let pr = AssociatedPr {
                            number,
                            url: url.clone(),
                            branch: p.branch.clone(),
                            opened: true,
                            pushed: true,
                            seen: Some(p.sha.clone()),
                        };
                        state.db.associate_prs(id, &session.repo, i, &[pr])?;
                        prs.push(LandedPr {
                            number,
                            url,
                            branch: p.branch.clone(),
                        });
                    }
                    Err(e) => {
                        // The next wrap-up goes on from the PRs opened so
                        // far.
                        if opened > 0 {
                            let numbers: Vec<u64> = prs.iter().map(|pr| pr.number).collect();
                            record_landed(state, id, &Landed::from_prs(prs))?;
                            return Err(e.context(format!("opened only {}", list(&numbers))));
                        }
                        return Err(e);
                    }
                }
            }
        }
    }
    // Without knowing where a kept PR stands it isn't retargeted, but one
    // on a branch that's about to go has to be.
    let unknown: Vec<AssociatedPr> = planned
        .iter()
        .filter_map(|p| p.pr.clone())
        .filter(|pr| !sorted.closing.is_empty() && !statuses.contains_key(&pr.number))
        .collect();
    let mut statuses = statuses;
    for (number, status) in self::statuses(state, session, &unknown).await {
        if sorted.closing.iter().any(|pr| pr.branch == status.base_ref) {
            statuses.insert(number, status);
        }
    }
    // The kept PRs whose base moves, which GitHub may refuse inside a
    // stack.
    let retargeted: Vec<u64> = planned
        .iter()
        .zip(&bases)
        .filter_map(|(p, base)| {
            let number = p.pr.as_ref()?.number;
            let status = statuses.get(&number)?;
            (status.base_ref != *base).then_some(number)
        })
        .collect();
    // The GitHub stack the PRs make, kept in sync where the repository
    // has stacked PRs. Stack work never fails the landing: the PRs are
    // fine either way.
    let mut stack_op = gh_stack_plan(
        state,
        session,
        &sorted,
        &trunk,
        &prs,
        &retargeted,
        &mut notes,
    )
    .await;
    if let StackOp::Rebuild { stack, .. } = &stack_op {
        // GitHub may refuse to change a stacked PR's base or to close
        // it, so it comes apart before either happens.
        if let Err(e) = state.github.unstack(&session.repo, *stack).await {
            notes.push(format!("Couldn't unstack the GitHub stack: {e:#}"));
            stack_op = StackOp::Keep;
        }
    }
    let closing = &sorted.closing;
    if let Err(e) = retarget_and_close(
        state, session, &planned, &bases, &statuses, closing, &prs, &mut notes,
    )
    .await
    {
        // The PRs are open already, so they count as landed.
        record_landed(state, id, &Landed::from_prs(prs))?;
        return Err(e);
    }
    state.db.retire_prs(id, &session.repo, &numbers(closing))?;
    // Someone else's branch isn't the session's to delete.
    let branches = unused_branches(state, session, &sorted, &mut notes).await;
    if !branches.is_empty() {
        let _guard = cloned.git_lock.lock().await;
        let repo = cloned.repo.clone();
        let tips: Vec<String> = planned.iter().map(|p| p.sha.clone()).collect();
        let result =
            tokio::task::spawn_blocking(move || delete_branches(&repo, &branches, &tips)).await?;
        match result {
            Ok(kept) => notes.extend(kept),
            // The PRs are done with either way.
            Err(e) => notes.push(format!(
                "Couldn't delete the closed pull requests' branches, so they stay: {e:#}"
            )),
        }
    }
    gh_stack_sync(state, session, &stack_op, closing, &prs, &mut notes).await;
    if !sorted.left.is_empty() {
        let left = numbers(&sorted.left);
        state.db.dissociate_prs(id, &session.repo, &left)?;
        notes.push(format!(
            "Left {} open as it is; this session is no longer associated with it. To open another \
             pull request on top of it later, join it again with manage_prs first.",
            list(&left)
        ));
    }
    // What merged or was closed is done with, once the session's base moved
    // past it. A call that only closes PRs leaves that to the next push,
    // which has the agent follow the merge.
    if !closes_all {
        let done = [&sorted.merged[..], &sorted.closed].concat();
        state.db.retire_prs(id, &session.repo, &numbers(&done))?;
    }
    // The closed PRs' pages show them closed now; the kept ones are
    // synced as they're recorded.
    for pr in closing {
        state.resync(PrKey {
            repo: session.repo.clone(),
            number: pr.number,
        });
    }
    // The merged PRs' commits are landed; the next wrap-up continues
    // from the trunk's tip.
    if let Some(tip) = rebased {
        state.db.set_agent_base(id, &tip)?;
    }
    Ok(Step::Landed {
        landed: Landed::from_prs(prs),
        notes,
    })
}

/// The PRs of `sorted.closing` whose branches may go: the ones the session
/// opened, unless another open PR is stacked on the branch, since GitHub
/// closes a PR whose base branch goes away. GitHub is asked, as the last
/// sync may not know such a PR yet. The ones kept get a note.
async fn unused_branches(
    state: &State,
    session: &AgentSession,
    sorted: &Sorted,
    notes: &mut Vec<String>,
) -> Vec<AssociatedPr> {
    let opened: Vec<AssociatedPr> = sorted
        .closing
        .iter()
        .filter(|pr| pr.opened)
        .cloned()
        .collect();
    let branches: Vec<String> = opened.iter().map(|pr| pr.branch.clone()).collect();
    let stacked = match state
        .github
        .prs_by_ref(&session.repo, RefField::Base, &branches)
        .await
    {
        Ok(stacked) => stacked,
        Err(e) => {
            notes.push(format!(
                "Kept the branches of {}, since GitHub couldn't be asked what is stacked on them: \
                 {e:#}",
                list(&numbers(&opened))
            ));
            return Vec::new();
        }
    };
    // The kept PRs have moved off by now, so one that's still there needs
    // the branch as much as someone else's.
    let closing = numbers(&sorted.closing);
    let mut unused = Vec::new();
    for (pr, stacked) in opened.into_iter().zip(stacked) {
        let others: Vec<u64> = stacked
            .iter()
            .filter(|other| other.pr.state == "OPEN" && !closing.contains(&other.pr.number))
            .map(|other| other.pr.number)
            .collect();
        if others.is_empty() {
            unused.push(pr);
        } else {
            notes.push(format!(
                "Kept #{}'s branch `{}`, which {} is stacked on.",
                pr.number,
                pr.branch,
                list(&others)
            ));
        }
    }
    unused
}

/// Deletes the branches of the closed `prs` on GitHub. One that someone
/// else pushed to since the session last saw it stays, unless one of the
/// pushed `tips` contains its commits. Returns a note for each that stays.
fn delete_branches(repo: &Repo, prs: &[AssociatedPr], tips: &[String]) -> Result<Vec<String>> {
    let branches: Vec<String> = prs.iter().map(|pr| pr.branch.clone()).collect();
    let remote = repo.remote_heads(&branches)?;
    let mut notes = Vec::new();
    let mut unused = Vec::new();
    for pr in prs {
        let Some(head) = remote.get(&pr.branch) else {
            continue;
        };
        if pr.seen.as_ref() == Some(head) || tips.iter().any(|tip| repo.is_ancestor(head, tip)) {
            unused.push((pr.branch.clone(), head.clone()));
        } else {
            notes.push(format!(
                "Kept #{}'s branch `{}`: it's at {head}, which this session hasn't seen, so \
                 someone else pushed to it.",
                pr.number, pr.branch
            ));
        }
    }
    repo.delete_branches(&unused)?;
    Ok(notes)
}

/// What a push would do, for the user to allow.
struct Changes<'a> {
    planned: &'a [Planned],
    /// Each planned PR's base branch.
    bases: &'a [String],
    /// The PRs whose commits it replaces.
    rewritten: &'a [u64],
    sorted: &'a Sorted,
    statuses: &'a BTreeMap<u64, PrStatus>,
}

impl Changes<'_> {
    /// The open PRs whose commits, text or base branch change.
    fn changed(&self) -> Vec<&AssociatedPr> {
        self.planned
            .iter()
            .zip(self.bases)
            .filter_map(|(p, base)| {
                let pr = p.pr.as_ref()?;
                let status = self.statuses.get(&pr.number);
                let same = status.is_some_and(|s| s.head_oid == p.sha && s.base_ref == *base)
                    && p.title.is_none()
                    && p.description.is_none();
                (!same).then_some(pr)
            })
            .collect()
    }

    /// The PRs the session didn't open that this changes, closes, or
    /// opens another PR on.
    fn others(&self) -> Vec<&AssociatedPr> {
        let mut others: Vec<&AssociatedPr> = self
            .changed()
            .into_iter()
            .chain(&self.sorted.closing)
            .collect();
        for (p, base) in self.planned.iter().zip(self.bases) {
            if p.pr.is_none() {
                let sorted = self.sorted;
                others.extend(
                    sorted
                        .kept
                        .iter()
                        .chain(&sorted.left)
                        .filter(|pr| pr.branch == *base),
                );
            }
        }
        others.retain(|pr| !pr.opened);
        others.sort_by_key(|pr| pr.number);
        others.dedup_by_key(|pr| pr.number);
        others
    }

    /// What the approval card shows.
    fn card(&self) -> Value {
        let mut card = serde_json::json!({});
        let changed: Vec<String> = self
            .changed()
            .iter()
            .map(|pr| format!("#{} on {}", pr.number, pr.branch))
            .collect();
        if !changed.is_empty() {
            card["changes"] = changed.into();
        }
        if !self.rewritten.is_empty() {
            card["replaces"] = format!("the commits of {}", list(self.rewritten)).into();
        }
        let opens: Vec<String> = self
            .planned
            .iter()
            .zip(self.bases)
            .filter(|(p, _)| p.pr.is_none())
            .map(|(p, base)| format!("{} into {base}", p.branch))
            .collect();
        if !opens.is_empty() {
            card["opens"] = opens.into();
        }
        let closes: Vec<String> = numbers(&self.sorted.closing)
            .iter()
            .map(|n| format!("#{n}"))
            .collect();
        if !closes.is_empty() {
            card["closes"] = closes.into();
        }
        let texts: Vec<Value> = self
            .planned
            .iter()
            .filter(|p| p.pr.is_some() && (p.title.is_some() || p.description.is_some()))
            .map(|p| {
                let mut text = serde_json::json!({"pr": p.pr.as_ref().map(|pr| pr.number)});
                if let Some(title) = &p.title {
                    text["title"] = title.trim().into();
                }
                if let Some(description) = &p.description {
                    text["description"] = description.lines().collect::<Vec<_>>().into();
                }
                text
            })
            .collect();
        if !texts.is_empty() {
            card["texts"] = texts.into();
        }
        card
    }
}

/// Asks the user about a push that touches PRs the session didn't open,
/// unless the "Approve PR pushes" setting lets it through, and fails when
/// they don't allow it. When a card was shown, returns the titles and
/// descriptions, from before it, of the PRs that get a new one.
async fn ask_to_push(
    state: &Arc<State>,
    session: &AgentSession,
    tool_use: &str,
    changes: &Changes<'_>,
) -> Result<Option<BTreeMap<u64, Value>>> {
    let others = changes.others();
    if others.is_empty() {
        return Ok(None);
    }
    let numbers: Vec<u64> = others.iter().map(|pr| pr.number).collect();
    let card = changes.card();
    let tool = "update_prs";
    if let Some(why) = skips_approval(state, session, &numbers).await {
        answer_unasked(state, &session.id, tool_use, tool, &card, true, why);
        return Ok(None);
    }
    let mut texts = BTreeMap::new();
    for p in changes.planned {
        if let Some(pr) = &p.pr
            && (p.title.is_some() || p.description.is_some())
        {
            let text = pr_texts_on_github(state, session, pr.number).await?;
            texts.insert(pr.number, text);
        }
    }
    match await_approval(state, &session.id, tool_use, tool, &card, Vec::new()).await {
        Some(Decision { allow: true, .. }) => Ok(Some(texts)),
        Some(Decision {
            message: Some(why), ..
        }) => bail!(
            "The user didn't allow the push to {}: {why}",
            list(&numbers)
        ),
        _ => bail!("The user didn't allow the push to {}.", list(&numbers)),
    }
}

/// The PR's `title` and `body` as GitHub has them.
async fn pr_texts_on_github(state: &State, session: &AgentSession, number: u64) -> Result<Value> {
    let key = PrKey {
        repo: session.repo.clone(),
        number,
    };
    state.github.pr_node(&key, "title body").await
}

/// Which text of a PR changed on GitHub from `before` to `now`, of those
/// that `edited`, its title and its description, says an edit replaces.
pub(crate) fn changed_text(
    before: &Value,
    now: &Value,
    edited: (bool, bool),
) -> Option<&'static str> {
    if edited.0 && before["title"] != now["title"] {
        return Some("title");
    }
    (edited.1 && before["body"] != now["body"]).then_some("description")
}

/// Why the global settings let `update_prs` change the PRs `numbers`,
/// which the session didn't open, without asking; `None` when the user is
/// asked. A PR or viewer that isn't known is asked about.
async fn skips_approval(
    state: &State,
    session: &AgentSession,
    numbers: &[u64],
) -> Option<&'static str> {
    let setting = match state.db.global_settings() {
        Ok(s) => s.approve_pr_pushes,
        Err(e) => {
            tracing::warn!("can't read the global settings: {e:#}");
            return None;
        }
    };
    match setting {
        ApprovePrPushes::AlwaysAsk => None,
        ApprovePrPushes::NeverAsk => Some("Allowed by the Approve PR pushes setting."),
        ApprovePrPushes::UnlessMine => {
            let me = match state.viewer_login().await {
                Ok(me) => me,
                Err(e) => {
                    tracing::warn!("can't look up the viewer's login: {e:#}");
                    return None;
                }
            };
            let mine = numbers.iter().all(|&number| {
                let key = PrKey {
                    repo: session.repo.clone(),
                    number,
                };
                matches!(state.db.pr(&key), Ok(Some(pr)) if pr.summary.author == me)
            });
            mine.then_some(match numbers.len() {
                1 => "Allowed by the Approve PR pushes setting: the PR is yours.",
                _ => "Allowed by the Approve PR pushes setting: the PRs are yours.",
            })
        }
    }
}

/// Points the kept PRs at their new bases and closes the dropped ones.
/// Runs after all of the stack's PRs are open, and before the dropped
/// ones' branches are deleted: GitHub closes a PR whose base goes away.
#[allow(clippy::too_many_arguments)]
async fn retarget_and_close(
    state: &Arc<State>,
    session: &AgentSession,
    planned: &[Planned],
    bases: &[String],
    statuses: &BTreeMap<u64, PrStatus>,
    dropped: &[AssociatedPr],
    prs: &[LandedPr],
    notes: &mut Vec<String>,
) -> Result<()> {
    for (p, base) in planned.iter().zip(bases) {
        let Some(pr) = &p.pr else { continue };
        let key = PrKey {
            repo: session.repo.clone(),
            number: pr.number,
        };
        // Only a base known to differ needs retargeting.
        let Some(status) = statuses.get(&pr.number) else {
            continue;
        };
        if status.base_ref != *base {
            state
                .github
                .set_pr_base(&key, base)
                .await
                .with_context(|| {
                    format!(
                        "couldn't retarget #{0} at {base}; its commits are pushed, so do it with \
                         `gh pr edit {0} --base {base}` before you call `update_prs` again",
                        pr.number
                    )
                })?;
            notes.push(format!("Retargeted #{} at {base}.", pr.number));
        }
    }
    for pr in dropped {
        let key = PrKey {
            repo: session.repo.clone(),
            number: pr.number,
        };
        let comment = match prs.is_empty() {
            true => "Grenadine dropped this pull request from its stack.".to_owned(),
            false => format!(
                "Grenadine dropped this pull request from its stack. The work continues in {}.",
                prs.iter()
                    .map(|pr| format!("#{}", pr.number))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };
        let pr_id = state.github.pr_id(&key).await?;
        state
            .github
            .add_comment(&pr_id, &comment)
            .await
            .with_context(|| format!("couldn't comment on #{}", pr.number))?;
        state
            .github
            .close_pr(&key)
            .await
            .with_context(|| format!("couldn't close #{}", pr.number))?;
        notes.push(format!("Closed #{}, dropped from the stack.", pr.number));
    }
    Ok(())
}

/// Plans the GitHub stack work for the session's PRs after landing:
/// `sorted` the ones it had, `prs` all of them after this landing, the
/// bottom one into `trunk`.
/// Never fails: anything that goes wrong becomes a note and `Keep`.
async fn gh_stack_plan(
    state: &Arc<State>,
    session: &AgentSession,
    sorted: &Sorted,
    trunk: &str,
    prs: &[LandedPr],
    retargeted: &[u64],
    notes: &mut Vec<String>,
) -> StackOp {
    const OFF: &str = "This repository doesn't have GitHub's stacked pull requests turned \
                       on, so the pull requests are only chained by their base branches.";
    let mut found = |result: Result<StackLookup>| match result {
        Ok(StackLookup::Found(stack)) => Some(stack),
        Err(e) => {
            notes.push(format!("Couldn't look up the GitHub stack: {e:#}"));
            None
        }
        _ => None,
    };
    let ours_stack = match sorted.kept.first().or(sorted.closing.first()) {
        Some(pr) => match state.github.stack_of(&session.repo, pr.number).await {
            Ok(StackLookup::Off) => {
                notes.push(OFF.into());
                return StackOp::Keep;
            }
            result => found(result),
        },
        None => None,
    };
    // The PR the stack sits on: one the session leaves alone, or the one
    // it started from and left before.
    let base = match sorted.left.iter().find(|pr| pr.branch == trunk) {
        Some(pr) => Some(pr.number),
        None => session.pr.filter(|&number| {
            let key = PrKey {
                repo: session.repo.clone(),
                number,
            };
            matches!(state.db.pr(&key), Ok(Some(pr)) if pr.head_ref == trunk)
        }),
    };
    let mut base_stack = None;
    if ours_stack.is_none()
        && let Some(base) = base
    {
        match state.github.stack_of(&session.repo, base).await {
            Ok(StackLookup::Off) => {
                notes.push(OFF.into());
                return StackOp::Keep;
            }
            result => base_stack = found(result),
        }
    }
    let ours: Vec<u64> = prs.iter().map(|pr| pr.number).collect();
    plan_stack(
        &ours,
        &numbers(&sorted.closing),
        base,
        ours_stack.as_ref(),
        base_stack.as_ref(),
        retargeted,
    )
}

/// Runs the planned GitHub stack change after the PRs are opened,
/// retargeted and closed. Every failure only becomes a note.
async fn gh_stack_sync(
    state: &Arc<State>,
    session: &AgentSession,
    op: &StackOp,
    dropped: &[AssociatedPr],
    prs: &[LandedPr],
    notes: &mut Vec<String>,
) {
    let gh = &state.github;
    match op {
        StackOp::Keep => {}
        StackOp::Create(prs_to_stack)
        | StackOp::Rebuild {
            new: prs_to_stack, ..
        } if prs_to_stack.len() >= 2 => match gh.create_stack(&session.repo, prs_to_stack).await {
            Ok(number) => notes.push(format!(
                "GitHub stack #{number}: {}.",
                prs_to_stack
                    .iter()
                    .map(|n| format!("#{n}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            Err(e) => {
                notes.push(format!("Couldn't create the GitHub stack: {e:#}"));
                if let StackOp::Rebuild { old, .. } = op {
                    let dropped: Vec<u64> = dropped.iter().map(|pr| pr.number).collect();
                    let restore: Vec<u64> = old
                        .iter()
                        .filter(|n| !dropped.contains(n))
                        .copied()
                        .collect();
                    match gh.create_stack(&session.repo, &restore).await {
                        Ok(number) => {
                            notes.push(format!("Restored the GitHub stack as #{number}."))
                        }
                        Err(e) => {
                            notes.push(format!("Couldn't restore the GitHub stack either: {e:#}"))
                        }
                    }
                }
            }
        },
        StackOp::Add { stack, prs: top } => {
            match gh.add_to_stack(&session.repo, *stack, top).await {
                Ok(()) => notes.push(format!(
                    "GitHub stack #{stack}: {}.",
                    prs.iter()
                        .map(|pr| format!("#{}", pr.number))
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
                Err(e) => {
                    notes.push(format!("Couldn't extend the GitHub stack: {e:#}"));
                }
            }
        }
        // A rebuild to a single PR needs no stack.
        StackOp::Rebuild { .. } | StackOp::Create(_) => {}
    }
}

/// The branch the `i`th commit of a session's stack, from 0, is pushed to:
/// the session's own branch for the bottom one.
pub(crate) fn stack_branch(branch: &str, i: usize) -> String {
    match i {
        0 => branch.to_owned(),
        _ => format!("{branch}-{}", i + 1),
    }
}

/// `pr` as the last sync saw it, for a session that starts from it or
/// joins it.
fn synced_pr(pr: &PrDetail) -> Result<AssociatedPr> {
    let number = pr.summary.key.number;
    let head = synced_head(pr)
        .ok_or_else(|| anyhow!("#{number} has no synced head commit yet; try again later"))?;
    Ok(AssociatedPr {
        number,
        url: pr.summary.url.clone(),
        branch: pr.head_ref.clone(),
        opened: false,
        pushed: false,
        seen: Some(head),
    })
}

/// The PR's head as the last sync saw it.
fn synced_head(pr: &PrDetail) -> Option<String> {
    pr.versions
        .iter()
        .rev()
        .find(|v| !v.missing)
        .map(|v| v.sha.clone())
}

/// How the agent maps `commits` (oldest first) to PRs in `update_prs`'s
/// `prs`, with `suggested` as the suggestion, to follow "call the
/// update_prs tool with".
fn tips_prompt(commits: &[Commit], suggested: &[PrSpec], open: &[AssociatedPr]) -> String {
    let json = serde_json::to_string(
        &suggested
            .iter()
            .map(|s| match s.pr {
                Some(pr) => serde_json::json!({"commit": s.commit, "pr": pr}),
                None => serde_json::json!({"commit": s.commit}),
            })
            .collect::<Vec<_>>(),
    )
    .unwrap_or_default();
    let prs = match open.is_empty() {
        true => String::new(),
        false => format!(
            " This session's open pull requests are {}. To add new commits to one of them \
             instead of opening another, name the top one in its entry.",
            list(&numbers(open))
        ),
    };
    format!(
        "`prs` set to `{json}`, giving each new pull request a `branch` that follows this \
         repository's branch naming conventions. Each entry names a pull request's tip \
         commit, bottom first: the pull request takes the commits after the tip below it up \
         to its own. That suggestion gives each new commit its own pull request; to put several \
         commits into one pull request, leave out the entries of all but its top commit.{prs} \
         The commits, bottom first, are:\n{}",
        commit_list(commits)
    )
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

/// Where a session's own commits start in the worktree's history.
enum Lower {
    /// After the merge base of the target and HEAD.
    MergeBase(String),
    /// After the commit the session started from, which HEAD still
    /// descends from.
    Base,
    /// After the target's tip, which HEAD is on top of but doesn't
    /// descend from the base anymore, e.g. after a rebase onto a
    /// force-pushed branch.
    Target,
    /// HEAD descends from neither.
    Unrelated,
}

/// Where the session's own commits start: after the merge base when the
/// target moved on and the worktree picked the move up, after the
/// session's base while the worktree still builds on it, and after the
/// target's tip when the worktree sits on it but no longer builds on the
/// base. A history that fits none of these doesn't say which commits are
/// the session's, so it isn't guessed.
fn session_lower(repo: &Repo, base: &str, target: &str, head: &str) -> Lower {
    if let Some(mb) = repo.merge_base(target, head)
        && repo.is_ancestor(base, &mb)
    {
        return Lower::MergeBase(mb);
    }
    if repo.is_ancestor(base, head) {
        return Lower::Base;
    }
    if repo.is_ancestor(target, head) {
        return Lower::Target;
    }
    Lower::Unrelated
}

/// Rebases the worktree's commits onto the clone's checkout and
/// fast-forwards the checkout to them.
fn land_on_checkout(repo: &Repo, session: &AgentSession) -> Result<Step> {
    let worktree = Path::new(&session.worktree);
    if let Some(reason) = repo.worktree_unfinished(worktree)? {
        return Ok(Step::Ask {
            reason,
            prompt: COMMIT_PROMPT.into(),
        });
    }
    let base = &session.base_sha;
    // A checkout that moves in the meantime gets a second try.
    for _ in 0..2 {
        let head = repo.worktree_head(worktree)?;
        if head == *base {
            bail!("there are no commits to land");
        }
        let onto = repo.head()?;
        if !repo.is_ancestor(&onto, &head) {
            // Only the session's own commits move: those after its base,
            // or after the checkout's history if it was merged in already.
            let upstream = match session_lower(repo, base, &onto, &head) {
                Lower::MergeBase(mb) => mb,
                // `Target` can't happen here: it means HEAD is on top of
                // the checkout, which this block has ruled out.
                Lower::Base | Lower::Target => base.clone(),
                Lower::Unrelated => {
                    return Ok(Step::Ask {
                        reason: format!(
                            "the commits don't build on the checkout at {} or on the session's \
                             base",
                            short(&onto)
                        ),
                        prompt: format!(
                            "Wrap up: rebase your commits onto {onto} with `git rebase --onto \
                             {onto} {base}`, resolve the conflicts, and check that the result \
                             still builds and passes the relevant tests. Finish the rebase and \
                             leave nothing uncommitted."
                        ),
                    });
                }
            };
            if !repo.worktree_rebase(worktree, &onto, &upstream)? {
                return Ok(Step::Ask {
                    reason: format!("the commits conflict with the checkout at {}", short(&onto)),
                    prompt: format!(
                        "Wrap up: rebase your commits onto {onto} with `git rebase --onto {onto} \
                         {upstream}`, resolve the conflicts, and check that the result still \
                         builds and passes the relevant tests. Finish the rebase and leave \
                         nothing uncommitted."
                    ),
                });
            }
        }
        let head = repo.worktree_head(worktree)?;
        match repo.merge_ff_only(&head) {
            Ok(()) => {
                return Ok(Step::Landed {
                    landed: Landed::Checkout { sha: head },
                    notes: Vec::new(),
                });
            }
            Err(_) if repo.head()? != onto => continue,
            Err(e) => return Err(e),
        }
    }
    bail!("the checkout kept moving")
}

/// What `plan_push` works from.
struct PlanInput {
    session: AgentSession,
    sorted: Sorted,
    /// See `others_heads`.
    others: BTreeMap<String, u64>,
    /// The PRs' heads as GitHub's API has them.
    heads: BTreeMap<u64, String>,
    /// Every PR that `update_prs` knew the session by.
    known: Vec<AssociatedPr>,
    specs: Option<Vec<PrSpec>>,
    /// Whether the agent is asked to pick new pull requests' branches
    /// before they're pushed.
    name_branches: bool,
}

/// What goes to GitHub: each PR with its tip and branch.
#[derive(Clone, Debug, PartialEq)]
struct PushPlan {
    /// The branch the bottom PR goes into.
    trunk: String,
    /// Bottom first.
    planned: Vec<Planned>,
    /// The PRs whose commits the push replaces instead of adding to them.
    rewritten: Vec<u64>,
    /// Where the session's own work starts now, when that moved.
    rebased: Option<String>,
}

/// Works out which commits go into which pull requests, and checks that
/// they may be pushed. Commits already on the target branch aren't the
/// session's own and don't get pushed. Nothing on GitHub changes. Returns
/// `Step::Push`, or what the agent has to do first.
fn plan_push(repo: &Repo, input: &PlanInput) -> Result<Step> {
    let PlanInput {
        session,
        sorted,
        others,
        heads,
        known: known_prs,
        specs,
        name_branches,
    } = input;
    let worktree = Path::new(&session.worktree);
    if let Some(reason) = repo.worktree_unfinished(worktree)? {
        return Ok(Step::Ask {
            reason,
            prompt: PR_COMMIT_PROMPT.into(),
        });
    }
    let head = repo.worktree_head(worktree)?;
    let has = |sha: &String| repo.is_ancestor(sha, &head);
    let new_only = sorted.kept.is_empty();
    // Without open PRs new ones go where this call's closed or merged ones
    // went, unless that branch is gone or HEAD started over from the trunk:
    // then it has neither these PRs nor anything else of the branch.
    let mut trunk = sorted.base.clone();
    if new_only
        && sorted.left.is_empty()
        && let Some(branch) = &trunk
    {
        let there = !repo
            .remote_branches(std::slice::from_ref(branch))?
            .is_empty();
        let mut gone = [&sorted.closing[..], &sorted.closed, &sorted.merged]
            .concat()
            .into_iter()
            .filter_map(|pr| pr.seen);
        let stays = there
            && (gone.any(|sha| has(&sha)) || {
                let on = repo.fetch_branch(branch, TARGET_REF)?;
                let default = repo.fetch_default_branch(TRUNK_REF)?;
                let own = repo.commits(&default, &head)?;
                own.iter().any(|c| repo.is_ancestor(&c.sha, &on))
            });
        if !stays {
            trunk = None;
        }
    }
    let trunk = match trunk {
        Some(trunk) => trunk,
        None => repo.default_branch()?,
    };
    let target = repo
        .fetch_branch(&trunk, TARGET_REF)
        .with_context(|| format!("can't fetch the trunk branch {trunk}"))?;
    let remote = fetch_heads(repo, &sorted.kept, heads)?;
    let left = sorted.left.last();
    // Merged PRs are frozen: the work lands after them, on the target's
    // tip, which has to be in the worktree first. Those that went elsewhere
    // don't concern it.
    let merged: Vec<&AssociatedPr> = sorted
        .merged
        .iter()
        .filter(|pr| follow(&sorted.went, &pr.branch) == trunk)
        .collect();
    if !merged.is_empty() && !has(&target) {
        return Ok(ask_to_follow_merge(sorted, &merged, &trunk, &target));
    }
    if new_only {
        let shown = others_shown(repo, others, &target, &target, &head)?;
        if !shown.is_empty() {
            return Ok(ask_about_others(sorted, &shown, &trunk, &target));
        }
    }
    // New PRs go on top of the ones left alone, so HEAD has to be as well.
    if new_only
        && let Some(left) = left
        && !left.seen.as_ref().is_some_and(has)
        && !has(&target)
    {
        return Ok(Step::Ask {
            reason: format!("HEAD doesn't have the commits of #{}", left.number),
            prompt: format!(
                "Wrap up: a new pull request goes on top of #{0}, but HEAD doesn't build on it. \
                 Merge it in with `git merge {target}`. If this work is independent of #{0}, it \
                 belongs to another session instead: offer the user to hand it off with the \
                 grenadine MCP server's handoff tool.",
                left.number
            ),
        });
    }
    // Where the session's own work starts. `session.base_sha` is the tip
    // of the target branch as the session last saw it, except for one that
    // started from a PR: there it's in the PRs' commits, which start where
    // they forked off the target.
    let fork = repo.merge_base(&target, &head);
    // Landing on the checkout moved the start to commits that were never
    // pushed.
    let landed = matches!(
        &session.landed,
        Some(Landed::Checkout { sha }) if *sha == session.base_sha && has(sha)
    );
    let mut base = session.base_sha.clone();
    let mut rebased = None;
    if !merged.is_empty() {
        base = target.clone();
        rebased = Some(target.clone());
    } else {
        // An open PR shows what HEAD has below it already, wherever the
        // target went since, and adding to it changes nothing about that.
        let had = |prs: &[AssociatedPr]| -> bool {
            prs.iter()
                .filter_map(|pr| pr.seen.as_ref())
                .any(|sha| repo.is_ancestor(sha, &base))
        };
        let in_prs = had(&[&sorted.kept[..], &sorted.closing, &sorted.closed].concat());
        let from_fork = left.is_some()
            || (!new_only && !landed)
            || sorted
                .kept
                .iter()
                .filter_map(|pr| pr.seen.as_ref())
                .any(|sha| has(sha) || repo.is_ancestor(&base, sha));
        let in_old_prs = !landed && had(known_prs);
        if left.is_some() || (!has(&base) && !in_prs) {
            rebased = fork.clone();
        }
        if from_fork {
            base = fork.clone().unwrap_or(base);
        } else if in_prs || in_old_prs {
            base = repo.merge_base(&target, &base).unwrap_or(base);
        }
    }
    // A base that HEAD builds on but the target doesn't have anymore means
    // the branch moved under the session, e.g. it was force-pushed:
    // pushing would show the stale history's commits in the PR.
    let on_target = repo.is_ancestor(&base, &target);
    let stale = has(&base)
        && !on_target
        && !repo.is_ancestor(&target, &base)
        && !repo.is_ancestor(&base, &repo.fetch_default_branch(TRUNK_REF)?);
    if stale || fork.is_none() {
        return Ok(Step::Ask {
            reason: format!(
                "the commits don't build on {trunk}'s tip {}",
                short(&target)
            ),
            prompt: format!(
                "Wrap up: HEAD has commits up to {base} that {trunk} doesn't have, e.g. since it \
                 was rewritten. Put this session's own commits, without those, onto {target}, \
                 and check that the result still builds and passes the relevant tests. Leave \
                 nothing uncommitted."
            ),
        });
    }
    // What was landed on the checkout isn't the session's to push. Any
    // other base ahead of the target is in PRs of the session.
    let from = match landed && base == session.base_sha && !on_target {
        true => &base,
        false => &target,
    };
    let commits = repo.commits(from, &head)?;
    if commits.is_empty() {
        bail!("there are no commits to push");
    }
    // Without `prs`, HEAD stands in for the tips: what moved has to be
    // dealt with before the commits can be mapped.
    if specs.is_none() {
        let moved: Vec<Moved> = sorted
            .kept
            .iter()
            .filter_map(|pr| moved(repo, pr, &remote, &head))
            .collect();
        refuse_moved(repo, &moved)?;
    }
    // The commits that belong to PRs already.
    let of_prs = |prs: &[&[AssociatedPr]]| -> BTreeSet<String> {
        prs.iter()
            .flat_map(|prs| prs.iter())
            .flat_map(|pr| [pr.seen.as_ref(), heads.get(&pr.number)])
            .flatten()
            .flat_map(|sha| reachable(&commits, sha))
            .collect()
    };
    // The commits the target already has a patch-equivalent of, but for
    // those in a PR already: that's what a squash-merged PR below leaves
    // behind.
    let in_prs = of_prs(&[
        &sorted.kept,
        &sorted.merged,
        &sorted.closing,
        &sorted.left,
        &sorted.closed,
    ]);
    let applied: BTreeSet<String> = repo
        .applied_upstream(&target, &head, from)?
        .into_iter()
        .filter(|sha| !in_prs.contains(sha))
        .collect();
    let known = of_prs(&[&sorted.closing, &sorted.left]);
    let specs = match specs {
        Some(specs) => specs.clone(),
        None => {
            // Nothing is pushed yet, so these go before the rest is mapped.
            if sorted.kept.is_empty() && !applied.is_empty() {
                let applied: Vec<Commit> = commits
                    .iter()
                    .filter(|c| applied.contains(&c.sha))
                    .cloned()
                    .collect();
                return Ok(applied_already(&applied, &[], &trunk, &target));
            }
            // What others pushed counts once the worktree has it.
            let tips: BTreeMap<u64, String> = sorted
                .kept
                .iter()
                .filter_map(|pr| {
                    let there = remote
                        .get(&pr.branch)
                        .filter(|tip| repo.is_ancestor(tip, &head));
                    Some((pr.number, there.or(pr.seen.as_ref())?.clone()))
                })
                .collect();
            let closed = !sorted.closed.is_empty();
            let (specs, ready) = default_specs(&commits, &sorted.kept, &tips, &known, closed);
            let lone_new = sorted.kept.is_empty() && specs.len() == 1 && !closed;
            if !ready && (*name_branches || !lone_new) {
                let prompt = tips_prompt(&commits, &specs, &sorted.kept);
                return Ok(match name_branches {
                    true => Step::NameBranches {
                        prompt: format!(
                            "Wrap up: call the grenadine MCP server's update_prs tool with {prompt}"
                        ),
                    },
                    false => Step::Ask {
                        reason: format!(
                            "the {} commits don't map one per pull request onto the session's {} \
                             open pull requests",
                            commits.len(),
                            sorted.kept.len()
                        ),
                        prompt: format!("Wrap up: pass {prompt}"),
                    },
                });
            }
            specs
        }
    };
    let taken: Vec<String> = known_prs.iter().map(|pr| pr.branch.clone()).collect();
    let planned = plan_prs(
        &session.branch,
        &commits,
        &sorted.kept,
        &taken,
        &known,
        &specs,
    )?;
    if let Some(step) = ask_about_empty(&commits, &planned, &applied, &sorted.kept, &trunk, &target)
    {
        return Ok(step);
    }
    let mut below = (&trunk, &target);
    for p in &planned {
        if p.pr.is_none() {
            let shown = others_shown(repo, others, &target, below.1, &p.sha)?;
            if !shown.is_empty() {
                return Ok(ask_about_others(sorted, &shown, below.0, below.1));
            }
        }
        below = (&p.branch, &p.sha);
    }
    let branches: Vec<String> = planned
        .iter()
        .filter(|p| p.pr.is_none())
        .map(|p| p.branch.clone())
        .collect();
    for branch in &branches {
        if !repo.valid_branch_name(branch) {
            bail!("`{branch}` isn't a valid branch name; pick another one for the `branch`");
        }
    }
    // A branch may exist on GitHub without any PR of this session using
    // it; pushing to it would move someone else's branch.
    let existing: Vec<String> = repo.remote_branches(&branches)?.into_iter().collect();
    match existing.as_slice() {
        [] => {}
        [one] => bail!(
            "the branch `{one}` already exists on GitHub and isn't one this session opened; \
             pass `prs` with a different `branch` for the new pull request"
        ),
        many => bail!(
            "the branches {} already exist on GitHub and aren't ones this session opened; \
             pass `prs` with different `branch` names for the new pull requests",
            many.iter()
                .map(|b| format!("`{b}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
    refuse_moved(repo, &moved_prs(repo, &planned, &remote))?;
    let rewritten = planned
        .iter()
        .filter_map(|p| {
            let number = p.pr.as_ref()?.number;
            let was = remote.get(&p.branch)?;
            (!repo.is_ancestor(was, &p.sha)).then_some(number)
        })
        .collect();
    Ok(Step::Push(PushPlan {
        trunk,
        planned,
        rewritten,
        rebased,
    }))
}

/// What the agent does when a new PR of `planned` has nothing but commits
/// that are `applied` on `trunk`, whose tip is `target`, already: there's
/// nothing to review in it. In a PR with other commits they do no harm.
fn ask_about_empty(
    commits: &[Commit],
    planned: &[Planned],
    applied: &BTreeSet<String>,
    kept: &[AssociatedPr],
    trunk: &str,
    target: &str,
) -> Option<Step> {
    let mut below = BTreeSet::new();
    let mut empty: Vec<Commit> = Vec::new();
    for p in planned {
        let has = reachable(commits, &p.sha);
        let own = || {
            commits
                .iter()
                .filter(|c| has.contains(&c.sha) && !below.contains(&c.sha))
        };
        if p.pr.is_none() && own().all(|c| applied.contains(&c.sha)) {
            empty.extend(own().cloned());
        }
        below = has;
    }
    (!empty.is_empty()).then(|| applied_already(&empty, kept, trunk, target))
}

/// What the agent does about `commits` that `trunk`, whose tip is `target`,
/// has already. Without open PRs (`kept`) they come out of HEAD; open ones
/// aren't rewritten for that.
fn applied_already(commits: &[Commit], kept: &[AssociatedPr], trunk: &str, target: &str) -> Step {
    let what = commit_list(commits);
    let prompt = match kept.is_empty() {
        true => format!(
            "Wrap up: these commits are already on {trunk}:\n{what}\nTake them out of HEAD, e.g. \
             by moving the other commits onto {trunk}'s tip {target}, and check that the result \
             still builds and passes the relevant tests. Leave nothing uncommitted."
        ),
        false => format!(
            "Wrap up: these commits are already on {trunk}, so they don't need a pull request of \
             their own:\n{what}\nPut them into one of this session's open pull requests, {}, by \
             naming the top one as its tip commit, or merge {trunk} into these with `git merge \
             {target}` instead. Don't rebase what was pushed.",
            list(&numbers(kept))
        ),
    };
    Step::Ask {
        reason: format!("{} of the commits are already on {trunk}", commits.len()),
        prompt,
    }
}

/// The PRs of `others`, see `others_heads`, that a new PR from `base` to
/// `tip` would show commits of. Those that `target`, the bottom PR's base,
/// or the default branch has are nobody's anymore.
fn others_shown(
    repo: &Repo,
    others: &BTreeMap<String, u64>,
    target: &str,
    base: &str,
    tip: &str,
) -> Result<BTreeSet<u64>> {
    let mut shown: Vec<(String, u64)> = repo
        .commits(base, tip)?
        .into_iter()
        .filter_map(|c| Some((others.get(&c.sha).copied()?, c.sha)))
        .map(|(number, sha)| (sha, number))
        .collect();
    if !shown.is_empty() {
        let default = repo.fetch_default_branch(TRUNK_REF)?;
        shown.retain(|(sha, _)| !repo.is_ancestor(sha, target) && !repo.is_ancestor(sha, &default));
    }
    Ok(shown.into_iter().map(|(_, number)| number).collect())
}

/// What the agent does when a new PR into `branch`, on top of the commit
/// `below`, would show commits of the PRs `others`: ones that aren't the
/// session's, or that the call leaves.
fn ask_about_others(sorted: &Sorted, others: &BTreeSet<u64>, branch: &str, below: &str) -> Step {
    let mut left = numbers(&sorted.left);
    left.retain(|n| others.contains(n));
    let others = list(&others.iter().copied().collect::<Vec<_>>());
    // Without PRs that it keeps, the new one goes on the ones it leaves.
    let put = match (sorted.kept.is_empty(), left.is_empty()) {
        (false, false) => format!(
            "this call leaves out {}. If this work builds on that, name it in `prs`, below the \
             new pull request. Otherwise put",
            list(&left)
        ),
        (true, _) if sorted.left.is_empty() => {
            "if this work builds on one of these that's open, join that with the grenadine MCP \
             server's manage_prs tool and merge its head in; left out of `prs`, it becomes the \
             base of the new one. Otherwise put"
                .to_owned()
        }
        // Another one's chain isn't the session's to join.
        _ => "put".to_owned(),
    };
    Step::Ask {
        reason: format!("a new pull request into {branch} would show commits of {others}"),
        prompt: format!(
            "Wrap up: {put} this session's own commits, and no others, onto {below}, which the \
             new pull request goes on top of, and check that the result still builds and passes \
             the relevant tests. Leave nothing uncommitted."
        ),
    }
}

/// What the agent does when the PRs `merged` of the session went into
/// `trunk` and the worktree doesn't have `target`, its tip, yet. PRs that
/// are open get it merged in; without any, the work that didn't merge moves
/// onto it.
fn ask_to_follow_merge(
    sorted: &Sorted,
    merged: &[&AssociatedPr],
    trunk: &str,
    target: &str,
) -> Step {
    let numbers_merged = list(&merged.iter().map(|pr| pr.number).collect::<Vec<_>>());
    let prompt = if !sorted.kept.is_empty() {
        format!(
            "Wrap up: bring the merge into this session's open pull requests, {}: merge {target} \
             into the bottom one with `git merge {target}`, then each pull request into the one \
             above it, resolve the conflicts, and check that the result still builds and passes \
             the relevant tests. Finish the merges and leave nothing uncommitted.",
            list(&numbers(&sorted.kept))
        )
    } else {
        format!(
            "Wrap up: put this session's own commits that aren't in {numbers_merged}, and no \
             others, onto {target}, the tip of {trunk}, and check that the result still builds \
             and passes the relevant tests. Leave nothing uncommitted."
        )
    };
    let went: Vec<String> = merged
        .iter()
        .map(|pr| format!("#{} merged into {}", pr.number, sorted.went[&pr.branch]))
        .collect();
    Step::Ask {
        reason: went.join(", "),
        prompt,
    }
}

/// Fetches where GitHub has the branches of `prs` and returns their tips
/// by branch. `heads` is the PRs' heads as GitHub's API has them: a PR
/// from a fork has another head than the branch of that name here.
fn fetch_heads(
    repo: &Repo,
    prs: &[AssociatedPr],
    heads: &BTreeMap<u64, String>,
) -> Result<BTreeMap<String, String>> {
    let branches: Vec<String> = prs.iter().map(|pr| pr.branch.clone()).collect();
    let remote = repo.remote_heads(&branches)?;
    for pr in prs.iter().filter(|pr| !pr.opened) {
        let tip = remote.get(&pr.branch);
        // GitHub's API can lag behind the session's own push.
        if tip.is_some() && tip == pr.seen.as_ref() {
            continue;
        }
        if tip.is_none() || heads.get(&pr.number).is_some_and(|head| Some(head) != tip) {
            bail!(
                "#{}'s branch {} isn't at the pull request's head in this repository; it may \
                 come from a fork, which this session can't push to, or have been pushed to just \
                 now. Check the pull request before trying again",
                pr.number,
                pr.branch
            );
        }
    }
    let tips: Vec<String> = remote.values().cloned().collect();
    let missing = repo.fetch_commits(&tips);
    if !missing.is_empty() {
        bail!("can't fetch {}", missing.join(", "));
    }
    Ok(remote)
}

/// A PR that a push can't go to, since someone else pushed to it.
#[derive(Clone, Debug)]
struct Moved {
    number: u64,
    /// Where GitHub has it.
    head: String,
    /// The head the session last saw, if it's known.
    seen: Option<String>,
    /// Whether the new head doesn't contain the one the session last saw.
    rewritten: bool,
    /// Whether the push doesn't contain the head last seen either.
    rewrites: bool,
}

/// Whether pushing `tip` to `pr` would drop commits of others: a push has
/// to contain the PR's head on GitHub, unless that's still the one the
/// session last saw. `remote` is where GitHub has the branches.
fn moved(
    repo: &Repo,
    pr: &AssociatedPr,
    remote: &BTreeMap<String, String>,
    tip: &str,
) -> Option<Moved> {
    // Without the branch there's nothing to drop.
    let head = remote.get(&pr.branch)?;
    if pr.seen.as_ref() == Some(head) || repo.is_ancestor(head, tip) {
        return None;
    }
    let has_seen = |sha: &str| {
        pr.seen
            .as_ref()
            .is_none_or(|seen| repo.is_ancestor(seen, sha))
    };
    Some(Moved {
        number: pr.number,
        head: head.clone(),
        seen: pr.seen.clone(),
        rewritten: !has_seen(head),
        rewrites: !has_seen(tip),
    })
}

fn moved_prs(repo: &Repo, planned: &[Planned], remote: &BTreeMap<String, String>) -> Vec<Moved> {
    planned
        .iter()
        .filter_map(|p| moved(repo, p.pr.as_ref()?, remote, &p.sha))
        .collect()
}

/// Fails if any PR `moved`, telling the agent where to and how to go on.
/// The new heads are fetched already and get a ref each.
fn refuse_moved(repo: &Repo, moved: &[Moved]) -> Result<()> {
    if moved.is_empty() {
        return Ok(());
    }
    let refs: Vec<(String, String)> = moved
        .iter()
        .map(|m| (format!("{STACK_REF}/{}", m.number), m.head.clone()))
        .collect();
    repo.update_refs(&refs, &[])?;
    let mut lines: Vec<String> = Vec::new();
    for m in moved {
        let Moved { number, head, .. } = m;
        let seen = match &m.seen {
            Some(seen) => format!("; this session last saw it at {seen}"),
            None => String::new(),
        };
        let advice = match (&m.seen, m.rewritten, m.rewrites) {
            (Some(_), true, _) => format!(
                "Someone rewrote it: its new head doesn't contain the one this session last saw, \
                 and merging the two would bring the replaced commits back. Put the commits for \
                 #{number} that this session didn't push yet, and no others, onto the new head \
                 instead."
            ),
            (_, _, true) => format!(
                "Your push replaces #{number}'s commits, which only works while nobody else \
                     pushed to it. That takes two pushes now: first put your work on top of the \
                     new head, e.g. with `git merge {head}`, and call `update_prs`; then rewrite \
                     the commits and call `update_prs` again."
            ),
            _ => format!(
                "Put your work on top of the new head, e.g. with `git merge {head}` on \
                     #{number}'s commits."
            ),
        };
        lines.push(format!(
            "- #{number} is at {head} now, fetched as {STACK_REF}/{number}{seen}. {advice}"
        ));
    }
    bail!(
        "Nothing was pushed: someone else pushed to {} since this session last saw it, and your \
         push doesn't contain that.\n{}\nWith several pull requests, do it for each one, bottom \
         first, and merge each into the one above it. Joining with manage_prs again doesn't \
         replace this. Then call `update_prs` again.",
        list(&moved.iter().map(|m| m.number).collect::<Vec<_>>()),
        lines.join("\n")
    )
}

/// Pushes each of `planned` to its branch, all or none of them, and
/// returns where the branches were. The PRs may have moved since they were
/// checked for the plan, so they're checked again, and GitHub refuses the
/// push if one moves right now.
fn push_planned(repo: &Repo, planned: &[Planned]) -> Result<BTreeMap<String, String>> {
    let check = || -> Result<BTreeMap<String, String>> {
        let open: Vec<AssociatedPr> = planned.iter().filter_map(|p| p.pr.clone()).collect();
        let remote = fetch_heads(repo, &open, &BTreeMap::new())?;
        refuse_moved(repo, &moved_prs(repo, planned, &remote))?;
        Ok(remote)
    };
    let remote = check()?;
    let refs: Vec<PushRef> = planned
        .iter()
        .map(|p| PushRef {
            sha: p.sha.clone(),
            branch: p.branch.clone(),
            expect: remote.get(&p.branch).cloned(),
        })
        .collect();
    if let Err(e) = repo.push_commits(&refs) {
        // A PR that moved in between has the better explanation.
        check()?;
        return Err(e);
    }
    Ok(remote)
}

/// What Claude is told about the session's work that wrapping up already
/// landed, and the PRs it's associated with. Wrapping up runs outside
/// Claude's turns, so without it Claude doesn't know about the PRs it
/// opened.
fn landed_note(session: &AgentSession, prs: &[AssociatedPr]) -> Option<String> {
    let checkout = match &session.landed {
        Some(Landed::Checkout { sha }) => Some(format!(
            "The user had Grenadine, the app running this session, land this session's commits \
             on their checkout, up to {sha}. Later commits land when the user wraps up again."
        )),
        _ => None,
    };
    // What a session that started from a PR it still has hasn't touched yet
    // is the start note's.
    let started_on = |pr: &AssociatedPr| session.pr == Some(pr.number);
    let untouched = !prs.iter().any(|pr| pr.opened || pr.pushed);
    if prs.is_empty() || (untouched && prs.iter().any(started_on)) {
        return checkout;
    }
    let lines = prs
        .iter()
        .map(|pr| {
            let opened = match pr.opened {
                true => ", opened by this session",
                false => "",
            };
            format!(
                "- #{} {} from branch `{}`{opened}",
                pr.number, pr.url, pr.branch
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let prs = format!(
        "This session is associated with these pull requests in Grenadine, the app running it, \
         each stacked on the one before it:\n{lines}\nDon't open other PRs for this work or push \
         it to other branches. To update them or open PRs for new commits, call the grenadine MCP \
         server's update_prs tool with `prs` naming each PR's tip commit. {ADD_COMMITS} Grenadine \
         keeps the PRs in a GitHub stack."
    );
    Some(match checkout {
        Some(checkout) => format!("{checkout}\n\n{prs}"),
        None => prs,
    })
}

/// How sessions change pull requests.
const ADD_COMMITS: &str = "Change an open PR by adding commits to it, not by amending or \
     rebasing what was pushed, and bring the change into the PRs stacked on it by merging each \
     PR into the one above it. Rewrite a pushed PR only when the user asks for it, e.g. to \
     re-order a stack, split a PR or squash its commits.";

/// What agents working in a repository are told about their pull
/// requests: Grenadine keeps track of them, so they go through its MCP
/// tools rather than git.
fn prs_note(session: &AgentSession) -> Option<String> {
    if session.repo == GENERAL || session.kind == SessionKind::AutoReview {
        return None;
    }
    Some(
        "Grenadine, the app running this session, keeps track of this session's pull \
         requests. To open them or update them, call the grenadine MCP server's update_prs \
         tool; to land this session's commits on the user's checkout of the repository, call \
         its land_on_checkout tool. When opening new pull requests, pass `prs` and give each \
         new one a `branch` that follows this repository's branch naming conventions. Don't \
         `git push` or open pull requests any other way. To change an open pull request's \
         title or description, call its edit_pr tool, not `gh pr edit`."
            .into(),
    )
}

/// What a session that started from a pull request knows about it: the
/// PR's synced detail and which commits are the PR's own, from the merge
/// base with its target branch to the session's base.
pub(crate) struct SessionPr {
    pub number: u64,
    /// The PR as the last sync stored it; `None` when it hasn't synced.
    pub detail: Option<PrDetail>,
    /// The commit the session's worktree started from; empty when the
    /// worktree doesn't exist yet.
    pub base_sha: String,
    /// The merge base of `base_sha` and the PR's target branch — for a
    /// stacked PR the parent PR's branch — so `merge_base..base_sha` are
    /// the PR's own commits, the same range its diff view shows. `None`
    /// when unknown.
    pub merge_base: Option<String>,
}

/// The `SessionPr` of a session started from a pull request; `None` for
/// a trunk or general session.
pub(crate) async fn session_pr(state: &Arc<State>, session: &AgentSession) -> Option<SessionPr> {
    let number = session.pr?;
    if session.repo == GENERAL {
        return None;
    }
    let key = PrKey {
        repo: session.repo.clone(),
        number,
    };
    let detail = state.db.pr(&key).ok().flatten();
    let base_sha = session.base_sha.clone();
    // A version's merge base is recomputed against the PR's current
    // target branch on each sync, so it matches the diff view's Base.
    let mut merge_base = detail
        .as_ref()
        .and_then(|pr| pr.versions.iter().find(|v| v.sha == base_sha))
        .and_then(|v| v.merge_base.clone());
    if merge_base.is_none()
        && !base_sha.is_empty()
        && let Some(repo) = state.repos.get(&session.repo).map(|c| c.repo.clone())
    {
        let target = format!("{REF_PREFIX}/{number}/target");
        let sha = base_sha.clone();
        merge_base = tokio::task::spawn_blocking(move || repo.merge_base(&target, &sha))
            .await
            .ok()
            .flatten();
    }
    Some(SessionPr {
        number,
        detail,
        base_sha,
        merge_base,
    })
}

/// What `manage_prs` with the PRs `named` would do: the session's open
/// PRs afterwards, bottom first. The named PRs and the session's open ones
/// have to make one contiguous linear chain in their stack as Grenadine
/// last synced it.
pub(crate) fn plan_join(
    state: &Arc<State>,
    session: &AgentSession,
    named: &[u64],
) -> Result<Vec<AssociatedPr>> {
    if session.repo == GENERAL {
        bail!("a general session isn't in a repository, so it has no pull requests");
    }
    if session.kind == SessionKind::AutoReview {
        bail!("an unattended review doesn't work on pull requests");
    }
    if named.is_empty() {
        bail!("`prs` must name at least one pull request");
    }
    let key = |number| PrKey {
        repo: session.repo.clone(),
        number,
    };
    // Merged and closed PRs don't count.
    let polled = state.db.agent_pr_list(&session.id)?;
    let is_open = |n: u64| {
        polled
            .iter()
            .all(|p| p.key.number != n || p.key.repo != session.repo || p.state == "OPEN")
    };
    let mut own = state.db.associated_prs(&session.id)?;
    own.retain(|pr| is_open(pr.number));
    // Every PR named or the session's, with its synced detail.
    let mut wanted: Vec<u64> = numbers(&own);
    wanted.extend(named);
    let mut details: BTreeMap<u64, PrDetail> = BTreeMap::new();
    let mut unsynced = Vec::new();
    let try_again = |unsynced: &[u64]| {
        for &n in unsynced {
            state.sync_once(key(n));
        }
        anyhow!(
            "Grenadine hasn't synced {} yet as GitHub has it now; it started that, so try again \
             in a minute",
            list(unsynced)
        )
    };
    for &n in &wanted {
        match state.db.pr(&key(n))? {
            Some(d) => {
                details.insert(n, d);
            }
            None if own.iter().any(|p| p.number == n) => {}
            None if unsynced.contains(&n) => {}
            None => unsynced.push(n),
        }
    }
    if !unsynced.is_empty() {
        return Err(try_again(&unsynced));
    }
    for n in named {
        match details[n].summary.state.as_str() {
            "OPEN" => {}
            "MERGED" => bail!("#{n} merged already, so it can't be changed; leave it out"),
            _ => bail!("#{n} was closed, so it can't be changed; leave it out"),
        }
    }
    // The poll may not have seen a merge yet that a sync has.
    own.retain(|pr| {
        details
            .get(&pr.number)
            .is_none_or(|d| d.summary.state == "OPEN")
    });
    let mut members = numbers(&own);
    members.extend(named);
    members.sort();
    members.dedup();
    let outside = |why: String| {
        let have = match own.is_empty() {
            true => String::new(),
            false => format!(
                " This session's open pull requests are {}.",
                list(&numbers(&own))
            ),
        };
        anyhow!(
            "{why}.{have} A session works on one chain of pull requests, each stacked on the one \
             before it; work on another stack, or on another branch of a fork, belongs to another \
             session. Offer the user to hand it off with the handoff tool"
        )
    };
    let stack = members
        .iter()
        .filter_map(|n| details.get(n)?.stack.as_ref())
        .find(|s| members.iter().all(|n| s.prs.iter().any(|p| p.number == *n)));
    let ordered = match stack {
        Some(stack) => {
            // The PRs are open, so a stack that says otherwise is old.
            let old: Vec<u64> = stack
                .prs
                .iter()
                .filter(|p| members.contains(&p.number) && p.state != "OPEN")
                .map(|p| p.number)
                .collect();
            if !old.is_empty() {
                return Err(try_again(&old));
            }
            chain(stack, &members).map_err(|e| outside(format!("{e:#}")))?
        }
        None => {
            let missing: Vec<u64> = members
                .iter()
                .filter(|n| !details.contains_key(n))
                .copied()
                .collect();
            if !missing.is_empty() {
                return Err(try_again(&missing));
            }
            // The PRs may have been stacked after their stacks were last
            // looked up, so their own branches decide.
            let based: Vec<Based> = members
                .iter()
                .map(|n| Based {
                    number: *n,
                    branch: details[n].head_ref.clone(),
                    base: details[n].base_ref.clone(),
                })
                .collect();
            match <[Vec<u64>; 1]>::try_from(runs(&based)) {
                Ok([one]) => one,
                Err(_) => {
                    return Err(outside(format!(
                        "{} aren't all in one stack as Grenadine last synced it",
                        list(&members)
                    )));
                }
            }
        }
    };
    for n in named {
        sync_stack(state, &details[n])?;
    }
    let recorded = state.db.known_prs(&session.id)?;
    ordered
        .into_iter()
        .map(|n| match own.iter().find(|p| p.number == n) {
            Some(p) => Ok(p.clone()),
            None => {
                let pr = synced_pr(&details[&n])?;
                Ok(match recorded.iter().find(|p| p.number == n) {
                    // One it had until it merged or was closed.
                    Some(had) => AssociatedPr {
                        opened: had.opened,
                        pushed: had.pushed,
                        ..pr
                    },
                    // One it opened without update_prs, e.g. with gh.
                    None => AssociatedPr {
                        opened: session.pr != Some(n) && polled.iter().any(|p| p.key == key(n)),
                        ..pr
                    },
                })
            }
        })
        .collect()
}

/// Carries out `plan_join`'s plan `prs` for the PRs `named`: fetches their
/// heads from GitHub into `STACK_REF`, leaving the worktree's HEAD alone,
/// and associates the session with the ones it didn't have. The head last
/// seen of one it had stays, so that joining again can't stand in for
/// holding what others pushed. Returns what the agent is told: each PR's
/// commits and how to bring them into HEAD.
pub(crate) async fn join_prs(
    state: &Arc<State>,
    session: &AgentSession,
    prs: Vec<AssociatedPr>,
    named: &[u64],
) -> Result<String> {
    let cloned = state
        .repos
        .get(&session.repo)
        .ok_or_else(|| anyhow!("{} is not a configured repository", session.repo))?
        .clone();
    let known = numbers(&state.db.associated_prs(&session.id)?);
    let statuses = statuses(state, session, &prs).await;
    let on_github: BTreeMap<u64, String> = statuses
        .into_iter()
        .map(|(number, s)| (number, s.head_oid))
        .collect();
    // The PRs, with the heads GitHub has and whether HEAD contains them.
    let (mut prs, heads) = {
        let _guard = cloned.git_lock.lock().await;
        let repo = cloned.repo.clone();
        let worktree = PathBuf::from(&session.worktree);
        let named = named.to_vec();
        tokio::task::spawn_blocking(move || -> Result<_> {
            let wanted: Vec<AssociatedPr> = prs
                .iter()
                .filter(|pr| named.contains(&pr.number))
                .cloned()
                .collect();
            let remote = fetch_heads(&repo, &wanted, &on_github)?;
            // Without GitHub's word for it, a branch that doesn't have the
            // head of the last sync may be another one of the same name.
            for pr in wanted
                .iter()
                .filter(|pr| !on_github.contains_key(&pr.number))
            {
                if let (Some(tip), Some(seen)) = (remote.get(&pr.branch), &pr.seen)
                    && !repo.is_ancestor(seen, tip)
                {
                    bail!(
                        "can't tell where #{} is on GitHub; try again later",
                        pr.number
                    );
                }
            }
            let head = repo.worktree_head(&worktree).ok();
            let mut heads: BTreeMap<u64, (String, bool)> = BTreeMap::new();
            let mut refs = Vec::new();
            for pr in &wanted {
                if let Some(tip) = remote.get(&pr.branch) {
                    let has = head.as_ref().is_some_and(|h| repo.is_ancestor(tip, h));
                    heads.insert(pr.number, (tip.clone(), has));
                    refs.push((format!("{STACK_REF}/{}", pr.number), tip.clone()));
                }
            }
            repo.update_refs(&refs, &[])?;
            Ok((prs, heads))
        })
        .await??
    };
    for pr in &mut prs {
        if !known.contains(&pr.number)
            && let Some((head, _)) = heads.get(&pr.number)
        {
            pr.seen = Some(head.clone());
        }
    }
    state
        .db
        .associate_prs(&session.id, &session.repo, 0, &prs)?;
    state.poke.notify_one();
    state.send(ServerEvent::AgentsChanged);

    let lines: Vec<String> = prs
        .iter()
        .map(|pr| {
            let mut line = format!("- #{} {} on branch `{}`", pr.number, pr.url, pr.branch);
            if let Some((head, has)) = heads.get(&pr.number) {
                line += &format!(
                    ": head {head}, fetched as {STACK_REF}/{}; {}",
                    pr.number,
                    match has {
                        true => "already in HEAD",
                        false => "not in HEAD yet",
                    }
                );
                if known.contains(&pr.number) {
                    line += match pr.seen.as_ref() == Some(head) {
                        true => ". This session had it already",
                        false => {
                            ". This session had it already and last saw another head, so its \
                             next push has to contain this one"
                        }
                    };
                }
            }
            line
        })
        .collect();
    Ok(format!(
        "This session is associated with {}, bottom first, each stacked on the one before it. \
         Other sessions associated with them can still push to them too. HEAD wasn't changed. The \
         pull requests:\n{}\nBring the heads that aren't in HEAD yet into it before you change \
         them: with `git merge`, or, when this session has no commits of its own yet, with `git \
         reset --keep` to the top one's head. Then call update_prs with `prs` holding one entry \
         per pull request, bottom first, each naming the pull request's top commit and its \
         `\"pr\"`. {ADD_COMMITS}",
        list(&numbers(&prs)),
        lines.join("\n")
    ))
}

/// The session's PRs `prs` without those that merged or were closed as of
/// the last poll: these stay associated until the next `update_prs`, but
/// it can't change them. `starting` may be from an older sync, so it gets
/// the polled state while the session is associated with it.
fn still_open(
    state: &State,
    session: &AgentSession,
    starting: Option<&mut SessionPr>,
    mut prs: Vec<AssociatedPr>,
) -> Result<Vec<AssociatedPr>> {
    let mut states: BTreeMap<u64, String> = state
        .db
        .agent_pr_list(&session.id)?
        .into_iter()
        .filter(|p| p.key.repo == session.repo)
        .map(|p| (p.key.number, p.state))
        .collect();
    if let Some(starting) = starting
        && prs.iter().any(|pr| pr.number == starting.number)
        && let Some(detail) = &mut starting.detail
        && let Some(polled) = states.get_mut(&starting.number)
    {
        // A merge is final, whichever saw it.
        if detail.summary.state == "MERGED" {
            *polled = "MERGED".into();
        }
        detail.summary.state = polled.clone();
    }
    prs.retain(|pr| states.get(&pr.number).is_none_or(|s| s == "OPEN"));
    Ok(prs)
}

/// What a session started from a pull request is told about it: which
/// commits are the PR's versus the session's own, that `@{u}` is the
/// PR's target branch, how it changes the PR, and that `session_pr` says
/// more. `prs` is what the session is associated with: with others than
/// this one among them, it hears about these too.
fn pr_note(pr: &SessionPr, prs: &[AssociatedPr]) -> String {
    let Some(detail) = pr.detail.as_ref() else {
        return format!(
            "This session started from pull request #{}. It hasn't synced yet; the grenadine \
             MCP server's session_pr tool gives its details once it has.",
            pr.number
        );
    };
    let n = pr.number;
    let mut note = format!(
        "This session started from pull request #{n} \"{}\" ({}), which merges `{}` into `{}`.",
        detail.summary.title, detail.summary.url, detail.head_ref, detail.base_ref
    );
    let gone = match detail.summary.state.as_str() {
        "MERGED" => Some("merged"),
        "CLOSED" => Some("was closed"),
        _ => None,
    };
    let at = prs.iter().position(|p| p.number == n);
    if gone.is_none() && at.is_some() && prs.len() > 1 {
        return note + &stack_note(pr, prs) + &above_note(detail, prs);
    }
    if let Some(merge_base) = &pr.merge_base {
        note += &format!(
            " When the user says \"this PR\", they mean its commits {merge_base}..{}, the same \
             changes as its diff view, not everything since the default branch. Commits after \
             {} are this session's own work.",
            pr.base_sha, pr.base_sha
        );
    }
    note += " This branch's upstream is the pull request's target branch, so \
             `git merge-base @{u} HEAD` gives the PR's base. The grenadine MCP server's \
             session_pr tool gives these details and the PR's stack.";
    if let Some(gone) = gone {
        return note
            + &format!(
                " #{n} {gone} since, so it can't be changed anymore. Leave it out of `prs` when \
                 you call update_prs. New work goes into another pull request."
            );
    }
    note += &match at {
        Some(_) => format!(
            " To change #{n}, commit on top of its head and call the grenadine MCP server's \
             update_prs tool with `prs` whose first entry names the top commit for it with \
             `\"pr\": {n}`; Grenadine pushes it to `{}`. {ADD_COMMITS} Other sessions may push to \
             #{n} too: a push that doesn't contain its head on GitHub is refused and says what to \
             do. For work on top of #{n}, add entries for new pull requests above it. When #{n} \
             is left out of `prs`, it stays open as it is and the base of the new pull requests, \
             and this session is no longer associated with it.",
            detail.head_ref
        ),
        None => format!(
            " This session isn't associated with #{n} anymore, so it can't push to it. To change \
             #{n}, join it first with the grenadine MCP server's manage_prs tool."
        ),
    };
    let head = synced_head(detail);
    if let Some(head) = head.filter(|h| *h != pr.base_sha) {
        note += &format!(
            " The pull request has since moved on to {head}, which this worktree \
             doesn't include."
        );
    }
    note + &above_note(detail, prs)
}

/// What a session started from the PR `detail` is told about open PRs
/// stacked on its own, `prs`, that it isn't associated with.
fn above_note(detail: &PrDetail, prs: &[AssociatedPr]) -> String {
    let top = prs.last().map_or(detail.summary.key.number, |pr| pr.number);
    match detail.stack.as_ref().map(|s| chain_above(s, top)) {
        Some(Above::Fork { at, children }) => format!(
            " Open pull requests are stacked on #{top}, but the stack forks: {} are all stacked \
             on #{at}. So this session isn't associated with the ones above #{top}. To work on \
             them too, call the grenadine MCP server's manage_prs tool with the one chain of them \
             this session should join.",
            list(&children)
        ),
        Some(Above::Linear(above)) if !above.is_empty() => format!(
            " The open pull requests {} are stacked on #{top}, and this session isn't associated \
             with them. To bring a change to #{top} into them too, join them first with the \
             grenadine MCP server's manage_prs tool.",
            list(&above)
        ),
        _ => String::new(),
    }
}

/// What a session associated with `stack`, its source PR (`pr`) and the
/// PRs stacked with it, bottom first, is told about them: their branches
/// and commits, and that each gets its own entry in `update_prs`.
fn stack_note(pr: &SessionPr, stack: &[AssociatedPr]) -> String {
    let mut below: Option<String> = None;
    let lines = stack
        .iter()
        .map(|p| {
            if p.number == pr.number && pr.merge_base.is_some() {
                below = pr.merge_base.clone();
            }
            let range = match (&below, &p.seen) {
                (Some(from), Some(head)) => format!(", commits {from}..{head}"),
                (None, Some(head)) => format!(", head {head}"),
                _ => String::new(),
            };
            below = p.seen.clone();
            format!("- #{} {} on branch `{}`{range}", p.number, p.url, p.branch)
        })
        .collect::<Vec<_>>()
        .join("\n");
    let started = match stack.last().and_then(|p| p.seen.as_deref()) {
        Some(top) if top == pr.base_sha => format!(
            "This worktree started at the top one's head, {top}; commits after it are this \
             session's own work."
        ),
        _ => format!("This worktree started at {}.", pr.base_sha),
    };
    let opened: Vec<u64> = stack
        .iter()
        .filter(|p| p.opened)
        .map(|p| p.number)
        .collect();
    let closes = match opened.is_empty() {
        true => String::new(),
        false => format!(
            " That doesn't go for the ones this session opened, {}: leaving one of these out \
             closes it and deletes its branch.",
            list(&opened)
        ),
    };
    format!(
        " Open pull requests are stacked with it, and this session is associated with it and them, \
         bottom first, each on its own branch:\n{lines}\n{started} When the user says \"this \
         PR\", they mean #{}'s commits. {ADD_COMMITS} To change one that isn't the top one, check \
         out its head detached, commit there, and merge the result into each pull request above \
         it in turn, so that this branch ends at the top one's new tip. Then call the grenadine \
         MCP server's update_prs tool with `prs` holding one entry per pull request, bottom \
         first, each naming the pull request's top commit and its `\"pr\"` ({}). Grenadine pushes \
         each to its own branch. Other sessions may push to them too: a push that doesn't contain \
         the heads on GitHub is refused as a whole and says what to do. New commits can also go \
         into new pull requests stacked on the top one. Pull requests left out of `prs` stay open \
         as they are, and this session is no longer associated with them.{closes} The grenadine \
         MCP server's session_pr tool gives these details and the PRs' stack.",
        pr.number,
        list(&numbers(stack))
    )
}

/// What agents are told about showing the user images: a Markdown image
/// pointing at a local file doesn't load in the user's page, so they go
/// through the MCP tool.
fn images_note() -> String {
    "To show the user an image, such as a screenshot, call the grenadine MCP server's \
     show_image tool. Markdown image links to local files don't load in the user's page."
        .into()
}

/// What agents are told about handing work off to a new session. An
/// unattended review can't hand anything off.
fn handoff_note(session: &AgentSession) -> Option<String> {
    (session.kind != SessionKind::AutoReview).then(|| {
        "To hand work off to a new agent session with a fresh context, e.g. a follow-up task \
         the user asks to have done separately, call the grenadine MCP server's handoff tool."
            .into()
    })
}

/// What Claude is told about the session's terminal tabs, when it has any.
fn terminals_note(state: &State, id: &str) -> Option<String> {
    let open = state.agents.terminals.list(id);
    if open.is_empty() {
        return None;
    }
    let names: Vec<_> = open.iter().map(|t| format!("Terminal {}", t.id)).collect();
    Some(format!(
        "The user has terminal tabs open in this session's page: {}. They are login shells in \
         this session's working directory. When you ask the user to run a command in one, call \
         the grenadine MCP server's wait_for_terminal tool to wait for it and read its output, \
         instead of asking them to paste it. read_terminal reads a terminal at any time.",
        names.join(", ")
    ))
}

/// A PR's title and body for a commit with `message`. The body is
/// rewrapped at 72 columns so GitHub's squash merge doesn't wrap it again.
fn pr_text(message: &str) -> (String, String) {
    let (subject, body) = message.split_once('\n').unwrap_or((message, ""));
    (subject.trim().to_owned(), reflow(body.trim(), COMMIT_WIDTH))
}

/// What the agent is told on the first turn of a session that started
/// terminal-only.
const TERMINAL_ONLY_NOTE: &str = "This session started without an agent: the user worked in \
     this session's working directory on their own before sending you their first prompt. Run \
     `git status` and `git log` to see what they changed. The grenadine MCP server's \
     list_terminals and read_terminal tools show the shells they worked in.";

/// Makes the session's worktree, or a general session's directory, if
/// it's not there. Nothing of a general session's is lost with its
/// directory, so one that went away comes back. A repo session's worktree
/// is made by the first turn, not when its row is inserted, since the
/// fetch can take a while. Returns the status to end the turn with when a
/// delete or interrupt won the race.
async fn ready_worktree(
    state: &Arc<State>,
    id: &str,
    session: &mut AgentSession,
) -> Result<Option<AgentStatus>> {
    if session.repo == GENERAL {
        tokio::fs::create_dir_all(&session.worktree).await?;
    } else if session.base_sha.is_empty() {
        set_status(state, id, AgentStatus::Creating);
        ensure_worktree(state, session).await?;
        *session = state
            .db
            .agent(id)?
            .ok_or_else(|| anyhow!("the session is gone"))?;
        if state.agents.interrupted(id) {
            return Ok(Some(AgentStatus::Interrupted));
        }
    }
    Ok(None)
}

/// Runs one prompt with the session's backend and returns the status the
/// session ends up in.
async fn turn(state: &Arc<State>, id: &str, queued: Queued) -> Result<AgentStatus> {
    let Queued {
        prompt,
        images,
        attachments,
        mode,
        model,
        prepare,
        from_user,
    } = queued;
    let mut session = state
        .db
        .agent(id)?
        .ok_or_else(|| anyhow!("the session is gone"))?;
    if prepare {
        let interrupted = ready_worktree(state, id, &mut session).await?;
        // An interrupt doesn't stop a build that's under way, so the
        // worktree may be there anyway, and it gets its terminal.
        if session.repo == GENERAL || !session.base_sha.is_empty() {
            crate::terminal::open(state, &session)?;
        }
        return Ok(interrupted.unwrap_or(AgentStatus::Idle));
    }
    // The first turn of a session that started terminal-only starts its
    // agent. The prompt check goes first: it finds an ordinary session's
    // first prompt right away.
    let joining = session.kind == SessionKind::Interactive
        && !state.db.agent_has_prompt(id)?
        && session.terminal_only;
    // Its first prompt from the user, rather than a wrap-up's, is the one
    // it's titled and summarized after, and gets the repository's session
    // skill, as the New form gives a first prompt. Until then it keeps
    // its terminal-only title.
    let naming =
        from_user && session.kind == SessionKind::Interactive && session.unnamed_terminal();
    let prompt = if naming {
        let settings = state.db.repo_settings(&session.repo)?;
        with_skill(&prompt, settings.session_skill.as_deref())
    } else {
        prompt
    };
    emit(state, id, AgentEventKind::Prompt(prompt.clone()))?;
    if naming {
        state.db.set_agent_title(id, &title(&prompt))?;
        state.send(ServerEvent::AgentsChanged);
        let pr = session.pr.map(|number| PrKey {
            repo: session.repo.clone(),
            number,
        });
        crate::summary::start(state, id, session.backend, &prompt, pr.as_ref());
    }
    // Reviews' prompts are written by the server, not the user.
    if session.kind != SessionKind::AutoReview
        && let Some(name) = leading_command(&prompt)
    {
        state.db.add_skill_use(&session.repo, name, now())?;
    }
    if !images.is_empty() {
        emit(state, id, AgentEventKind::Images(images.clone()))?;
    }
    if !attachments.is_empty() {
        emit(state, id, AgentEventKind::Attachments(attachments.clone()))?;
    }
    // A worktree still to build here means the session's own build failed
    // or was interrupted, so it never opened its terminal either.
    let unprepared = session.repo != GENERAL && session.base_sha.is_empty();
    if let Some(status) = ready_worktree(state, id, &mut session).await? {
        return Ok(status);
    }
    if joining && unprepared && state.agents.terminals.list(id).is_empty() {
        crate::terminal::open(state, &session)?;
    }
    set_status(state, id, AgentStatus::Running);

    let mcp_url = format!(
        "{}/mcp/{id}/{}",
        state.agents.base_url,
        state.agents.secret(id)
    );
    let mut starting_pr = session_pr(state, &session).await;
    let prs = state.db.associated_prs(id)?;
    let prs = still_open(state, &session, starting_pr.as_mut(), prs)?;
    let notes: Vec<_> = [
        (session.kind == SessionKind::AutoReview).then(|| crate::auto_review::NOTE.to_owned()),
        prs_note(&session),
        starting_pr.as_ref().map(|pr| pr_note(pr, &prs)),
        landed_note(&session, &prs),
        joining.then(|| TERMINAL_ONLY_NOTE.to_owned()),
        terminals_note(state, id),
        Some(images_note()),
        handoff_note(&session),
    ]
    .into_iter()
    .flatten()
    .collect();
    let attached = crate::attachments::note(&state.agents.attachments, id, &attachments);
    let sink = TurnSink::new(state, id, &session.repo);
    let turn = Turn {
        prompt: &prompt,
        images: &images,
        attached: attached.as_deref(),
        mode: &mode,
        model,
        mcp_url: &mcp_url,
        notes: &notes,
    };
    state
        .agents
        .backend(session.backend)
        .turn(state, &session, turn, sink)
        .await
}

/// What a backend's turn feeds its output into: the session's transcript
/// and the bookkeeping that goes with it.
pub struct TurnSink<'a> {
    state: &'a State,
    id: &'a str,
    repo: &'a str,
    /// Whether the turn ended, and successfully.
    ended: Option<bool>,
    /// The cost already added to the session's.
    billed: f64,
    /// Whether the last event shown ended the turn.
    last_was_end: bool,
    /// The session's worktree, looked up when text first needs it; `None`
    /// inside when the session's row is gone.
    worktree: OnceCell<Option<String>>,
    prs: OpenedPrs,
}

impl<'a> TurnSink<'a> {
    pub fn new(state: &'a State, id: &'a str, repo: &'a str) -> TurnSink<'a> {
        TurnSink {
            state,
            id,
            repo,
            ended: None,
            billed: 0.0,
            last_was_end: false,
            worktree: OnceCell::new(),
            prs: OpenedPrs::default(),
        }
    }

    /// The session's worktree, where assistant text's relative paths
    /// resolve.
    fn worktree(&self) -> Option<&str> {
        self.worktree
            .get_or_init(|| {
                self.state
                    .db
                    .agent(self.id)
                    .ok()
                    .flatten()
                    .map(|s| s.worktree)
            })
            .as_deref()
    }

    /// The backend created (or resumed) its session, which later turns
    /// resume by `backend_session_id`, with `model` if it's known.
    pub fn started(&mut self, backend_session_id: &str, model: Option<String>) -> Result<()> {
        self.state
            .db
            .set_backend_session(self.id, backend_session_id)?;
        // The window is only known once a turn's result reports it; the
        // model's name doesn't tell, since Claude Code leaves `[1m]` off
        // it.
        if let Some(model) = model {
            self.state.db.set_agent_model(self.id, &model)?;
            emit(self.state, self.id, AgentEventKind::Model(model))?;
        }
        Ok(())
    }

    /// The backend listed the commands a prompt can start with.
    pub fn commands(&mut self, backend: AgentBackend, names: &[String]) -> Result<()> {
        self.state
            .db
            .set_slash_commands(self.id, self.repo, backend, names, now())
    }

    /// Stores `kind` in the transcript the way a turn's events are kept:
    /// images into the database, usage into the session's row, costs
    /// billed and repeated turn ends suppressed.
    pub fn event(&mut self, mut kind: AgentEventKind) -> Result<()> {
        let worktree = match kind {
            AgentEventKind::Text(_) => self.worktree(),
            _ => None,
        };
        store_images(self.state, self.id, worktree, &mut kind)?;
        // A background task that finishes wakes the agent up again, even
        // for a message that only reports usage. A result's window and
        // end don't, and neither does the task's own start or end: the
        // agent's answer to it follows. A permission request still
        // waiting keeps its status.
        let wakes = !kind.is_task()
            && !matches!(
                kind,
                AgentEventKind::TurnEnded { .. } | AgentEventKind::Usage { tokens: None, .. }
            );
        if wakes {
            let woken = self.state.agents.with_live(self.id, |l| {
                let woken = std::mem::take(&mut l.background);
                (woken, l.pending.is_empty())
            });
            if woken == (true, true) {
                set_status(self.state, self.id, AgentStatus::Running);
            }
        }
        if let AgentEventKind::Usage { tokens, window } = kind {
            return record_usage(self.state, self.id, tokens, window);
        }
        if let AgentEventKind::TurnEnded { error, cost } = &kind {
            // A process can report several results: one more for each
            // background task that finishes after the answer.
            if let Some(cost) = cost {
                self.bill(*cost)?;
            }
            let repeat = self.ended == Some(true) && self.last_was_end && error.is_none();
            self.ended = Some(error.is_none());
            if repeat {
                return Ok(());
            }
        }
        // A task's end between two results doesn't make the second one
        // a new answer.
        if !kind.is_task() {
            self.last_was_end = matches!(kind, AgentEventKind::TurnEnded { .. });
        }
        let opened = self.prs.see(self.repo, &kind);
        emit(self.state, self.id, kind)?;
        record_prs(self.state, self.id, &opened)
    }

    /// The agent answered, but its process goes on running for a
    /// background task. Its next event shows it working again. A
    /// permission request waiting meanwhile, e.g. from a subagent in the
    /// background, keeps its status until it's answered.
    pub fn background(&mut self) {
        if self.ended != Some(true) {
            return;
        }
        let show = self.state.agents.with_live(self.id, |l| {
            let started = !std::mem::replace(&mut l.background, true);
            started && l.pending.is_empty()
        });
        if show {
            set_status(self.state, self.id, AgentStatus::Background);
        }
    }

    /// The agent got a hint and works on: whether the turn ended is up
    /// to its next result, even when it answered already.
    pub fn resumed(&mut self) {
        self.ended = None;
    }

    /// Adds what the turn's process has cost since it was last billed to
    /// the session's cost; `total` is the process's total so far. A total
    /// below what's billed already takes nothing back.
    pub fn bill(&mut self, total: f64) -> Result<()> {
        if total > self.billed {
            self.state.db.add_agent_cost(self.id, total - self.billed)?;
            self.billed = total;
        }
        Ok(())
    }

    /// How the turn went once the backend's output is done: `unfinished`
    /// explains a turn that never reported an end.
    pub fn finish(self, unfinished: impl FnOnce() -> String) -> Result<AgentStatus> {
        let interrupted =
            self.state.agents.interrupted(self.id) || self.state.shutdown.is_cancelled();
        Ok(match self.ended {
            Some(true) => AgentStatus::Idle,
            Some(false) => AgentStatus::Failed,
            None if interrupted => {
                emit(
                    self.state,
                    self.id,
                    AgentEventKind::TurnEnded {
                        error: Some("interrupted".into()),
                        cost: None,
                    },
                )?;
                AgentStatus::Interrupted
            }
            None => {
                emit(self.state, self.id, AgentEventKind::Error(unfinished()))?;
                AgentStatus::Failed
            }
        })
    }
}

/// The PRs that GitHub URLs in `text` point to.
fn pr_urls(text: &str) -> Vec<PrKey> {
    text.match_indices("https://github.com/")
        .filter_map(|(i, prefix)| {
            let mut parts = text[i + prefix.len()..].splitn(4, '/');
            let (owner, name) = (parts.next()?, parts.next()?);
            if parts.next()? != "pull" || owner.is_empty() || name.is_empty() {
                return None;
            }
            let rest = parts.next()?;
            let digits = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            Some(PrKey {
                repo: format!("{owner}/{name}"),
                number: rest[..digits].parse().ok()?,
            })
        })
        .collect()
}

/// Picks out the PRs a session opens from its transcript's events: those
/// that wrapping up opened, and those whose URL a `gh pr create` in Bash
/// printed.
#[derive(Default)]
pub struct OpenedPrs {
    /// The tool uses that run `gh pr create`, until their results come.
    creating: std::collections::HashSet<String>,
}

impl OpenedPrs {
    /// The PRs that `kind` shows were opened in a session in `repo`.
    pub fn see(&mut self, repo: &str, kind: &AgentEventKind) -> Vec<PrKey> {
        match kind {
            AgentEventKind::ToolUse {
                id, name, input, ..
            } if name == "Bash" => {
                let command = serde_json::from_str::<Value>(input)
                    .ok()
                    .and_then(|v| v["command"].as_str().map(str::to_owned))
                    .unwrap_or_default();
                if command.contains("gh pr create") {
                    self.creating.insert(id.clone());
                }
                Vec::new()
            }
            AgentEventKind::ToolResult {
                id,
                content,
                is_error,
                ..
            } if self.creating.remove(id) && !is_error => {
                let mut prs = pr_urls(content);
                prs.dedup();
                prs
            }
            AgentEventKind::Landed(landed) => landed
                .prs()
                .into_iter()
                .map(|pr| PrKey {
                    repo: repo.to_owned(),
                    number: pr.number,
                })
                .collect(),
            _ => Vec::new(),
        }
    }
}

/// Records that the session opened `prs`, which are open.
fn record_prs(state: &State, id: &str, prs: &[PrKey]) -> Result<()> {
    if prs.is_empty() {
        return Ok(());
    }
    for key in prs {
        state.db.add_agent_pr(id, key, "OPEN")?;
    }
    // The next poll fills in the titles right away.
    state.poke.notify_one();
    state.send(ServerEvent::AgentsChanged);
    Ok(())
}

/// Stores an image of session `id`'s transcript and returns its new id.
pub fn store_image(state: &State, id: &str, mime: &str, data: &[u8]) -> Result<String> {
    let image = uuid();
    state.db.add_agent_image(id, &image, mime, data)?;
    Ok(image)
}

/// The largest image `read_image` reads.
const MAX_IMAGE: u64 = 20 << 20;

/// The MIME type of an image in a format browsers show, from its first
/// bytes.
pub fn image_mime(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF8") {
        Some("image/gif")
    } else if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Reads the image at `path`, relative to `worktree` unless `path` is
/// absolute, as `show_image` does: at most `MAX_IMAGE` bytes and a PNG,
/// JPEG, GIF or WebP.
pub fn read_image(worktree: &str, path: &str) -> Result<(&'static str, Vec<u8>)> {
    let path = Path::new(worktree).join(path);
    let size = std::fs::metadata(&path)
        .with_context(|| format!("Can't read {}", path.display()))?
        .len();
    if size > MAX_IMAGE {
        bail!("{} is larger than {} MB.", path.display(), MAX_IMAGE >> 20);
    }
    let data = std::fs::read(&path).with_context(|| format!("Can't read {}", path.display()))?;
    let mime = image_mime(&data)
        .with_context(|| format!("{} isn't a PNG, JPEG, GIF or WebP image.", path.display()))?;
    Ok((mime, data))
}

/// Whether `dest` names a URL rather than a local file, by having a
/// `scheme:` prefix.
fn has_url_scheme(dest: &str) -> bool {
    let Some(colon) = dest.find(':') else {
        return false;
    };
    let scheme = &dest[..colon];
    !scheme.is_empty()
        && scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// The byte range of `dest` itself within `slice`, the source of one
/// image, when `dest` appears there literally after a `](`, bare or
/// inside `<>`. Escaped or reference-style destinations don't appear
/// literally, so they aren't found and the image is left alone.
fn image_dest_span(slice: &str, dest: &str) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(open) = slice[from..].find("](") {
        let mut start = from + open + 2;
        while matches!(slice.as_bytes().get(start), Some(b' ' | b'\t' | b'\n')) {
            start += 1;
        }
        if let Some(after) = slice[start..]
            .strip_prefix('<')
            .and_then(|s| s.strip_prefix(dest))
            && after.starts_with('>')
        {
            return Some((start + 1, start + 1 + dest.len()));
        }
        if slice[start..].starts_with(dest)
            && matches!(
                slice.as_bytes().get(start + dest.len()),
                None | Some(b')' | b' ' | b'\t' | b'\n' | b'"' | b'\'')
            )
        {
            return Some((start, start + dest.len()));
        }
        from = start;
    }
    None
}

/// `text` with its Markdown images' local-file destinations replaced by
/// the URLs `store` gives them. A destination is a candidate when it
/// isn't empty, has no URL scheme and doesn't already point at
/// `/api/`; it's rewritten only when it appears in `text` literally and
/// `store` accepts it. Everything else stays byte-identical.
fn capture_markdown_images(text: &str, mut store: impl FnMut(&str) -> Option<String>) -> String {
    let options = pulldown_cmark::Options::ENABLE_TABLES
        | pulldown_cmark::Options::ENABLE_STRIKETHROUGH
        | pulldown_cmark::Options::ENABLE_TASKLISTS
        | pulldown_cmark::Options::ENABLE_FOOTNOTES
        | pulldown_cmark::Options::ENABLE_GFM;
    let mut edits = Vec::new();
    for (event, range) in pulldown_cmark::Parser::new_ext(text, options).into_offset_iter() {
        let pulldown_cmark::Event::Start(pulldown_cmark::Tag::Image { dest_url, .. }) = event
        else {
            continue;
        };
        let dest: &str = dest_url.as_ref();
        if dest.is_empty() || dest.starts_with("/api/") || has_url_scheme(dest) {
            continue;
        }
        let Some((start, end)) = image_dest_span(&text[range.clone()], dest) else {
            continue;
        };
        if let Some(url) = store(dest) {
            edits.push((range.start + start..range.start + end, url));
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (range, url) in edits {
        out += &text[at..range.start];
        out += &url;
        at = range.end;
    }
    out += &text[at..];
    out
}

/// Keeps an event's images out of the transcript's text. A tool result's
/// `data:` URLs are moved into the database, which the event then lists
/// by id; ones that don't decode are dropped. Assistant text's Markdown
/// images whose destinations are files readable by `read_image` — under
/// `worktree` or absolute — are stored the same way and their
/// destinations rewritten to the `/api/images/` URLs the page loads;
/// anything else stays as written.
fn store_images(
    state: &State,
    id: &str,
    worktree: Option<&str>,
    kind: &mut AgentEventKind,
) -> Result<()> {
    match kind {
        AgentEventKind::ToolResult { images, .. } => {
            let mut stored = Vec::new();
            for url in images.drain(..) {
                let Some((mime, data)) = url
                    .strip_prefix("data:")
                    .and_then(|u| u.split_once(";base64,"))
                else {
                    continue;
                };
                let Ok(data) = base64::engine::general_purpose::STANDARD.decode(data) else {
                    continue;
                };
                stored.push(store_image(state, id, mime, &data)?);
            }
            *images = stored;
        }
        AgentEventKind::Text(text) => {
            if let Some(worktree) = worktree {
                *text = capture_markdown_images(text, |dest| {
                    let (mime, data) = read_image(worktree, dest).ok()?;
                    let image = store_image(state, id, mime, &data).ok()?;
                    Some(format!("/api/images/{image}"))
                });
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use grenadine_core::api::{Stack, Version, VersionKind};
    use serde_json::json;

    use super::*;

    #[test]
    fn only_cgroups_below_a_user_manager_name_it() {
        let manager = Some("/user.slice/user-1000.slice/user@1000.service");
        // A service or scope the manager started, and a session's shell.
        assert_eq!(
            user_manager_cgroup(
                "0::/user.slice/user-1000.slice/user@1000.service/app.slice/grenadine.service\n"
            ),
            manager
        );
        assert_eq!(
            user_manager_cgroup(
                "0::/user.slice/user-1000.slice/user@1000.service/tmux-spawn-1.scope\n"
            ),
            manager
        );
        // A login session is beside the manager, and so is the system's.
        assert_eq!(
            user_manager_cgroup("0::/user.slice/user-1000.slice/session-3.scope\n"),
            None
        );
        assert_eq!(
            user_manager_cgroup("0::/system.slice/grenadine.service\n"),
            None
        );
        assert_eq!(user_manager_cgroup(""), None);
    }

    #[test]
    fn uuids() {
        let id = uuid();
        assert!(valid_id(&id), "{id}");
        assert_eq!(&id[14..15], "4");
        assert_ne!(id, uuid());
        assert!(!valid_id("../../etc"));
    }

    /// Prompts carry the backend's mode names as strings; a message
    /// without one is rejected.
    #[test]
    fn permission_modes() {
        let msg: grenadine_core::api::AgentMessage =
            serde_json::from_str(r#"{"prompt":"hi","permission_mode":"auto"}"#).unwrap();
        assert_eq!(msg.permission_mode.as_str(), "auto");
        assert_eq!(serde_json::to_value(&msg.permission_mode).unwrap(), "auto");
        assert!(
            serde_json::from_str::<grenadine_core::api::AgentMessage>(r#"{"prompt":"hi"}"#)
                .is_err()
        );
    }

    #[test]
    fn titles() {
        assert_eq!(title("\n  Fix the bug  \nin detail"), "Fix the bug");
        assert_eq!(title(&"é".repeat(100)), format!("{}…", "é".repeat(80)));
        assert_eq!(title(""), "");
    }

    /// A test state with no repositories and a claude that isn't there;
    /// sessions start in `GENERAL` with a plain directory.
    fn state_without_repos(dir: &std::path::Path) -> Arc<State> {
        crate::sync::test_state_with_agents(
            BTreeMap::new(),
            dir.join("claude"),
            "devin".into(),
            dir.join("worktrees"),
        )
    }

    /// Two starts with the same draft return the first one's session and
    /// create only one, even when the first claims an upload while the
    /// second starts; a different draft, or none, starts one each.
    #[tokio::test]
    async fn a_draft_starts_one_session() {
        let dir = tempfile::tempdir().unwrap();
        let state = state_without_repos(dir.path());
        let bytes = futures::stream::iter([Ok::<_, std::io::Error>(axum::body::Bytes::from("a"))]);
        let up = crate::attachments::store(state.agents.uploads(), "a.log", bytes)
            .await
            .unwrap()
            .unwrap();
        let req = |draft: Option<&str>, attachments: Vec<String>| NewAgent {
            terminal_only: false,
            draft: draft.map(str::to_owned),
            backend: AgentBackend::Claude,
            repo: GENERAL.into(),
            pr: None,
            prompt: "hi".into(),
            permission_mode: PermissionMode::from("auto"),
            model: None,
            images: Vec::new(),
            attachments,
        };
        let (a, b) = tokio::join!(
            create(&state, req(Some("d1"), vec![up.id.clone()])),
            create(&state, req(Some("d1"), vec![up.id.clone()])),
        );
        let (a, b) = (a.unwrap(), b.unwrap());
        assert_eq!(a.id, b.id);
        assert_eq!(a.draft.as_deref(), Some("d1"));
        assert_eq!(state.db.agents().unwrap().len(), 1);
        assert!(state.agents.attachments().join(&a.id).join(&up.id).is_dir());
        // The first turn makes the general session's directory.
        let dir = state.agents.worktrees.join(GENERAL);
        for _ in 0..100 {
            if dir.is_dir() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(std::fs::read_dir(dir).unwrap().count(), 1);

        let c = create(&state, req(Some("d2"), Vec::new())).await.unwrap();
        let d = create(&state, req(None, Vec::new())).await.unwrap();
        assert_ne!(a.id, c.id);
        assert_ne!(a.id, d.id);
        assert_eq!(c.draft.as_deref(), Some("d2"));
        assert_eq!(d.draft, None);
        assert_eq!(state.db.agents().unwrap().len(), 3);
    }

    /// A fake claude that ends its turn right away.
    const CLAUDE_OK: &str = r#"#!/bin/sh
echo '{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"ok"}'
"#;

    pub(crate) fn new_repo_session() -> NewAgent {
        NewAgent {
            terminal_only: false,
            backend: AgentBackend::Claude,
            repo: "owner/name".into(),
            pr: None,
            prompt: "hi".into(),
            permission_mode: PermissionMode::from("auto"),
            model: None,
            images: Vec::new(),
            attachments: Vec::new(),
            draft: None,
        }
    }

    /// The session's row is there before its worktree is: `create`
    /// doesn't wait for the fetch, the first turn does.
    #[tokio::test]
    async fn a_repo_session_creates_its_worktree_in_the_first_turn() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_claude(&fx, dir.path(), CLAUDE_OK);
        let cloned = state.repos["owner/name"].clone();
        let _held = cloned.git_lock.lock().await;
        let session = create(&state, new_repo_session()).await.unwrap();
        assert_eq!(session.status, AgentStatus::Creating);
        assert!(session.base_sha.is_empty());
        assert!(!std::path::Path::new(&session.worktree).exists());
        drop(_held);
        wait_for_turns(&state, &session.id, 1).await;
        let done = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(done.status, AgentStatus::Idle);
        assert!(!done.base_sha.is_empty());
        assert!(std::path::Path::new(&done.worktree).join(".git").exists());
    }

    /// A delete that lands while the worktree is being created still
    /// removes everything once it gets the lock.
    #[tokio::test]
    async fn delete_during_creation_leaves_nothing_behind() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_claude(&fx, dir.path(), CLAUDE_OK);
        let cloned = state.repos["owner/name"].clone();
        let held = cloned.git_lock.lock().await;
        let session = create(&state, new_repo_session()).await.unwrap();
        let worktree = session.worktree.clone();
        let branch = session.branch.clone();
        let deleter = tokio::spawn({
            let state = state.clone();
            let id = session.id.clone();
            async move { delete(&state, &id).await }
        });
        // Give delete the moment to reach the lock.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        drop(held);
        assert!(deleter.await.unwrap().unwrap());
        assert!(state.db.agent(&session.id).unwrap().is_none());
        assert!(!std::path::Path::new(&worktree).exists());
        assert_eq!(
            crate::git::tests::run(&fx.clone.path, &["branch", "--list", &branch]),
            ""
        );
    }

    /// A delete that lands while `git worktree add` is running waits for
    /// it to finish rather than stopping it halfway, which would leave
    /// its ref locks behind.
    #[tokio::test]
    async fn delete_during_worktree_add_lets_it_finish() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_claude(&fx, dir.path(), CLAUDE_OK);
        // `git worktree add` checks files out with a `reset` child whose
        // cwd is the new worktree; a smudge filter on one file marks
        // that it started and then sleeps, so the delete lands while the
        // add is in flight.
        let started = dir.path().join("started");
        let done = dir.path().join("done");
        let smudge = format!(
            "touch {}; sleep 1; touch {}",
            started.display(),
            done.display()
        );
        crate::git::tests::run(&fx.upstream, &["config", "filter.slow.smudge", &smudge]);
        crate::git::tests::run(&fx.upstream, &["config", "filter.slow.clean", "cat"]);
        crate::git::tests::commit(&fx.upstream, ".gitattributes", "*.big filter=slow\n");
        crate::git::tests::commit(&fx.upstream, "f.big", "data\n");
        crate::git::tests::run(
            &fx.clone.path,
            &["fetch", "-q", fx.upstream.to_str().unwrap(), "main"],
        );
        crate::git::tests::run(&fx.clone.path, &["config", "filter.slow.smudge", &smudge]);
        crate::git::tests::run(&fx.clone.path, &["config", "filter.slow.clean", "cat"]);
        let session = create(&state, new_repo_session()).await.unwrap();
        let worktree = session.worktree.clone();
        let branch = session.branch.clone();
        for _ in 0..500 {
            if started.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(started.exists(), "the smudge filter never ran");
        assert!(delete(&state, &session.id).await.unwrap());
        assert!(done.exists(), "the worktree add was stopped halfway");
        assert!(state.db.agent(&session.id).unwrap().is_none());
        assert!(!Path::new(&worktree).exists());
        assert_eq!(
            crate::git::tests::run(&fx.clone.path, &["branch", "--list", &branch]),
            ""
        );
        fn find_locks(dir: &Path, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    find_locks(&p, out);
                } else if e.file_name().to_string_lossy().ends_with(".lock") {
                    out.push(p);
                }
            }
        }
        let mut locks = Vec::new();
        find_locks(&fx.clone.path.join(".git/refs"), &mut locks);
        let packed = fx.clone.path.join(".git/packed-refs.lock");
        if packed.exists() {
            locks.push(packed);
        }
        assert!(locks.is_empty(), "stale ref locks: {locks:?}");
    }

    /// A worktree creation that fails fails the turn; the next prompt
    /// tries again.
    #[tokio::test]
    async fn a_failed_creation_retries_with_the_next_prompt() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_claude(&fx, dir.path(), CLAUDE_OK);
        // A file where the worktree's parent directory goes makes the
        // creation fail.
        let worktrees = dir.path().join("worktrees");
        std::fs::create_dir_all(&worktrees).unwrap();
        let blocker = worktrees.join("owner");
        std::fs::write(&blocker, "x").unwrap();
        let session = create(&state, new_repo_session()).await.unwrap();
        wait_for_turns(&state, &session.id, 1).await;
        let failed = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(failed.status, AgentStatus::Failed);
        assert!(failed.base_sha.is_empty());
        let events = state.db.agent_events(&session.id).unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e.kind, AgentEventKind::Error(_)))
        );

        std::fs::remove_file(&blocker).unwrap();
        send(
            &state,
            &session.id,
            "again".into(),
            PermissionMode::from("auto"),
            None,
        );
        wait_for_turns(&state, &session.id, 2).await;
        let done = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(done.status, AgentStatus::Idle);
        assert!(!done.base_sha.is_empty());
        assert!(std::path::Path::new(&done.worktree).join(".git").exists());
    }

    /// A session left `Creating` when the server stopped comes back
    /// interrupted; its next prompt builds the worktree.
    #[tokio::test]
    async fn a_creation_interrupted_comes_back_on_the_next_prompt() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_claude(&fx, dir.path(), CLAUDE_OK);
        let cloned = state.repos["owner/name"].clone();
        let held = cloned.git_lock.lock().await;
        let session = create(&state, new_repo_session()).await.unwrap();
        // The queued prompt dies with the server, as does `Creating`.
        interrupt(&state, &session.id);
        state.db.interrupt_agents().unwrap();
        assert_eq!(
            state.db.agent(&session.id).unwrap().unwrap().status,
            AgentStatus::Interrupted
        );
        drop(held);
        send(
            &state,
            &session.id,
            "go on".into(),
            PermissionMode::from("auto"),
            None,
        );
        wait_for_turns(&state, &session.id, 1).await;
        let done = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(done.status, AgentStatus::Idle);
        assert!(!done.base_sha.is_empty());
        assert!(std::path::Path::new(&done.worktree).join(".git").exists());
    }

    /// A state whose agents run `script` as claude, with the git fixture's
    /// clone configured.
    pub(crate) fn state_with_claude(
        fx: &crate::git::tests::Fixture,
        dir: &std::path::Path,
        script: &str,
    ) -> Arc<State> {
        let claude = dir.join("claude");
        crate::test_util::write_executable(&claude, script);
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        crate::sync::test_state_with_agents(
            [(fx.clone.slug.clone(), cloned)].into_iter().collect(),
            claude,
            "devin".into(),
            dir.join("worktrees"),
        )
    }

    /// Waits until the session has finished `turns` turns and is no longer
    /// running.
    async fn wait_for_turns(state: &State, id: &str, turns: usize) -> Vec<AgentEventKind> {
        for _ in 0..300 {
            let events: Vec<_> = state
                .db
                .agent_events(id)
                .unwrap()
                .into_iter()
                .map(|e| e.kind)
                .collect();
            let ended = events
                .iter()
                .filter(|e| {
                    matches!(
                        e,
                        AgentEventKind::TurnEnded { .. } | AgentEventKind::Error(_)
                    )
                })
                .count();
            let running = state.agents.with_live(id, |l| l.running);
            if ended >= turns && !running {
                return events;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the session didn't finish {turns} turns");
    }

    /// A prompt's images go to claude as content blocks of a stream-json
    /// message, stay for the transcript and go with the session.
    #[tokio::test]
    async fn sends_images() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> {log}
head -n 1 >> {log}
echo '{{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
"#,
            log = log.display()
        );
        let state = state_with_claude(&fx, dir.path(), &script);
        let session = start(&state, "plain text").await;
        let id = &session.id;
        std::fs::remove_file(&log).unwrap();

        let png = PromptImage {
            media_type: "image/png".into(),
            data: "iVBORw0K".into(),
        };
        assert_eq!(check_images(std::slice::from_ref(&png)), None);
        let bmp = PromptImage {
            media_type: "image/bmp".into(),
            ..png.clone()
        };
        assert!(check_images(&[bmp]).is_some());
        let names = save_images(&state, id, &[png]).await.unwrap();
        send_with_files(
            &state,
            id,
            "what's this?".into(),
            names.clone(),
            Vec::new(),
            PermissionMode::from("auto"),
            None,
            false,
        );
        let events = wait_for_turns(&state, id, 2).await;
        assert!(
            events.contains(&AgentEventKind::Images(names.clone())),
            "{events:?}"
        );

        let log = std::fs::read_to_string(&log).unwrap();
        // The notes in --append-system-prompt carry newlines of their
        // own; the input message is the log's last line.
        let args = log.lines().next().unwrap();
        let input = log.lines().last().unwrap();
        assert!(args.contains("--input-format stream-json"), "{args}");
        let message: Value = serde_json::from_str(input).unwrap();
        assert_eq!(
            message["message"]["content"],
            json!([
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0K"}},
                {"type": "text", "text": "what's this?"},
            ])
        );

        let (file, media_type) = image_file(&state, id, &names[0]).unwrap();
        assert_eq!(media_type, "image/png");
        assert_eq!(
            std::fs::read(&file).unwrap(),
            [0x89, b'P', b'N', b'G', b'\r', b'\n']
        );
        assert!(image_file(&state, id, "../../etc/passwd").is_none());
        assert!(delete(&state, id).await.unwrap());
        assert!(!file.exists());
    }

    /// A prompt's attached files move to the session's attachments, which
    /// claude may read, and it's told where they are in the prompt. They
    /// stay for the transcript and go with the session.
    #[tokio::test]
    async fn sends_attachments() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> {log}
head -n 1 >> {log}
echo '{{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
"#,
            log = log.display()
        );
        let state = state_with_claude(&fx, dir.path(), &script);
        let session = start(&state, "plain text").await;
        let id = &session.id;
        let first = std::fs::read_to_string(&log).unwrap();
        // Without attachments yet, claude may still read the session's
        // own attachments, which a hint can bring mid-turn, and nothing
        // else beyond its own directory.
        let rule = format!(
            "--allowedTools Read(/{}/**)",
            state.agents.attachments().join(id).display()
        );
        assert!(first.contains(&rule), "{first}");
        assert_eq!(first.matches("Read(/").count(), 1, "{first}");
        std::fs::remove_file(&log).unwrap();

        let bytes = futures::stream::iter([Ok::<_, std::io::Error>(
            axum::body::Bytes::from_static(b"%PDF-1.4"),
        )]);
        let up = crate::attachments::store(state.agents.uploads(), "report.pdf", bytes)
            .await
            .unwrap()
            .unwrap();
        let files = crate::attachments::claim(
            state.agents.uploads(),
            state.agents.attachments(),
            id,
            std::slice::from_ref(&up.id),
        )
        .await
        .unwrap();
        send_with_files(
            &state,
            id,
            "summarize it".into(),
            Vec::new(),
            files.clone(),
            PermissionMode::from("auto"),
            None,
            false,
        );
        let events = wait_for_turns(&state, id, 2).await;
        assert!(
            events.contains(&AgentEventKind::Attachments(files.clone())),
            "{events:?}"
        );

        // The notes in --append-system-prompt carry newlines of their
        // own, so the arguments span lines up to the input message.
        let log = std::fs::read_to_string(&log).unwrap();
        let dir = state.agents.attachments().join(id);
        // Reading them doesn't ask; changing them still does.
        assert!(
            log.contains(&format!("--allowedTools Read(/{}/**)", dir.display())),
            "{log}"
        );
        assert!(!log.contains("--add-dir"), "{log}");
        let message: Value = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        let path = dir.join(&up.id).join("report.pdf");
        assert_eq!(
            message["message"]["content"],
            json!([
                {"type": "text", "text": format!(
                    "The user attached these files to this message. Read them with your \
                     tools as needed:\n- {} (8 B)",
                    path.display()
                )},
                {"type": "text", "text": "summarize it"},
            ])
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"%PDF-1.4");
        assert!(delete(&state, id).await.unwrap());
        assert!(!dir.exists());
    }

    /// Reads the prompt's text from the stream-json message on stdin into
    /// `$prompt`, for fake claudes in shell. Escaped quotes are
    /// unescaped; newlines stay escaped, so match single-line text.
    const READ_PROMPT: &str = r#"prompt=$(head -n 1 | sed -n 's/.*"text":"\(\(\\.\|[^\\"]\)*\)".*/\1/p' | sed 's/\\"/"/g')"#;

    /// A terminal-only session gets its worktree and a terminal but no
    /// turn. Its first prompt titles it and starts the agent there, told
    /// that the user worked in it first; later turns resume as usual.
    #[tokio::test]
    async fn a_terminal_only_session_starts_its_agent_with_its_first_prompt() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let script = format!(
            r#"#!/bin/sh
{READ_PROMPT}
echo "$* | $prompt" >> {log}
echo '{{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
"#,
            log = log.display()
        );
        let mut state = state_with_claude(&fx, dir.path(), &script);
        Arc::get_mut(&mut state).unwrap().agents.terminals =
            crate::terminal::Terminals::new("/bin/sh".into());
        let session = create(
            &state,
            NewAgent {
                prompt: String::new(),
                terminal_only: true,
                ..new_repo_session()
            },
        )
        .await
        .unwrap();
        let id = &session.id;
        assert_eq!(session.title, "Terminal session");
        assert!(session.terminal_only);
        let transcript = wait_for_turns(&state, id, 0).await;
        assert_eq!(transcript, [AgentEventKind::TerminalOnly]);
        let ready = state.db.agent(id).unwrap().unwrap();
        assert_eq!(ready.status, AgentStatus::Idle);
        assert!(!ready.base_sha.is_empty());
        assert!(std::path::Path::new(&ready.worktree).join(".git").exists());
        assert_eq!(state.agents.terminals.list(id).len(), 1);
        assert!(!log.exists());

        state
            .db
            .set_repo_settings(
                "owner/name",
                &grenadine_core::api::RepoSettings {
                    session_skill: Some("foo".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        // A prompt the server writes, as a wrap-up's, starts the agent but
        // doesn't name the session or get the skill.
        send(
            &state,
            id,
            "Wrap up".into(),
            PermissionMode::from("auto"),
            None,
        );
        let transcript = wait_for_turns(&state, id, 1).await;
        assert_eq!(transcript[1], AgentEventKind::Prompt("Wrap up".into()));
        assert_eq!(
            state.db.agent(id).unwrap().unwrap().title,
            "Terminal session"
        );

        // The user's first prompt gets the repository's session skill, as
        // the New form gives one, and names the session.
        let user = |prompt: &str| {
            send_with_files(
                &state,
                id,
                prompt.into(),
                Vec::new(),
                Vec::new(),
                PermissionMode::from("auto"),
                None,
                false,
            )
        };
        user("Fix the build\nIt's red.");
        let transcript = wait_for_turns(&state, id, 2).await;
        assert!(
            transcript.contains(&AgentEventKind::Prompt(
                "/foo Fix the build\nIt's red.".into()
            )),
            "{transcript:?}"
        );
        assert_eq!(
            state.db.agent(id).unwrap().unwrap().title,
            "/foo Fix the build"
        );
        user("again");
        let transcript = wait_for_turns(&state, id, 3).await;
        assert!(
            transcript.contains(&AgentEventKind::Prompt("again".into())),
            "{transcript:?}"
        );
        assert_eq!(
            state.db.agent(id).unwrap().unwrap().title,
            "/foo Fix the build"
        );

        // Only the agent's first turn is told how the session started.
        let log = std::fs::read_to_string(&log).unwrap();
        let first = log
            .split("\n-p ")
            .find(|c| c.contains(&format!("--session-id {id} ")))
            .unwrap_or_else(|| panic!("{log}"));
        assert!(first.trim_end().ends_with(" | Wrap up"), "{log}");
        assert!(
            first.contains("This session started without an agent"),
            "{log}"
        );
        let resumed: Vec<_> = log
            .split("\n-p ")
            .filter(|c| c.contains(&format!("--resume {id} ")))
            .collect();
        assert_eq!(resumed.len(), 2, "{log}");
        assert!(resumed[1].trim_end().ends_with(" | again"), "{log}");
        assert!(
            resumed
                .iter()
                .all(|c| !c.contains("started without an agent")),
            "{log}"
        );
        state.agents.terminals.close_all(id).await;
    }

    /// A terminal-only session whose worktree build failed gets its
    /// terminal from the first prompt's turn, which builds the worktree.
    #[tokio::test]
    async fn a_terminal_only_session_whose_build_failed_opens_its_terminal_later() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let mut state = state_with_claude(&fx, dir.path(), CLAUDE_OK);
        Arc::get_mut(&mut state).unwrap().agents.terminals =
            crate::terminal::Terminals::new("/bin/sh".into());
        let session = create(
            &state,
            NewAgent {
                prompt: String::new(),
                terminal_only: true,
                ..new_repo_session()
            },
        )
        .await
        .unwrap();
        let id = &session.id;
        wait_for_turns(&state, id, 0).await;
        // As if the build had failed: no worktree base and no terminal.
        state.agents.terminals.close_all(id).await;
        state.db.set_agent_base(id, "").unwrap();

        send(&state, id, "go".into(), PermissionMode::from("auto"), None);
        wait_for_turns(&state, id, 1).await;
        assert!(!state.db.agent(id).unwrap().unwrap().base_sha.is_empty());
        assert_eq!(state.agents.terminals.list(id).len(), 1);

        // Later turns don't open more.
        state.agents.terminals.close_all(id).await;
        send(
            &state,
            id,
            "again".into(),
            PermissionMode::from("auto"),
            None,
        );
        wait_for_turns(&state, id, 2).await;
        assert!(state.agents.terminals.list(id).is_empty());
    }

    /// An interrupt doesn't stop a terminal-only session's worktree
    /// build that's under way, so the session still gets its terminal.
    #[tokio::test]
    async fn a_terminal_only_session_interrupted_while_building_opens_its_terminal() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let mut state = state_with_claude(&fx, dir.path(), CLAUDE_OK);
        Arc::get_mut(&mut state).unwrap().agents.terminals =
            crate::terminal::Terminals::new("/bin/sh".into());
        let cloned = state.repos["owner/name"].clone();
        let held = cloned.git_lock.lock().await;
        let session = create(
            &state,
            NewAgent {
                prompt: String::new(),
                terminal_only: true,
                ..new_repo_session()
            },
        )
        .await
        .unwrap();
        let id = &session.id;
        for _ in 0..500 {
            // The build waits for the held lock once its turn runs.
            if state.agents.with_live(id, |l| l.turn.is_some()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        interrupt(&state, id);
        drop(held);
        for _ in 0..500 {
            if !is_busy(&state, id) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let done = state.db.agent(id).unwrap().unwrap();
        assert_eq!(done.status, AgentStatus::Interrupted);
        assert!(!done.base_sha.is_empty());
        assert_eq!(state.agents.terminals.list(id).len(), 1);
        state.agents.terminals.close_all(id).await;
    }

    /// A terminal-only start can't carry a prompt, which nothing would
    /// send.
    #[tokio::test]
    async fn a_terminal_only_session_starts_without_a_prompt() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_claude(&fx, dir.path(), CLAUDE_OK);
        let e = create(
            &state,
            NewAgent {
                terminal_only: true,
                ..new_repo_session()
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            e.to_string(),
            "a terminal-only session starts without a prompt"
        );
        assert!(state.db.agents().unwrap().is_empty());
    }

    #[tokio::test]
    async fn runs_turns_in_a_worktree_and_resumes() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let script = format!(
            r#"#!/bin/sh
{READ_PROMPT}
echo "$* | $prompt | $(cat a)" >> {log}
echo '{{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}}'
echo '{{"type":"stream_event","event":{{"type":"content_block_delta","delta":{{"type":"text_delta","text":"Hi"}}}},"parent_tool_use_id":null}}'
echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"Hi there"}}],"usage":{{"input_tokens":10,"output_tokens":5}}}},"parent_tool_use_id":null}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"Hi there","total_cost_usd":0.25,"modelUsage":{{"claude-test":{{"contextWindow":200000}}}}}}'
"#,
            log = log.display()
        );
        let state = state_with_claude(&fx, dir.path(), &script);

        let session = create(
            &state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Claude,
                repo: "owner/name".into(),
                pr: None,
                prompt: "-first".into(),
                permission_mode: PermissionMode::from("auto"),
                model: Some("sonnet".into()),
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(session.title, "-first");
        let mut events = state.agents.subscribe(&session.id);
        wait_for_turns(&state, &session.id, 1).await;
        assert_eq!(
            state.db.agent(&session.id).unwrap().unwrap().base_sha,
            crate::git::tests::run(&fx.upstream, &["rev-parse", "HEAD"])
        );
        send(
            &state,
            &session.id,
            "second".into(),
            PermissionMode::from("manual"),
            None,
        );
        let transcript = wait_for_turns(&state, &session.id, 2).await;

        let turn = |prompt: &str| {
            [
                AgentEventKind::Prompt(prompt.into()),
                AgentEventKind::Text("Hi there".into()),
                AgentEventKind::TurnEnded {
                    error: None,
                    cost: Some(0.25),
                },
            ]
        };
        assert_eq!(transcript, [turn("-first"), turn("second")].concat());
        let session = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(session.status, AgentStatus::Idle);
        assert_eq!(session.cost, 0.5);
        assert_eq!(session.context_tokens, Some(15));
        assert_eq!(session.context_window, Some(200_000));
        assert_eq!(session.model.as_deref(), Some("claude-test"));

        // The first turn creates the session, the second resumes it, both
        // in the worktree.
        let id = &session.id;
        let log = std::fs::read_to_string(&log).unwrap();
        // The notes in --append-system-prompt carry newlines of their
        // own, so each logged call runs past one line; calls start with
        // "-p ".
        let mut calls = log.split("\n-p ");
        let first = calls.next().unwrap();
        let calls: Vec<String> = calls.map(|c| format!("-p {c}")).collect();
        let [second] = calls.as_slice() else {
            panic!("{log}")
        };
        assert!(
            first.starts_with(&format!("-p --session-id {id} ")),
            "{log}"
        );
        assert!(first.contains(" --permission-mode auto "), "{log}");
        assert!(first.contains(" --model sonnet "), "{log}");
        assert!(first.ends_with(" | -first | 1"), "{log}");
        assert!(second.starts_with(&format!("-p --resume {id} ")), "{log}");
        assert!(second.contains(" --permission-mode manual "), "{log}");
        assert!(!second.contains("--model"), "{log}");
        assert!(second.contains("--permission-prompt-tool mcp__grenadine__approve"));
        assert!(
            second.contains(
                " --allowedTools mcp__grenadine__list_terminals mcp__grenadine__read_terminal \
                 mcp__grenadine__wait_for_terminal mcp__grenadine__show_image \
                 mcp__grenadine__update_prs mcp__grenadine__land_on_checkout \
                 mcp__grenadine__session_pr mcp__grenadine__manage_prs mcp__grenadine__edit_pr mcp__grenadine__handoff \
                 --mcp-config "
            ),
            "{log}"
        );
        assert!(second.trim_end().ends_with(" | second | 1"), "{log}");
        for call in [first, second.as_str()] {
            assert!(call.contains(&images_note()), "{log}");
            assert!(call.contains(crate::claude::DESCRIPTION_NOTE), "{log}");
        }

        // Pages get the stored events and the streamed text.
        let mut live = Vec::new();
        while let Ok(e) = events.try_recv() {
            live.push(e);
        }
        let has = |kind: AgentEventKind| {
            live.iter()
                .any(|e| e.seq.is_none() && e.at.is_some() && e.kind == kind)
        };
        assert!(has(AgentEventKind::TextDelta("Hi".into())));
        assert!(has(AgentEventKind::Usage {
            tokens: Some(15),
            window: None
        }));
        assert!(has(AgentEventKind::Model("claude-test".into())));
        // At least the second turn's, which started after subscribing.
        assert!(live.iter().filter(|e| e.seq.is_some()).count() >= 3);

        assert!(delete(&state, id).await.unwrap());
        assert!(!std::path::Path::new(&session.worktree).exists());
        assert_eq!(state.db.agent(id).unwrap(), None);
        assert!(!delete(&state, id).await.unwrap());
    }

    /// Background tasks finishing after the answer make claude report more
    /// results, each with the process's cost so far. The session shows one
    /// end per answer and is charged the total once.
    #[tokio::test]
    async fn shows_repeated_results_once() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
head -n 1 > /dev/null
echo '{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"First"}]},"parent_tool_use_id":null}'
echo '{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.25}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"Second"}]},"parent_tool_use_id":null}'
echo '{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.5}'
echo '{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.5}'
echo '{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.5}'
"#;
        let state = state_with_claude(&fx, dir.path(), script);

        let session = create(
            &state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Claude,
                repo: "owner/name".into(),
                pr: None,
                prompt: "go".into(),
                permission_mode: PermissionMode::from("auto"),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        let transcript = wait_for_turns(&state, &session.id, 2).await;

        let ended = |cost| AgentEventKind::TurnEnded {
            error: None,
            cost: Some(cost),
        };
        assert_eq!(
            transcript,
            [
                AgentEventKind::Prompt("go".into()),
                AgentEventKind::Text("First".into()),
                ended(0.25),
                AgentEventKind::Text("Second".into()),
                ended(0.5),
            ]
        );
        let session = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(session.status, AgentStatus::Idle);
        assert_eq!(session.cost, 0.5);
    }

    /// A turn keeps the commands claude lists, for the session and its
    /// repository, and counts the one its prompt starts with, unless
    /// it's an automatic review's.
    #[tokio::test]
    async fn keeps_the_commands_claude_lists() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
head -n 1 > /dev/null
echo '{"type":"system","subtype":"init","session_id":"s","model":"claude-test","slash_commands":["foo","doctor"],"skills":["foo","bar"],"terminal_slash_commands":["doctor"]}'
echo '{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.25}'
"#;
        let state = state_with_claude(&fx, dir.path(), script);

        let req = |prompt: &str| NewAgent {
            terminal_only: false,
            backend: AgentBackend::Claude,
            repo: "owner/name".into(),
            pr: None,
            prompt: prompt.into(),
            permission_mode: PermissionMode::from("auto"),
            model: None,
            images: Vec::new(),
            attachments: Vec::new(),
            draft: None,
        };
        let session = create(&state, req("/foo go")).await.unwrap();
        wait_for_turns(&state, &session.id, 1).await;
        let review = create_session(
            &state,
            req("/foo Review pull request"),
            SessionKind::AutoReview,
            None,
            None,
        )
        .await
        .unwrap();
        wait_for_turns(&state, &review.id, 1).await;

        let expected = vec!["bar".to_owned(), "foo".to_owned()];
        assert_eq!(
            state.db.agent_slash_commands(&session.id).unwrap(),
            Some(expected.clone())
        );
        assert_eq!(
            state
                .db
                .repo_slash_commands("owner/name", AgentBackend::Claude)
                .unwrap(),
            Some(expected.clone())
        );
        let listed =
            crate::slash_commands::list(&state, "owner/name", AgentBackend::Claude, None).unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|c| (c.name.as_str(), c.uses))
                .collect::<Vec<_>>(),
            [("bar", 0), ("foo", 1)]
        );
    }

    /// Waits until the session's status is `status`.
    async fn wait_for_status(state: &State, id: &str, status: AgentStatus) {
        for _ in 0..1500 {
            if state.db.agent(id).unwrap().unwrap().status == status {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{id} never became {status:?}");
    }

    /// A claude that goes on after its answer, for a background task,
    /// shows as waiting on it, and as working again when the task wakes it
    /// up. A prompt sent once no task it said it started runs waits for
    /// the process to exit.
    #[tokio::test]
    async fn shows_a_wait_for_a_background_task() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let count = dir.path().join("count");
        let script = format!(
            r#"#!/bin/sh
{READ_PROMPT}
echo x >> {count}
if [ "$prompt" != go ]; then
  echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"Later"}}]}},"parent_tool_use_id":null}}'
  echo '{{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.25}}'
  exit
fi
echo '{{"type":"system","subtype":"task_started","task_id":"b1","tool_use_id":"toolu_1","is_backgrounded":true}}'
echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"Started"}}]}},"parent_tool_use_id":null}}'
echo '{{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.25}}'
sleep 1
echo '{{"type":"system","subtype":"task_started","task_id":"b2","tool_use_id":"toolu_2","is_backgrounded":true}}'
sleep 2
echo '{{"type":"system","subtype":"task_notification","task_id":"b1","tool_use_id":"toolu_1","status":"completed"}}'
echo '{{"type":"system","subtype":"task_notification","task_id":"b2","tool_use_id":"toolu_2","status":"killed"}}'
echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"Done"}}]}},"parent_tool_use_id":null}}'
sleep 1
echo '{{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.5}}'
sleep 3
"#,
            count = count.display()
        );
        let state = state_with_claude(&fx, dir.path(), &script);

        let session = create(
            &state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Claude,
                repo: "owner/name".into(),
                pr: None,
                prompt: "go".into(),
                permission_mode: PermissionMode::from("auto"),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        let id = &session.id;
        wait_for_status(&state, id, AgentStatus::Background).await;
        wait_for_status(&state, id, AgentStatus::Running).await;
        wait_for_status(&state, id, AgentStatus::Background).await;
        // Its tasks are over, so the turn takes no hints: the prompt is a
        // turn of its own.
        assert!(state.agents.with_live(id, |l| l.hints.is_none()));
        send(
            &state,
            id,
            "next".into(),
            PermissionMode::from("auto"),
            None,
        );
        // The prompt is still waiting for the first process.
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), 1);
        let transcript = wait_for_turns(&state, id, 3).await;

        let ended = |cost| AgentEventKind::TurnEnded {
            error: None,
            cost: Some(cost),
        };
        assert_eq!(
            transcript,
            [
                AgentEventKind::Prompt("go".into()),
                AgentEventKind::TaskStarted {
                    id: "toolu_1".into(),
                    task: "b1".into(),
                },
                AgentEventKind::Text("Started".into()),
                ended(0.25),
                AgentEventKind::TaskStarted {
                    id: "toolu_2".into(),
                    task: "b2".into(),
                },
                AgentEventKind::TaskEnded {
                    id: "toolu_1".into(),
                    task: "b1".into(),
                    status: grenadine_core::api::TaskStatus::Completed,
                },
                AgentEventKind::TaskEnded {
                    id: "toolu_2".into(),
                    task: "b2".into(),
                    status: grenadine_core::api::TaskStatus::Stopped,
                },
                AgentEventKind::Text("Done".into()),
                ended(0.5),
                AgentEventKind::Prompt("next".into()),
                AgentEventKind::Text("Later".into()),
                ended(0.25),
            ]
        );
        assert_eq!(
            state.db.agent(id).unwrap().unwrap().status,
            AgentStatus::Idle
        );
    }

    /// A permission request during the wait on a background task, as a
    /// subagent in the background makes, shows while it waits and goes
    /// back to the wait once it's answered, also when it came first.
    #[tokio::test]
    async fn an_approval_returns_to_the_background_wait() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_claude(&fx, dir.path(), "#!/bin/sh\n");
        let id = "s";
        state
            .db
            .create_agent(&AgentSession {
                status: AgentStatus::Running,
                ..AgentSession::fixture(id, "owner/name")
            })
            .unwrap();
        let status = || state.db.agent(id).unwrap().unwrap().status;
        let ask = |tool_use: &str| {
            request_approval(&state, id, tool_use, "Bash", &json!({}), Vec::new()).unwrap()
        };
        let allow = |tool_use: &str| {
            let decision = Decision {
                allow: true,
                ..Default::default()
            };
            assert!(approve(&state, id, tool_use, decision).unwrap());
        };
        let mut sink = TurnSink::new(&state, id, "owner/name");
        sink.event(AgentEventKind::TurnEnded {
            error: None,
            cost: None,
        })
        .unwrap();

        sink.background();
        assert_eq!(status(), AgentStatus::Background);
        let _rx = ask("t1");
        assert_eq!(status(), AgentStatus::AwaitingApproval);
        allow("t1");
        assert_eq!(status(), AgentStatus::Background);

        // A request from before the wait keeps its status.
        let mut sink = TurnSink::new(&state, id, "owner/name");
        state.agents.with_live(id, |l| l.background = false);
        sink.event(AgentEventKind::TurnEnded {
            error: None,
            cost: None,
        })
        .unwrap();
        let _rx = ask("t2");
        sink.background();
        assert_eq!(status(), AgentStatus::AwaitingApproval);
        allow("t2");
        assert_eq!(status(), AgentStatus::Background);

        // The agent's next event ends the wait.
        sink.event(AgentEventKind::Text("Done".into())).unwrap();
        assert_eq!(status(), AgentStatus::Running);
        assert!(!state.agents.with_live(id, |l| l.background));

        // So does a message that only reports usage, unlike a result's
        // window.
        sink.background();
        assert_eq!(status(), AgentStatus::Background);
        sink.event(AgentEventKind::Usage {
            tokens: None,
            window: Some(200_000),
        })
        .unwrap();
        assert_eq!(status(), AgentStatus::Background);
        sink.event(AgentEventKind::Usage {
            tokens: Some(10),
            window: None,
        })
        .unwrap();
        assert_eq!(status(), AgentStatus::Running);
    }

    /// Lines the transcript skips, like a background subagent's, don't
    /// keep a session that has answered from showing the wait.
    #[tokio::test]
    async fn skipped_lines_dont_put_off_the_background_wait() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
head -n 1 > /dev/null
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"Started"}]},"parent_tool_use_id":null}'
echo '{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.25}'
for i in 1 2 3 4 5 6 7 8 9 10; do
  echo '{"type":"assistant","message":{"content":[{"type":"text","text":"sub"}]},"parent_tool_use_id":"toolu_1"}'
  sleep 0.5
done
"#;
        let state = state_with_claude(&fx, dir.path(), script);

        let session = create(
            &state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Claude,
                repo: "owner/name".into(),
                pr: None,
                prompt: "go".into(),
                permission_mode: PermissionMode::from("auto"),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        wait_for_status(&state, &session.id, AgentStatus::Background).await;
        // The subagent's lines are still coming.
        assert!(state.agents.with_live(&session.id, |l| l.running));
        wait_for_turns(&state, &session.id, 1).await;
        assert_eq!(
            state.db.agent(&session.id).unwrap().unwrap().status,
            AgentStatus::Idle
        );
    }

    /// A general session runs in an empty directory of its own, outside any
    /// clone, has nothing to land, and takes its directory when deleted.
    #[tokio::test]
    async fn runs_a_general_session_in_a_plain_directory() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let script = format!(
            r#"#!/bin/sh
head -n 1 > /dev/null
echo "$(pwd) $(ls -A | wc -l) $(git rev-parse --is-inside-work-tree 2>/dev/null || echo none)" >> {log}
echo '{{"type":"result","subtype":"success","is_error":false,"result":"","total_cost_usd":0.25}}'
"#,
            log = log.display()
        );
        let state = state_with_claude(&fx, dir.path(), &script);
        let new = |pr| NewAgent {
            terminal_only: false,
            backend: AgentBackend::Claude,
            repo: GENERAL.into(),
            pr,
            prompt: "what's a monad?".into(),
            permission_mode: PermissionMode::from("auto"),
            model: None,
            images: Vec::new(),
            attachments: Vec::new(),
            draft: None,
        };
        let err = create(&state, new(Some(1))).await.unwrap_err().to_string();
        assert!(err.contains("can't start from a PR"), "{err}");

        let session = create(&state, new(None)).await.unwrap();
        assert_eq!(
            (session.branch.as_str(), session.base_sha.as_str()),
            ("", "")
        );
        let worktree = PathBuf::from(&session.worktree);
        assert_eq!(
            worktree,
            state.agents.worktrees.join(GENERAL).join(&session.id)
        );
        wait_for_turns(&state, &session.id, 1).await;
        let log = std::fs::read_to_string(&log).unwrap();
        let cwd = worktree.canonicalize().unwrap();
        assert_eq!(log.trim(), format!("{} 0 none", cwd.display()));

        let err = land(
            &state,
            &session.id,
            WrapUpTarget::Checkout,
            PrsRequest::default(),
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("nothing to land"), "{err}");

        assert!(delete(&state, &session.id).await.unwrap());
        assert!(!worktree.exists());
        assert_eq!(state.db.agent(&session.id).unwrap(), None);
    }

    /// Jobs' directories go in the runtime directory if it's private,
    /// else in a private one in the cache directory.
    #[test]
    fn private_dirs_have_private_parents() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let runtime = dir.path().join("run");
        std::fs::create_dir(&runtime).unwrap();
        let home = dir.path().join("home");
        let some = |p: &Path| Some(p.as_os_str().to_owned());
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            private_parent(some(&runtime), None, some(&home)).unwrap(),
            runtime
        );
        // One that others may use doesn't count.
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o777)).unwrap();
        let jobs = private_parent(some(&runtime), None, some(&home)).unwrap();
        assert_eq!(jobs, home.join(".cache/grenadine/jobs"));
        let mode = std::fs::metadata(&jobs).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        let cache = dir.path().join("cache");
        assert_eq!(
            private_parent(None, some(&cache), some(&home)).unwrap(),
            cache.join("grenadine/jobs")
        );
        assert!(private_parent(None, None, None).is_err());
    }

    /// Haiku summarizes a new session's first prompt in the background,
    /// without tools.
    #[tokio::test]
    async fn summarizes_the_first_prompt() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let script = format!(
            r#"#!/bin/sh
case " $* " in
*" --json-schema "*)
  echo "$*" > {dir}/summary_args
  pwd > {dir}/summary_cwd
  cat > {dir}/summary_input
  echo '{{"type":"result","is_error":false,"structured_output":{{"summary":"Write a note"}}}}'
  ;;
*" --no-session-persistence "*)
  read -r request
  echo '{{"type":"control_response","response":{{"request_id":"models","response":{{"models":[{{"value":"claude-test","displayName":"Test","description":""}}]}}}}}}'
  ;;
*)
  head -n 1 > /dev/null
  echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
  ;;
esac
"#,
            dir = dir.path().display()
        );
        let state = state_with_claude(&fx, dir.path(), &script);
        state
            .agents
            .summaries
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let session = create(
            &state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Claude,
                repo: "owner/name".into(),
                pr: None,
                prompt: "please write a note\nin notes.txt".into(),
                permission_mode: PermissionMode::from("auto"),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(session.summary, None);

        let mut summary = None;
        for _ in 0..300 {
            summary = state.db.agent(&session.id).unwrap().unwrap().summary;
            if summary.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(summary.as_deref(), Some("Write a note"));

        let args = std::fs::read_to_string(dir.path().join("summary_args")).unwrap();
        assert!(args.contains("--model haiku"), "{args}");
        assert!(args.contains("--tools  --permission-mode"), "{args}");
        // In a private directory of its own, which is gone again.
        let cwd = std::fs::read_to_string(dir.path().join("summary_cwd")).unwrap();
        let cwd = Path::new(cwd.trim());
        assert!(
            cwd.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("grenadine-"),
            "{}",
            cwd.display()
        );
        assert!(!cwd.exists(), "{} is left", cwd.display());
        let input = std::fs::read_to_string(dir.path().join("summary_input")).unwrap();
        assert!(
            input.ends_with("please write a note\nin notes.txt\n"),
            "{input}"
        );
        wait_for_turns(&state, &session.id, 1).await;
    }

    /// The summary job is also told the title of the PR the session
    /// started from.
    #[tokio::test]
    async fn summarizes_with_the_starting_prs_title() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let script = format!(
            r#"#!/bin/sh
case " $* " in
*" --json-schema "*)
  cat > {dir}/summary_input
  echo '{{"type":"result","is_error":false,"structured_output":{{"summary":"Write a note"}}}}'
  ;;
*" --no-session-persistence "*)
  read -r request
  echo '{{"type":"control_response","response":{{"request_id":"models","response":{{"models":[{{"value":"claude-test","displayName":"Test","description":""}}]}}}}}}'
  ;;
*)
  head -n 1 > /dev/null
  echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
  ;;
esac
"#,
            dir = dir.path().display()
        );
        let state = state_with_claude(&fx, dir.path(), &script);
        state
            .agents
            .summaries
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let head = run(&fx.upstream, &["rev-parse", "HEAD"]).trim().to_owned();
        run(&fx.upstream, &["branch", "pr-branch", &head]);
        store_pr(&state, &fx, 5, "pr-branch", &head);

        let session = start_from_pr(&state, "/fix-it", 5).await;
        for _ in 0..300 {
            if state
                .db
                .agent(&session.id)
                .unwrap()
                .unwrap()
                .summary
                .is_some()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let input = std::fs::read_to_string(dir.path().join("summary_input")).unwrap();
        assert!(
            input.ends_with("\n\n# Pull request\n\nt\n\n# Request\n\n/fix-it\n"),
            "{input}"
        );
    }

    /// A session whose fake claude starts a container, and answers scans
    /// with `scan` after logging their arguments and input to `dir`.
    pub(crate) async fn scanned_session(
        dir: &Path,
        scan: &str,
    ) -> (crate::git::tests::Fixture, Arc<State>, AgentSession) {
        let fx = crate::git::tests::fixture();
        let script = format!(
            r#"#!/bin/sh
case " $* " in
*" --json-schema "*)
  echo "$*" > {dir}/scan_args
  cat > {dir}/scan_input
  {scan}
  ;;
*" --no-session-persistence "*)
  read -r request
  echo '{{"type":"control_response","response":{{"request_id":"models","response":{{"models":[{{"value":"claude-test","displayName":"Test","description":""}}]}}}}}}'
  ;;
*)
  echo "$*" >> {dir}/turn_args
  head -n 1 > /dev/null
  echo '{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Bash","input":{{"command":"docker run -d --name e2e pg"}}}}]}},"parent_tool_use_id":null}}'
  echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
  ;;
esac
"#,
            dir = dir.display()
        );
        let state = state_with_claude(&fx, dir, &script);
        state
            .agents
            .scans
            .enabled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let session = create(
            &state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Claude,
                repo: "owner/name".into(),
                pr: None,
                prompt: "Run the e2e tests".into(),
                permission_mode: PermissionMode::from("auto"),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        wait_for_turns(&state, &session.id, 1).await;
        (fx, state, session)
    }

    /// Waits for the scans to end and returns the cleanup items.
    async fn wait_for_scans(state: &State) -> Vec<grenadine_core::api::CleanupItem> {
        for _ in 0..300 {
            let c = crate::cleanup::cleanup_state(state).unwrap();
            if c.scanning.is_empty() {
                return c.items;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the scan didn't end");
    }

    /// Deleting a session has Haiku scan its transcript in the background
    /// for what it left behind, and the items can be handed off to a new
    /// session that plans how to clean them up.
    #[tokio::test]
    async fn delete_scans_for_leftovers_and_hands_them_off() {
        let dir = tempfile::tempdir().unwrap();
        let (_fx, state, session) = scanned_session(
            dir.path(),
            r#"sleep 1
  echo '{"type":"result","is_error":false,"structured_output":{"items":[{"title":"Container e2e","detail":"`docker rm -f e2e`"}]}}'"#,
        )
        .await;

        assert!(delete(&state, &session.id).await.unwrap());
        // The delete doesn't wait for the scan.
        let c = crate::cleanup::cleanup_state(&state).unwrap();
        assert_eq!(c.scanning, ["Run the e2e tests"]);
        assert_eq!(c.items, []);

        let items = wait_for_scans(&state).await;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Container e2e");
        assert_eq!(items[0].detail, "`docker rm -f e2e`");
        assert_eq!(items[0].session_id, session.id);
        assert_eq!(items[0].session_title, "Run the e2e tests");
        assert_eq!(items[0].handed_off_to, None);
        let args = std::fs::read_to_string(dir.path().join("scan_args")).unwrap();
        assert!(args.starts_with("-p --model haiku "), "{args}");
        assert!(args.contains(" --permission-mode dontAsk "), "{args}");
        assert!(args.contains(" --allowedTools Read Glob Grep "), "{args}");
        assert!(!args.contains("git log"), "{args}");
        // Each Bash command goes through the hook, which checks its
        // options.
        assert!(args.contains("--settings {\"hooks\""), "{args}");
        // It blocks the command unless the hook prints its allow marker.
        let hook = format!(
            "{})\\\" = {} ] || exit 2",
            crate::cleanup::BASH_HOOK_ARG,
            crate::cleanup::BASH_HOOK_ALLOW,
        );
        assert!(args.contains(&hook), "{args}");
        let input = std::fs::read_to_string(dir.path().join("scan_input")).unwrap();
        assert!(input.contains("$ docker run -d --name e2e pg\n"), "{input}");

        let cleaner = crate::cleanup::hand_off(
            &state,
            grenadine_core::api::NewCleanupSession {
                ids: vec![items[0].id],
                repo: "owner/name".into(),
                backend: AgentBackend::Claude,
                model: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            cleaner.title,
            "Clean up what deleted agent sessions left behind"
        );
        wait_for_turns(&state, &cleaner.id, 1).await;
        let turns = std::fs::read_to_string(dir.path().join("turn_args")).unwrap();
        // The notes in --append-system-prompt carry newlines of their
        // own; a call's arguments are on its "-p " line.
        let last = turns.lines().rfind(|l| l.starts_with("-p ")).unwrap();
        assert!(
            last.contains(&format!("--session-id {}", cleaner.id)),
            "{last}"
        );
        assert!(last.contains(" --permission-mode plan "), "{last}");
        let prompt = state.db.agent_events(&cleaner.id).unwrap();
        let AgentEventKind::Prompt(prompt) = &prompt[0].kind else {
            panic!("{prompt:?}");
        };
        assert!(prompt.contains("## Container e2e\n"), "{prompt}");
        assert!(prompt.contains("`docker rm -f e2e`"), "{prompt}");
        let items = crate::cleanup::cleanup_state(&state).unwrap().items;
        assert_eq!(items[0].handed_off_to.as_deref(), Some(cleaner.id.as_str()));

        // Items that are gone can't be handed off.
        assert!(state.db.delete_cleanup_item(items[0].id).unwrap());
        let none = crate::cleanup::hand_off(
            &state,
            grenadine_core::api::NewCleanupSession {
                ids: vec![items[0].id],
                repo: "owner/name".into(),
                backend: AgentBackend::Claude,
                model: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(none, None);
    }

    /// Sonnet checks the cleanup items and the stale ones it names are
    /// deleted, but only ones it was asked about.
    #[tokio::test]
    async fn prune_deletes_stale_cleanup_items() {
        let dir = tempfile::tempdir().unwrap();
        let fx = crate::git::tests::fixture();
        let script = format!(
            r#"#!/bin/sh
case " $* " in
*" --input-format "*)
  read -r request
  echo '{{"type":"control_response","response":{{"request_id":"models","response":{{"models":[{{"value":"claude-test","displayName":"Test","description":""}}]}}}}}}'
  ;;
*)
  echo "$*" > {dir}/prune_args
  pwd > {dir}/prune_cwd
  cat > {dir}/prune_input
  cat {dir}/answer
  ;;
esac
"#,
            dir = dir.path().display()
        );
        let state = state_with_claude(&fx, dir.path(), &script);

        // No items, no Sonnet.
        assert_eq!(crate::cleanup::prune(&state).await.unwrap(), 0);
        assert!(!dir.path().join("prune_args").exists());

        let session = AgentSession {
            title: "Run the e2e tests".into(),
            branch: "b".into(),
            worktree: "/w".into(),
            base_sha: "s".into(),
            ..AgentSession::fixture("gone", "owner/name")
        };
        state
            .db
            .add_cleanup_items(
                &session,
                &[
                    ("Container e2e".into(), "`docker rm -f e2e`".into()),
                    (
                        "Branch dev/e2e".into(),
                        "`git push -d origin dev/e2e`".into(),
                    ),
                ],
                now(),
            )
            .unwrap();
        let items = crate::cleanup::cleanup_state(&state).unwrap().items;
        let container = items.iter().find(|i| i.title == "Container e2e").unwrap();
        std::fs::write(
            dir.path().join("answer"),
            json!({
                "type": "result",
                "is_error": false,
                "structured_output": {"stale": [
                    {"id": container.id, "reason": "No such container"},
                    {"id": 9999, "reason": "made up"},
                ]},
            })
            .to_string(),
        )
        .unwrap();

        let mut events = state.events.subscribe();
        assert_eq!(crate::cleanup::prune(&state).await.unwrap(), 1);
        assert_eq!(
            events.try_recv().unwrap(),
            grenadine_core::api::ServerEvent::CleanupChanged
        );
        let left = crate::cleanup::cleanup_state(&state).unwrap().items;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].title, "Branch dev/e2e");

        let args = std::fs::read_to_string(dir.path().join("prune_args")).unwrap();
        assert!(args.starts_with("-p --model sonnet "), "{args}");
        assert!(args.contains(" --permission-mode dontAsk "), "{args}");
        assert!(args.contains(" --setting-sources user "), "{args}");
        assert!(args.contains(" Bash(gh pr view:*) "), "{args}");
        // In the repo's clone, so that git and gh find the repo.
        let cwd = std::fs::read_to_string(dir.path().join("prune_cwd")).unwrap();
        assert_eq!(
            std::fs::canonicalize(cwd.trim()).unwrap(),
            std::fs::canonicalize(&fx.clone.path).unwrap()
        );
        let input = std::fs::read_to_string(dir.path().join("prune_input")).unwrap();
        assert!(
            input.contains("The working directory is the clone of owner/name"),
            "{input}"
        );
        for item in &items {
            assert!(
                input.contains(&format!("## Item {}: {}\n", item.id, item.title)),
                "{input}"
            );
            assert!(input.contains(&item.detail), "{input}");
        }
    }

    /// A scan that fails leaves an item saying so.
    #[tokio::test]
    async fn a_failed_scan_leaves_an_item() {
        let dir = tempfile::tempdir().unwrap();
        let (_fx, state, session) =
            scanned_session(dir.path(), "echo 'out of credit' >&2; exit 1").await;
        assert!(delete(&state, &session.id).await.unwrap());
        let items = wait_for_scans(&state).await;
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].title,
            "Couldn't scan \u{201c}Run the e2e tests\u{201d}"
        );
        assert!(
            items[0].detail.contains("out of credit"),
            "{}",
            items[0].detail
        );
    }

    /// Deleting a session stops what claude left running in the worktree,
    /// even outside its process group, the way Bazel's server is.
    #[tokio::test]
    async fn delete_stops_leftover_processes() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let script = format!(
            r#"#!/bin/sh
head -n 1 > /dev/null
setsid sleep 1000 < /dev/null > /dev/null 2>&1 &
echo $! > {pid}
echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
"#,
            pid = pid_file.display()
        );
        let state = state_with_claude(&fx, dir.path(), &script);
        let session = create(
            &state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Claude,
                repo: "owner/name".into(),
                pr: None,
                prompt: "build".into(),
                permission_mode: PermissionMode::from("auto"),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        wait_for_turns(&state, &session.id, 1).await;
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(alive(pid));

        assert!(delete(&state, &session.id).await.unwrap());
        assert!(!alive(pid));
    }

    /// A session row with its worktree at `worktree`, never started.
    pub(crate) fn session_row(id: &str, repo: &str, worktree: &Path) -> AgentSession {
        AgentSession {
            title: "t".into(),
            branch: session_branch(id),
            worktree: worktree.to_string_lossy().into_owned(),
            base_sha: "0".repeat(40),
            created_at: now(),
            ..AgentSession::fixture(id, repo)
        }
    }

    /// A session whose repo isn't configured can't be deleted while its
    /// worktree is there, since nothing would remove it.
    #[tokio::test]
    async fn delete_keeps_a_session_whose_repo_isnt_configured() {
        let state = crate::sync::test_state();
        let dir = tempfile::tempdir().unwrap();
        let there = uuid();
        state
            .db
            .create_agent(&session_row(&there, "owner/gone", dir.path()))
            .unwrap();
        let err = delete(&state, &there).await.unwrap_err().to_string();
        assert!(err.contains("owner/gone isn't configured"), "{err}");
        assert!(state.db.agent(&there).unwrap().is_some());

        let gone = uuid();
        state
            .db
            .create_agent(&session_row(&gone, "owner/gone", &dir.path().join("x")))
            .unwrap();
        assert!(delete(&state, &gone).await.unwrap());
        assert!(state.db.agent(&gone).unwrap().is_none());

        // One of a backend this build doesn't know can be deleted too.
        let unknown = uuid();
        state
            .db
            .create_agent(&session_row(&unknown, GENERAL, &dir.path().join("u")))
            .unwrap();
        state.db.set_agent_backend_raw(&unknown, "devin", "acu");
        assert!(delete(&state, &unknown).await.unwrap());
        assert!(state.db.agent_unchecked(&unknown).unwrap().is_none());
    }

    /// Worktrees no session owns go at startup with their branches, even
    /// when detached; the sessions' worktrees and everything outside the
    /// worktrees directory stay.
    #[test]
    fn removes_orphaned_worktrees() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let worktrees = dir.path().join("worktrees");
        let repo_dir = worktrees.join("owner/name");
        let db = crate::db::Db::in_memory();
        let repos = [(
            fx.clone.slug.clone(),
            Arc::new(crate::sync::ClonedRepo {
                repo: fx.clone.clone(),
                git_lock: tokio::sync::Mutex::new(()),
            }),
        )]
        .into_iter()
        .collect();
        let has_branch = |b: &str| {
            let r = format!("refs/heads/{b}");
            fx.clone.refs(&r).unwrap().contains_key(&r)
        };

        let (owned, orphan, detached) = (uuid(), uuid(), uuid());
        for id in [&owned, &orphan, &detached] {
            fx.clone
                .worktree_add(&repo_dir.join(id), &session_branch(id), "HEAD")
                .unwrap();
        }
        run(&repo_dir.join(&detached), &["checkout", "-q", "--detach"]);
        db.create_agent(&session_row(&owned, "owner/name", &repo_dir.join(&owned)))
            .unwrap();
        // A session of a backend this build doesn't know still owns its
        // worktree.
        db.set_agent_backend_raw(&owned, "devin", "acu");
        let elsewhere = dir.path().join("elsewhere");
        fx.clone
            .worktree_add(&elsewhere, "grenadine/agent/other", "HEAD")
            .unwrap();
        std::fs::create_dir_all(worktrees.join("owner/empty")).unwrap();
        // General sessions' directories aren't worktrees, and an owned one
        // stays even when empty.
        let (general, general_orphan) = (uuid(), uuid());
        let general_dir = worktrees.join(GENERAL);
        for id in [&general, &general_orphan] {
            std::fs::create_dir_all(general_dir.join(id)).unwrap();
        }
        std::fs::write(general_dir.join(&general_orphan).join("f"), "").unwrap();
        db.create_agent(&session_row(&general, GENERAL, &general_dir.join(&general)))
            .unwrap();

        remove_orphaned_worktrees(&db, &repos, &worktrees).unwrap();
        assert!(general_dir.join(&general).exists());
        assert!(!general_dir.join(&general_orphan).exists());
        assert!(repo_dir.join(&owned).exists());
        assert!(has_branch(&session_branch(&owned)));
        for id in [&orphan, &detached] {
            assert!(!repo_dir.join(id).exists(), "{id}");
            assert!(!has_branch(&session_branch(id)), "{id}");
        }
        assert!(elsewhere.exists());
        assert!(has_branch("grenadine/agent/other"));
        assert!(!worktrees.join("owner/empty").exists());
        assert_eq!(fx.clone.worktrees().unwrap().len(), 3);
    }

    /// A worktree's output bases are those of the workspaces in it, even
    /// nested ones, and come off despite their read-only parts.
    #[test]
    fn removes_a_worktrees_output_bases() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("_bazel_user");
        let worktree = dir.path().join("worktrees/abc");
        let base = |name: &str, workspace: &Path| {
            let base = root.join(name);
            std::fs::create_dir_all(base.join("execroot/_main")).unwrap();
            std::fs::write(
                base.join("DO_NOT_BUILD_HERE"),
                workspace.as_os_str().as_bytes(),
            )
            .unwrap();
            base
        };
        let nested = base("1", &worktree.join("sub/ws"));
        let at_root = base("2", &worktree);
        let sibling = base("3", &dir.path().join("worktrees/abc-2"));
        let other = base("4", Path::new("/elsewhere"));
        std::fs::create_dir_all(root.join("install")).unwrap();
        let read_only = nested.join("execroot/_main/external");
        std::fs::create_dir(&read_only).unwrap();
        std::fs::write(read_only.join("file"), "x").unwrap();
        std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o555)).unwrap();

        let bases = output_bases(&[root.clone(), dir.path().join("missing")], |w| {
            w.starts_with(&worktree)
        });
        assert_eq!(bases, [nested.clone(), at_root.clone()]);
        remove_output_bases(bases);
        assert!(!nested.exists());
        assert!(!at_root.exists());
        assert!(sibling.exists());
        assert!(other.exists());
    }

    #[tokio::test]
    async fn reports_a_crash() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_claude(&fx, dir.path(), "#!/bin/sh\necho boom >&2\nexit 3\n");
        let session = create(
            &state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Claude,
                repo: "owner/name".into(),
                pr: None,
                prompt: "go".into(),
                permission_mode: PermissionMode::from("auto"),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        let transcript = wait_for_turns(&state, &session.id, 1).await;
        let [AgentEventKind::Prompt(_), AgentEventKind::Error(e)] = &transcript[..] else {
            panic!("{transcript:?}");
        };
        assert!(e.contains("exit status: 3") && e.ends_with("boom"), "{e}");
        let session = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(session.status, AgentStatus::Failed);
        // Never started, so the next turn creates the session again.
        assert_eq!(state.db.backend_session(&session.id).unwrap(), None);
    }

    #[tokio::test]
    async fn interrupts_a_turn() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        // Stands in for a turn that runs until it's interrupted.
        let state = state_with_claude(
            &fx,
            dir.path(),
            "#!/bin/sh\ntrap 'echo stopped >&2; exit 0' INT\nhead -n 1 >/dev/null\nwhile :; do sleep 0.05; done\n",
        );
        let session = create(
            &state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Claude,
                repo: "owner/name".into(),
                pr: None,
                prompt: "go".into(),
                permission_mode: PermissionMode::from("auto"),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        send(
            &state,
            &session.id,
            "queued".into(),
            PermissionMode::from("auto"),
            None,
        );
        for _ in 0..750 {
            if state.agents.with_live(&session.id, |l| l.stopper.is_some()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        interrupt(&state, &session.id);
        let transcript = wait_for_turns(&state, &session.id, 1).await;
        // The queued prompt never ran.
        assert_eq!(
            transcript
                .iter()
                .filter(|e| matches!(e, AgentEventKind::Prompt(_)))
                .count(),
            1
        );
        let session = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(session.status, AgentStatus::Interrupted);
    }

    /// Starts a Claude session in `owner/name` with the prompt "go".
    async fn hinted_session(state: &Arc<State>) -> AgentSession {
        create(
            state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Claude,
                repo: "owner/name".into(),
                pr: None,
                prompt: "go".into(),
                permission_mode: PermissionMode::from("auto"),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap()
    }

    /// Waits until `ready` holds for the session's live state.
    async fn wait_for_live(state: &State, id: &str, ready: impl Fn(&Live) -> bool) {
        for _ in 0..750 {
            if state.agents.with_live(id, |l| ready(l)) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the session never got there");
    }

    fn hint(state: &Arc<State>, id: &str, prompt: &str) {
        send_with_files(
            state,
            id,
            prompt.into(),
            Vec::new(),
            Vec::new(),
            PermissionMode::from("auto"),
            None,
            false,
        );
    }

    /// A prompt sent while a Claude turn runs goes into it: Claude gets it
    /// on its stdin, with a uuid that it echoes once it has it.
    #[tokio::test]
    async fn steers_a_running_turn_with_a_hint() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let script = format!(
            r#"#!/bin/sh
read -r prompt
echo '{{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}}'
echo '{{"type":"assistant","message":{{"content":[{{"type":"tool_use","id":"t1","name":"Bash","input":{{}}}}]}},"parent_tool_use_id":null}}'
read -r hint
echo "$hint" > {log}
uuid=$(echo "$hint" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
echo '{{"type":"user","message":{{"content":[{{"type":"tool_result","tool_use_id":"t1","content":"done","is_error":false}}]}},"parent_tool_use_id":null}}'
echo '{{"type":"user","message":{{"role":"user","content":"x"}},"isReplay":true,"uuid":"'$uuid'","parent_tool_use_id":null}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
"#,
            log = log.display()
        );
        let state = state_with_claude(&fx, dir.path(), &script);
        let session = hinted_session(&state).await;
        wait_for_live(&state, &session.id, |l| l.hints.is_some()).await;
        hint(&state, &session.id, "use the other file");
        let transcript = wait_for_turns(&state, &session.id, 1).await;

        let id = transcript
            .iter()
            .find_map(|e| match e {
                AgentEventKind::Hint { id, prompt, .. } if prompt == "use the other file" => {
                    Some(id.clone())
                }
                _ => None,
            })
            .expect("no hint in the transcript");
        // It shows where Claude got it, after the tool's result.
        let delivered = transcript
            .iter()
            .position(|e| *e == AgentEventKind::HintDelivered { id: id.clone() })
            .expect("the hint wasn't delivered");
        let result = transcript
            .iter()
            .position(|e| matches!(e, AgentEventKind::ToolResult { .. }))
            .unwrap();
        assert!(result < delivered, "{transcript:?}");
        // One turn, and the hint didn't make another.
        let prompts = transcript
            .iter()
            .filter(|e| matches!(e, AgentEventKind::Prompt(_)))
            .count();
        assert_eq!(prompts, 1);
        let sent = std::fs::read_to_string(&log).unwrap();
        assert!(sent.contains(&format!(r#""uuid":"{id}""#)), "{sent}");
        assert!(sent.contains("use the other file"), "{sent}");
        let session = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(session.status, AgentStatus::Idle);
    }

    /// While a background task the agent started runs, its turn takes
    /// hints even after the answer, and Claude takes one as a turn in the
    /// same process. Stdin closes once the task is over and the agent has
    /// answered again. Claude Code is told to wait for the task however
    /// long it takes.
    #[tokio::test]
    async fn a_prompt_during_a_background_task_is_a_hint() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let script = format!(
            r#"#!/bin/sh
read -r prompt
echo "ceiling: $CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS" >> {log}
echo '{{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}}'
echo '{{"type":"system","subtype":"task_started","task_id":"a1","tool_use_id":"toolu_1"}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"started"}}'
read -r hint
uuid=$(echo "$hint" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
echo '{{"type":"user","message":{{"role":"user","content":"x"}},"isReplay":true,"uuid":"'$uuid'","parent_tool_use_id":null}}'
echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"Still on it"}}]}},"parent_tool_use_id":null}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
sleep 0.5
echo '{{"type":"system","subtype":"task_notification","task_id":"a1","tool_use_id":"toolu_1","status":"completed"}}'
echo '{{"type":"assistant","message":{{"content":[{{"type":"text","text":"Done"}}]}},"parent_tool_use_id":null}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"done"}}'
# Its stdin closes after this answer.
read -r more && echo "more: $more" >> {log}
"#,
            log = log.display()
        );
        let state = state_with_claude(&fx, dir.path(), &script);
        let session = hinted_session(&state).await;
        let id = &session.id;
        wait_for_status(&state, id, AgentStatus::Background).await;
        assert!(state.agents.with_live(id, |l| l.hints.is_some()));
        hint(&state, id, "how far along?");
        let transcript = wait_for_turns(&state, id, 3).await;

        let hint_id = transcript
            .iter()
            .find_map(|e| match e {
                AgentEventKind::Hint { id, prompt, .. } if prompt == "how far along?" => {
                    Some(id.clone())
                }
                _ => None,
            })
            .expect("no hint in the transcript");
        assert!(
            transcript.contains(&AgentEventKind::HintDelivered { id: hint_id }),
            "{transcript:?}"
        );
        // One process, so one prompt.
        let prompts = transcript
            .iter()
            .filter(|e| matches!(e, AgentEventKind::Prompt(_)))
            .count();
        assert_eq!(prompts, 1, "{transcript:?}");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "ceiling: 0\n");
        let session = state.db.agent(id).unwrap().unwrap();
        assert_eq!(session.status, AgentStatus::Idle);
    }

    /// A task's end without its tool call's id still ends the task the
    /// turn waits on, by its task id, so stdin closes and Claude exits.
    #[tokio::test]
    async fn a_task_end_without_a_tool_call_lets_the_turn_end() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
read -r prompt
echo '{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}'
echo '{"type":"system","subtype":"task_started","task_id":"a1","tool_use_id":"toolu_1"}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"started"}'
sleep 0.5
echo '{"type":"system","subtype":"task_notification","task_id":"a1","status":"completed"}'
# Its stdin closes after the task's end; a hang here fails the test.
read -r more
"#;
        let state = state_with_claude(&fx, dir.path(), script);
        let session = hinted_session(&state).await;
        wait_for_status(&state, &session.id, AgentStatus::Idle).await;
    }

    /// Once the agent has answered, its turn takes no more hints, even
    /// while its process goes on: a prompt sent then is a turn of its own.
    #[tokio::test]
    async fn a_prompt_after_the_answer_is_queued() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let script = format!(
            r#"#!/bin/sh
read -r prompt
echo "$prompt" >> {log}
echo '{{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
# Its stdin closes after the answer.
read -r more && echo "more: $more" >> {log}
sleep 0.5
"#,
            log = log.display()
        );
        let state = state_with_claude(&fx, dir.path(), &script);
        let session = hinted_session(&state).await;
        for _ in 0..750 {
            let answered = state
                .db
                .agent_events(&session.id)
                .unwrap()
                .iter()
                .any(|e| matches!(e.kind, AgentEventKind::TurnEnded { .. }));
            if answered {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        hint(&state, &session.id, "and then");
        let transcript = wait_for_turns(&state, &session.id, 2).await;
        assert!(
            transcript.contains(&AgentEventKind::Prompt("and then".into())),
            "{transcript:?}"
        );
        assert!(
            !transcript
                .iter()
                .any(|e| matches!(e, AgentEventKind::Hint { .. })),
            "{transcript:?}"
        );
        let sent = std::fs::read_to_string(&log).unwrap();
        assert!(!sent.contains("more:"), "{sent}");
    }

    /// A prompt that starts with a command is queued even while a turn
    /// takes hints: in a hint, the agent would take it for text.
    #[tokio::test]
    async fn a_command_sent_mid_turn_is_queued() {
        let state = crate::sync::test_state();
        let id = "s";
        let mut hints = state.agents.open_hints(id);
        state.agents.with_live(id, |l| l.running = true);
        hint(&state, id, "/compact now");
        assert!(hints.try_recv().is_err());
        let queued = state.agents.with_live(id, |l| {
            l.queue.iter().map(|q| q.prompt.clone()).collect::<Vec<_>>()
        });
        assert_eq!(queued, ["/compact now"]);
    }

    /// After a failed answer, Claude may not go on to a hint it hasn't
    /// got: its stdin closes, so it exits rather than waiting, and the
    /// hint is dropped.
    #[tokio::test]
    async fn a_failed_answer_drops_a_hint_claude_never_got() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
read -r prompt
echo '{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{}}]},"parent_tool_use_id":null}'
read -r hint
echo '{"type":"result","subtype":"error_max_turns","is_error":true}'
# Only exits once its stdin closes.
while read -r more; do :; done
"#;
        let state = state_with_claude(&fx, dir.path(), script);
        let session = hinted_session(&state).await;
        wait_for_live(&state, &session.id, |l| l.hints.is_some()).await;
        hint(&state, &session.id, "use the other file");
        let transcript = wait_for_turns(&state, &session.id, 1).await;
        let id = transcript
            .iter()
            .find_map(|e| match e {
                AgentEventKind::Hint { id, .. } => Some(id.clone()),
                _ => None,
            })
            .expect("no hint in the transcript");
        assert!(
            transcript.contains(&AgentEventKind::HintDropped { id }),
            "{transcript:?}"
        );
        let session = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(session.status, AgentStatus::Failed);
    }

    /// A hint Claude gets after its answer starts a turn of its own: a
    /// process that exits before that turn's answer failed it.
    #[tokio::test]
    async fn a_late_hint_s_turn_must_end() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
read -r prompt
echo '{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}'
echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{}}]},"parent_tool_use_id":null}'
read -r hint
uuid=$(echo "$hint" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
echo '{"type":"result","subtype":"success","is_error":false,"result":"ok"}'
echo '{"type":"user","message":{"role":"user","content":"x"},"isReplay":true,"uuid":"'$uuid'","parent_tool_use_id":null}'
"#;
        let state = state_with_claude(&fx, dir.path(), script);
        let session = hinted_session(&state).await;
        wait_for_live(&state, &session.id, |l| l.hints.is_some()).await;
        hint(&state, &session.id, "use the other file");
        let transcript = wait_for_turns(&state, &session.id, 2).await;
        assert!(
            transcript
                .iter()
                .any(|e| matches!(e, AgentEventKind::HintDelivered { .. })),
            "{transcript:?}"
        );
        assert!(
            matches!(transcript.last(), Some(AgentEventKind::Error(_))),
            "{transcript:?}"
        );
        let session = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(session.status, AgentStatus::Failed);
    }

    /// A hint that comes too late for its turn is queued with the mode
    /// and model the user sent it with, not the turn's.
    #[tokio::test]
    async fn a_closed_hint_keeps_its_mode_and_model() {
        let state = crate::sync::test_state();
        let id = "s";
        let mut hints = state.agents.open_hints(id);
        state.agents.with_live(id, |l| {
            l.turn = Some((PermissionMode::from("auto"), Some("turn-model".into())));
        });
        send_with_files(
            &state,
            id,
            "later".into(),
            Vec::new(),
            Vec::new(),
            PermissionMode::plan(),
            Some("hint-model".into()),
            false,
        );
        close_hints(&state, id, &mut hints);
        let queued = state.agents.with_live(id, |l| {
            l.queue
                .iter()
                .map(|q| (q.prompt.clone(), q.mode.clone(), q.model.clone()))
                .collect::<Vec<_>>()
        });
        assert_eq!(
            queued,
            [(
                "later".to_owned(),
                PermissionMode::plan(),
                Some("hint-model".to_owned())
            )]
        );
    }

    /// A hint bigger than a pipe holds is written while Claude's output is
    /// still read: Claude writing more than a pipe holds before it reads
    /// the hint mustn't leave both sides waiting on each other.
    #[tokio::test]
    async fn a_large_hint_doesn_t_block_claude_s_output() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let go = dir.path().join("go");
        let script = format!(
            r#"#!/bin/sh
read -r prompt
echo '{{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}}'
while [ ! -e {go} ]; do sleep 0.02; done
i=0
while [ $i -lt 4000 ]; do
  echo '{{"type":"stream_event","event":{{"type":"ping"}},"parent_tool_use_id":null,"padding":"................................"}}'
  i=$((i+1))
done
read -r hint
uuid=$(echo "$hint" | sed -n 's/.*"uuid":"\([^"]*\)".*/\1/p')
echo '{{"type":"user","message":{{"role":"user","content":"x"}},"isReplay":true,"uuid":"'$uuid'","parent_tool_use_id":null}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
"#,
            go = go.display()
        );
        let state = state_with_claude(&fx, dir.path(), &script);
        let session = hinted_session(&state).await;
        wait_for_live(&state, &session.id, |l| l.hints.is_some()).await;
        // Several times what a pipe holds, as is Claude's output above.
        let big = "x".repeat(400_000);
        hint(&state, &session.id, &big);
        // The hint's write is under way, filling Claude's stdin, before
        // Claude starts filling its stdout.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        std::fs::write(&go, "").unwrap();
        let transcript = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            wait_for_turns(&state, &session.id, 1),
        )
        .await
        .expect("the turn never ended");
        let id = transcript
            .iter()
            .find_map(|e| match e {
                AgentEventKind::Hint { id, prompt, .. } if *prompt == big => Some(id.clone()),
                _ => None,
            })
            .expect("no hint in the transcript");
        assert!(
            transcript.contains(&AgentEventKind::HintDelivered { id }),
            "the hint wasn't delivered"
        );
    }

    /// A hint Claude can't be sent, here because it closed its stdin, is
    /// queued as the next turn rather than lost.
    #[tokio::test]
    async fn a_hint_that_can_t_be_written_is_queued() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
trap 'exit 0' INT
read -r prompt
exec 0<&-
echo '{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}'
while :; do sleep 0.05; done
"#;
        let state = state_with_claude(&fx, dir.path(), script);
        let session = hinted_session(&state).await;
        wait_for_live(&state, &session.id, |l| l.hints.is_some()).await;
        send_with_files(
            &state,
            &session.id,
            "keep me".into(),
            Vec::new(),
            Vec::new(),
            PermissionMode::plan(),
            Some("hint-model".into()),
            false,
        );
        wait_for_live(&state, &session.id, |l| !l.queue.is_empty()).await;
        let queued = state.agents.with_live(&session.id, |l| {
            l.queue
                .iter()
                .map(|q| (q.prompt.clone(), q.mode.clone(), q.model.clone()))
                .collect::<Vec<_>>()
        });
        assert_eq!(
            queued,
            [(
                "keep me".to_owned(),
                PermissionMode::plan(),
                Some("hint-model".to_owned())
            )]
        );
        interrupt(&state, &session.id);
        let transcript = wait_for_turns(&state, &session.id, 1).await;
        // It was never shown as a hint.
        assert!(
            !transcript
                .iter()
                .any(|e| matches!(e, AgentEventKind::Hint { .. })),
            "{transcript:?}"
        );
    }

    /// Stopping a turn drops the hints Claude hasn't got yet.
    #[tokio::test]
    async fn stopping_drops_an_undelivered_hint() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let script = r#"#!/bin/sh
trap 'exit 0' INT
read -r prompt
echo '{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}'
read -r hint
echo got > "$0.hint"
while :; do sleep 0.05; done
"#;
        let state = state_with_claude(&fx, dir.path(), script);
        let session = hinted_session(&state).await;
        wait_for_live(&state, &session.id, |l| l.hints.is_some()).await;
        hint(&state, &session.id, "too late");
        let marker = dir.path().join("claude.hint");
        for _ in 0..750 {
            if marker.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        interrupt(&state, &session.id);
        let transcript = wait_for_turns(&state, &session.id, 1).await;
        let id = transcript
            .iter()
            .find_map(|e| match e {
                AgentEventKind::Hint { id, .. } => Some(id.clone()),
                _ => None,
            })
            .expect("no hint in the transcript");
        assert!(
            transcript.contains(&AgentEventKind::HintDropped { id }),
            "{transcript:?}"
        );
        // Nor does it come back as a turn of its own.
        assert!(
            !transcript.contains(&AgentEventKind::Prompt("too late".into())),
            "{transcript:?}"
        );
    }

    /// Shutting down stops the running turns, which then count as
    /// interrupted rather than failed, and starts none of the queued ones.
    #[tokio::test]
    async fn shutting_down_interrupts_the_turns() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        // Like Claude Code, it exits without a result when it's stopped.
        let state = state_with_claude(
            &fx,
            dir.path(),
            "#!/bin/sh\ntrap 'exit 1' INT\nhead -n 1 >/dev/null\nwhile :; do sleep 0.05; done\n",
        );
        let session = create(
            &state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Claude,
                repo: "owner/name".into(),
                pr: None,
                prompt: "go".into(),
                permission_mode: PermissionMode::from("auto"),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        send(
            &state,
            &session.id,
            "queued".into(),
            PermissionMode::from("auto"),
            None,
        );
        for _ in 0..750 {
            if state.agents.with_live(&session.id, |l| l.stopper.is_some()) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        state.shutdown.cancel();
        wait_for_status(&state, &session.id, AgentStatus::Interrupted).await;
        for _ in 0..100 {
            if !state.agents.with_live(&session.id, |l| l.running) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let transcript = wait_for_turns(&state, &session.id, 1).await;
        assert_eq!(
            transcript
                .iter()
                .filter(|e| matches!(e, AgentEventKind::Prompt(_)))
                .count(),
            1,
            "the queued prompt never ran"
        );
        assert!(
            !transcript
                .iter()
                .any(|e| matches!(e, AgentEventKind::Error(_))),
            "{transcript:?}"
        );
        let session = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(session.status, AgentStatus::Interrupted);
    }

    #[test]
    fn pr_texts() {
        assert_eq!(
            pr_text("Fix it\n\nBecause."),
            ("Fix it".into(), "Because.".into())
        );
        assert_eq!(pr_text("Two"), ("Two".into(), "".into()));
        let long = "word ".repeat(15);
        assert_eq!(
            pr_text(&format!("Three\n\n{}", long.trim_end())),
            (
                "Three".into(),
                format!("{}\nword", "word ".repeat(14).trim_end())
            )
        );
    }

    #[test]
    fn stack_branches() {
        assert_eq!(stack_branch("grenadine/agent/x", 0), "grenadine/agent/x");
        assert_eq!(stack_branch("grenadine/agent/x", 1), "grenadine/agent/x-2");
        assert_eq!(stack_branch("grenadine/agent/x", 2), "grenadine/agent/x-3");
    }

    #[test]
    fn finds_pr_urls() {
        let key = |repo: &str, number| PrKey {
            repo: repo.into(),
            number,
        };
        assert_eq!(
            pr_urls(
                "https://github.com/o/n/pull/12\nsee https://github.com/a/b/pull/3/files \
                 https://github.com/o/n/issues/4 https://github.com/o/n/pull/x"
            ),
            [key("o/n", 12), key("a/b", 3)]
        );
    }

    #[test]
    fn finds_opened_prs() {
        let bash = |id: &str, command: &str| AgentEventKind::ToolUse {
            id: id.into(),
            name: "Bash".into(),
            input: json!({ "command": command }).to_string(),
            parent: None,
        };
        let result = |id: &str, content: &str, is_error| AgentEventKind::ToolResult {
            id: id.into(),
            content: content.into(),
            is_error,
            patch: Vec::new(),
            images: Vec::new(),
        };
        let events = [
            bash(
                "1",
                "git push origin HEAD:refs/heads/x && gh pr create --head x",
            ),
            bash("2", "gh pr view 5"),
            // Only the results of `gh pr create` count.
            result("2", "https://github.com/o/n/pull/5", false),
            result("1", "https://github.com/o/n/pull/6\n", false),
            bash("3", "gh pr create --head y"),
            result("3", "https://github.com/o/n/pull/7 already exists", true),
            AgentEventKind::Landed(Landed::PullRequest {
                number: 8,
                url: "https://github.com/o/n/pull/8".into(),
                branch: "b".into(),
            }),
        ];
        let mut opened = OpenedPrs::default();
        let numbers: Vec<u64> = events
            .iter()
            .flat_map(|e| opened.see("o/n", e))
            .map(|k| k.number)
            .collect();
        assert_eq!(numbers, [6, 8]);
    }

    /// A claude that changes the worktree as its prompts say: `write`
    /// leaves `file` with `contents` uncommitted, `commit` commits it too,
    /// and the wrap-up's commit prompt commits everything. It ignores
    /// other prompts. Prompts are logged to `log`, and the arguments to
    /// `log`.args.
    fn wrap_up_claude(log: &Path) -> String {
        format!(
            r#"#!/bin/sh
echo "$@" >> {log}.args
{READ_PROMPT}
echo "$prompt" >> {log}
set -- $prompt
case "$1" in
  write) echo "$3" > "$2" ;;
  commit) echo "$3" > "$2" && git add -A && git commit -qm "Change $2" ;;
  Wrap) case "$prompt" in "{COMMIT_PROMPT}"|"{PR_COMMIT_PROMPT}") git add -A && git commit -qm "Wrapped up" ;; esac ;;
esac
echo '{{"type":"system","subtype":"init","session_id":"s","model":"claude-test"}}'
echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
"#,
            log = log.display()
        )
    }

    /// A state for wrap-up tests and the clone's directory, which commits
    /// need an identity in.
    fn wrap_up_state(fx: &crate::git::tests::Fixture, dir: &Path) -> (Arc<State>, PathBuf) {
        use crate::git::tests::run;
        let clone = fx.clone.path.clone();
        run(&clone, &["config", "user.name", "t"]);
        run(&clone, &["config", "user.email", "t@example.com"]);
        let state = state_with_claude(fx, dir, &wrap_up_claude(&dir.join("log")));
        (state, clone)
    }

    /// Starts a session with `prompt` and waits for its turn.
    async fn start(state: &Arc<State>, prompt: &str) -> AgentSession {
        let session = create(
            state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Claude,
                repo: "owner/name".into(),
                pr: None,
                prompt: prompt.into(),
                permission_mode: PermissionMode::from("auto"),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        wait_for_turns(state, &session.id, 1).await;
        // The turn built the worktree and set the base.
        state.db.agent(&session.id).unwrap().unwrap()
    }

    /// Records an open PR whose upstream head branch is at `head`, with
    /// the head fetched into the clone as a sync would have it.
    fn store_pr(
        state: &Arc<State>,
        fx: &crate::git::tests::Fixture,
        number: u64,
        branch: &str,
        head: &str,
    ) {
        store_pr_on(state, fx, number, branch, "main", head, None);
    }

    /// Records an open PR like `store_pr`, into `base` and in `stack`.
    fn store_pr_on(
        state: &Arc<State>,
        fx: &crate::git::tests::Fixture,
        number: u64,
        branch: &str,
        base: &str,
        head: &str,
        stack: Option<&Stack>,
    ) {
        use grenadine_core::api::{Version, VersionKind};
        crate::git::tests::run(
            &fx.clone.path,
            &[
                "fetch",
                "--quiet",
                "https://github.com/owner/name.git",
                branch,
            ],
        );
        let base_tip = fx
            .clone
            .fetch_branch(base, "refs/grenadine/test/base")
            .unwrap();
        let key = PrKey {
            repo: fx.clone.slug.clone(),
            number,
        };
        let mut versions = state.db.versions(&key).unwrap();
        if versions.last().is_none_or(|v| v.sha != head) {
            versions.push(Version {
                number: versions.len() as u32 + 1,
                sha: head.into(),
                merge_base: fx.clone.merge_base(&base_tip, head),
                kind: VersionKind::Initial,
                pushed_at: None,
                pushed_by: None,
                pushed_by_is_guess: false,
                missing: false,
            });
        }
        state
            .db
            .store_sync(
                &crate::db::PrMeta {
                    key: PrKey {
                        repo: fx.clone.slug.clone(),
                        number,
                    },
                    title: "t".into(),
                    body: String::new(),
                    author: "me".into(),
                    state: "OPEN".into(),
                    is_draft: false,
                    queued: false,
                    url: "u".into(),
                    created_at: "2026-01-01T00:00:00Z".into(),
                    updated_at: "2026-01-01T00:00:00Z".into(),
                    base_ref: base.into(),
                    head_ref: branch.into(),
                    head_oid: head.into(),
                    ci: None,
                    review: None,
                    review_error: None,
                },
                &versions,
                &[],
                stack,
                false,
                None,
            )
            .unwrap();
    }

    /// Records `landed` as an earlier landing that opened its PRs.
    fn record_opened(state: &Arc<State>, id: &str, landed: &Landed) {
        let session = state.db.agent(id).unwrap().unwrap();
        let prs: Vec<AssociatedPr> = landed
            .prs()
            .into_iter()
            .map(|pr| AssociatedPr {
                number: pr.number,
                url: pr.url,
                branch: pr.branch,
                opened: true,
                pushed: true,
                seen: None,
            })
            .collect();
        state.db.associate_prs(id, &session.repo, 0, &prs).unwrap();
        record_landed(state, id, landed).unwrap();
    }

    /// Starts a session from PR `number`'s head and waits for its turn.
    async fn start_from_pr(state: &Arc<State>, prompt: &str, number: u64) -> AgentSession {
        let session = create(
            state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Claude,
                repo: "owner/name".into(),
                pr: Some(number),
                prompt: prompt.into(),
                permission_mode: PermissionMode::from("auto"),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        wait_for_turns(state, &session.id, 1).await;
        // The turn built the worktree and set the base.
        state.db.agent(&session.id).unwrap().unwrap()
    }

    /// Wraps up the session and returns how it ended.
    async fn wrap(state: &Arc<State>, id: &str, target: WrapUpTarget) -> AgentEventKind {
        let req = WrapUp {
            target,
            permission_mode: PermissionMode::from("auto"),
            model: None,
        };
        assert!(wrap_up(state, id, req).await);
        wrapped(state, id).await
    }

    /// Waits for the session's wrap-up and returns how it ended.
    async fn wrapped(state: &Arc<State>, id: &str) -> AgentEventKind {
        for _ in 0..300 {
            let done = state
                .agents
                .with_live(id, |l| l.wrap_up.is_none() && !l.running);
            if done {
                let events = state.db.agent_events(id).unwrap();
                return events.into_iter().last().unwrap().kind;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the wrap-up didn't finish");
    }

    /// Waits for the session to be marked as needing input.
    async fn needs_input_marked(state: &State, id: &str) {
        for _ in 0..100 {
            if state.db.agent(id).unwrap().unwrap().needs_input {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("the session wasn't marked as needing input");
    }

    #[tokio::test]
    async fn wraps_up_after_the_running_turn() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, clone) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let id = &session.id;

        // The wrap-up waits for the turn and lands what it committed.
        send(
            &state,
            id,
            "commit b more".into(),
            PermissionMode::from("auto"),
            None,
        );
        let req = || WrapUp {
            target: WrapUpTarget::Checkout,
            permission_mode: PermissionMode::from("auto"),
            model: None,
        };
        assert!(wrap_up(&state, id, req()).await);
        // One wrap-up at a time.
        assert!(!wrap_up(&state, id, req()).await);
        let AgentEventKind::Landed(Landed::Checkout { sha }) = wrapped(&state, id).await else {
            panic!("{:?}", state.db.agent_events(id));
        };
        assert_eq!(run(&clone, &["rev-parse", "HEAD"]), sha);
        assert_eq!(std::fs::read_to_string(clone.join("b")).unwrap(), "more\n");
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
        assert!(!log.contains(COMMIT_PROMPT), "{log}");
    }

    #[tokio::test]
    async fn wraps_up_into_the_checkout() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, clone) = wrap_up_state(&fx, dir.path());

        // Claude is asked to commit what it left uncommitted first.
        let session = start(&state, "write b agent").await;
        let id = &session.id;
        let AgentEventKind::Landed(Landed::Checkout { sha }) =
            wrap(&state, id, WrapUpTarget::Checkout).await
        else {
            panic!("{:?}", state.db.agent_events(id));
        };
        assert_eq!(run(&clone, &["rev-parse", "HEAD"]), sha);
        assert_eq!(run(&clone, &["branch", "--show-current"]), "main");
        assert_eq!(std::fs::read_to_string(clone.join("b")).unwrap(), "agent\n");
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
        assert!(log.contains(COMMIT_PROMPT), "{log}");
        let landed = state.db.agent(id).unwrap().unwrap();
        assert_eq!(landed.landed, Some(Landed::Checkout { sha: sha.clone() }));
        assert_eq!(landed.base_sha, sha);
        assert_eq!(landed.status, AgentStatus::Idle);

        // The checkout moves on, detached. Wrapping up again rebases only
        // the new commit onto it.
        run(&clone, &["checkout", "-q", "--detach"]);
        let moved = commit(&clone, "c", "1\n");
        send(
            &state,
            id,
            "commit b more".into(),
            PermissionMode::from("auto"),
            None,
        );
        wait_for_turns(&state, id, 3).await;
        let AgentEventKind::Landed(Landed::Checkout { sha }) =
            wrap(&state, id, WrapUpTarget::Checkout).await
        else {
            panic!("{:?}", state.db.agent_events(id));
        };
        assert_eq!(run(&clone, &["rev-parse", "HEAD"]), sha);
        assert_eq!(run(&clone, &["branch", "--show-current"]), "");
        assert_eq!(run(&clone, &["rev-parse", "HEAD^"]), moved);
        assert_eq!(std::fs::read_to_string(clone.join("b")).unwrap(), "more\n");

        // Nothing new to land.
        assert_eq!(
            wrap(&state, id, WrapUpTarget::Checkout).await,
            AgentEventKind::WrapUpFailed("there are no commits to land".into())
        );
        // That's the user's to act on, until the next turn.
        needs_input_marked(&state, id).await;
        send(
            &state,
            id,
            "commit b again".into(),
            PermissionMode::from("auto"),
            None,
        );
        wait_for_turns(&state, id, 4).await;
        assert!(!state.db.agent(id).unwrap().unwrap().needs_input);
    }

    #[tokio::test]
    async fn asks_once_to_resolve_conflicts() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, clone) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit a agent").await;
        let before = commit(&clone, "a", "clone\n");

        // This claude ignores the request to rebase, so the second try
        // fails the same way.
        let AgentEventKind::WrapUpFailed(e) =
            wrap(&state, &session.id, WrapUpTarget::Checkout).await
        else {
            panic!("{:?}", state.db.agent_events(&session.id));
        };
        assert!(e.contains("conflict"), "{e}");
        // Whatever the fix turn said, the user has to step in.
        needs_input_marked(&state, &session.id).await;
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
        assert_eq!(
            log.matches("Wrap up: rebase your commits onto").count(),
            1,
            "{log}"
        );
        assert_eq!(run(&clone, &["rev-parse", "HEAD"]), before);
        let worktree = Path::new(&session.worktree);
        assert_eq!(fx.clone.worktree_unfinished(worktree).unwrap(), None);
    }

    #[tokio::test]
    async fn keeps_local_changes_in_the_checkout() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, clone) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        std::fs::write(clone.join("b"), "local\n").unwrap();
        let before = run(&clone, &["rev-parse", "HEAD"]);

        let event = wrap(&state, &session.id, WrapUpTarget::Checkout).await;
        assert!(
            matches!(event, AgentEventKind::WrapUpFailed(_)),
            "{event:?}"
        );
        assert_eq!(run(&clone, &["rev-parse", "HEAD"]), before);
        assert_eq!(std::fs::read_to_string(clone.join("b")).unwrap(), "local\n");
        assert_eq!(state.db.agent(&session.id).unwrap().unwrap().landed, None);
    }

    #[tokio::test]
    async fn pushes_the_branch_for_a_pr() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;

        // The test state's GitHub is unreachable, so only the push works.
        let err = land_now(
            &state,
            &session.id,
            WrapUpTarget::PullRequest,
            PrsRequest::default(),
            &begin_landing(&state, &session.id).unwrap(),
        )
        .await
        .unwrap_err();
        assert!(!format!("{err:#}").contains("no commits"), "{err:#}");
        let worktree = Path::new(&session.worktree);
        assert_eq!(
            run(
                &fx.upstream,
                &["rev-parse", &format!("refs/heads/{}", session.branch)]
            ),
            run(worktree, &["rev-parse", "HEAD"])
        );
    }

    #[tokio::test]
    async fn pushes_a_branch_per_commit() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let id = &session.id;
        send(
            &state,
            id,
            "commit c more".into(),
            PermissionMode::from("auto"),
            None,
        );
        // What's left uncommitted becomes a third commit once the
        // wrap-up asks the agent to commit it; the retried wrap-up then
        // asks it to name the new pull requests' branches instead of
        // pushing.
        send(
            &state,
            id,
            "write d last".into(),
            PermissionMode::from("auto"),
            None,
        );
        wait_for_turns(&state, id, 3).await;

        wrap(&state, id, WrapUpTarget::PullRequest).await;
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
        let commit_at = log
            .find(PR_COMMIT_PROMPT)
            .unwrap_or_else(|| panic!("{log}"));
        let naming_at = log
            .find("giving each new pull request a `branch`")
            .unwrap_or_else(|| panic!("{log}"));
        assert!(commit_at < naming_at, "{log}");
        // The naming handoff ends the wrap-up without a failure, and
        // nothing was pushed yet.
        assert!(state.agents.with_live(id, |l| l.wrap_up.is_none()));
        assert!(
            state
                .db
                .agent_events(id)
                .unwrap()
                .iter()
                .all(|e| !matches!(e.kind, AgentEventKind::WrapUpFailed(_)))
        );
        assert_eq!(
            run(&fx.upstream, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/main"
        );

        // The agent's update_prs then pushes. The test state's GitHub is
        // unreachable, so only the push works.
        let worktree = Path::new(&session.worktree);
        let specs = ["HEAD~2", "HEAD~", "HEAD"]
            .iter()
            .map(|rev| PrSpec {
                commit: run(worktree, &["rev-parse", rev]),
                pr: None,
                branch: None,
                ..PrSpec::default()
            })
            .collect();
        land_now(
            &state,
            id,
            WrapUpTarget::PullRequest,
            PrsRequest {
                prs: Some(specs),
                ..PrsRequest::default()
            },
            &begin_landing(&state, id).unwrap(),
        )
        .await
        .unwrap_err();
        let tip = |branch: &str| {
            run(
                &fx.upstream,
                &["rev-parse", &format!("refs/heads/{branch}")],
            )
        };
        let branch = &session.branch;
        assert_eq!(tip(branch), run(worktree, &["rev-parse", "HEAD~2"]));
        assert_eq!(
            tip(&format!("{branch}-2")),
            run(worktree, &["rev-parse", "HEAD~"])
        );
        assert_eq!(
            tip(&format!("{branch}-3")),
            run(worktree, &["rev-parse", "HEAD"])
        );
    }

    /// A `prs` entry's `branch` names the remote branch a new pull
    /// request's commit is pushed to.
    #[tokio::test]
    async fn pushes_to_the_branch_the_agent_picked() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let worktree = Path::new(&session.worktree);
        let sha = run(worktree, &["rev-parse", "HEAD"]);
        let specs = vec![PrSpec {
            commit: sha.clone(),
            pr: None,
            branch: Some("dev/someone/topic".into()),
            ..PrSpec::default()
        }];

        // The test state's GitHub is unreachable, so only the push works.
        land_now(
            &state,
            &session.id,
            WrapUpTarget::PullRequest,
            PrsRequest {
                prs: Some(specs),
                ..PrsRequest::default()
            },
            &begin_landing(&state, &session.id).unwrap(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            run(&fx.upstream, &["rev-parse", "refs/heads/dev/someone/topic"]),
            sha
        );
        assert_eq!(
            run(
                &fx.upstream,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    &format!("refs/heads/{}", session.branch)
                ],
            ),
            ""
        );
    }

    /// A `branch` that already exists on GitHub without being one of the
    /// session's is refused: pushing to it would move someone else's
    /// branch.
    #[tokio::test]
    async fn refuses_a_branch_already_on_github() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let worktree = Path::new(&session.worktree);
        run(&fx.upstream, &["branch", "dev/someone/taken"]);
        let specs = vec![PrSpec {
            commit: run(worktree, &["rev-parse", "HEAD"]),
            pr: None,
            branch: Some("dev/someone/taken".into()),
            ..PrSpec::default()
        }];

        let err = land_now(
            &state,
            &session.id,
            WrapUpTarget::PullRequest,
            PrsRequest {
                prs: Some(specs),
                ..PrsRequest::default()
            },
            &begin_landing(&state, &session.id).unwrap(),
        )
        .await
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("already exists on GitHub"), "{text}");
        assert!(text.contains("dev/someone/taken"), "{text}");
    }

    /// A `branch` that isn't a valid ref name is refused before anything
    /// is pushed.
    #[tokio::test]
    async fn refuses_an_invalid_branch_name() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let worktree = Path::new(&session.worktree);
        let specs = vec![PrSpec {
            commit: run(worktree, &["rev-parse", "HEAD"]),
            pr: None,
            branch: Some("bad..name".into()),
            ..PrSpec::default()
        }];

        let err = land_now(
            &state,
            &session.id,
            WrapUpTarget::PullRequest,
            PrsRequest {
                prs: Some(specs),
                ..PrsRequest::default()
            },
            &begin_landing(&state, &session.id).unwrap(),
        )
        .await
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("isn't a valid branch name"),
            "{err:#}"
        );
        assert_eq!(
            run(&fx.upstream, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/main"
        );
    }

    /// The page's wrap-up hands the naming of the new pull requests'
    /// branches to the agent instead of pushing.
    #[tokio::test]
    async fn wrap_up_asks_the_agent_to_name_branches() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;

        wrap(&state, &session.id, WrapUpTarget::PullRequest).await;
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
        assert!(
            log.contains("giving each new pull request a `branch`"),
            "{log}"
        );
        assert!(log.contains("update_prs"), "{log}");
        // Nothing was pushed; the agent's update_prs call lands the PRs.
        assert_eq!(
            run(&fx.upstream, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/main"
        );
        assert!(state.agents.with_live(&session.id, |l| l.wrap_up.is_none()));
    }

    /// A wrap-up whose plan only updates open pull requests pushes as
    /// before, without asking the agent for branch names.
    #[tokio::test]
    async fn wrap_up_updates_open_prs_without_naming() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let id = &session.id;
        let pr = Landed::PullRequest {
            number: 24,
            url: "https://github.com/owner/name/pull/24".into(),
            branch: session.branch.clone(),
        };
        record_opened(&state, id, &pr);

        let event = wrap(&state, id, WrapUpTarget::PullRequest).await;
        assert_eq!(event, AgentEventKind::Landed(pr));
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
        assert!(!log.contains("update_prs tool with `prs`"), "{log}");
        let worktree = Path::new(&session.worktree);
        assert_eq!(
            run(
                &fx.upstream,
                &["rev-parse", &format!("refs/heads/{}", session.branch)]
            ),
            run(worktree, &["rev-parse", "HEAD"])
        );
    }

    /// The naming prompt carries the `prs` mapping to pass: each commit
    /// bottom first, with `pr` where it updates an open pull request.
    #[tokio::test]
    async fn wrap_up_names_branches_with_an_open_pr() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let id = &session.id;
        let worktree = Path::new(&session.worktree);
        let pr = Landed::PullRequest {
            number: 24,
            url: "https://github.com/owner/name/pull/24".into(),
            branch: session.branch.clone(),
        };
        record_opened(&state, id, &pr);
        send(
            &state,
            id,
            "commit c more".into(),
            PermissionMode::from("auto"),
            None,
        );
        wait_for_turns(&state, id, 2).await;

        wrap(&state, id, WrapUpTarget::PullRequest).await;
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
        let bottom = run(worktree, &["rev-parse", "HEAD~"]);
        let top = run(worktree, &["rev-parse", "HEAD"]);
        let json = format!("[{{\"commit\":\"{bottom}\",\"pr\":24}},{{\"commit\":\"{top}\"}}]");
        assert!(log.contains(&format!("`prs` set to `{json}`")), "{log}");
        // The agent's update_prs call hasn't happened yet, so nothing
        // was pushed.
        assert_eq!(
            run(&fx.upstream, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/main"
        );
    }

    /// The session's own landing on the checkout, as `land_on_checkout`
    /// runs it inside the calling turn.
    #[tokio::test]
    async fn lands_now_into_the_checkout() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, clone) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let id = &session.id;

        let (Landed::Checkout { sha }, _) = land_now(
            &state,
            id,
            WrapUpTarget::Checkout,
            PrsRequest::default(),
            &begin_landing(&state, id).unwrap(),
        )
        .await
        .unwrap() else {
            panic!("expected a checkout landing");
        };
        assert_eq!(run(&clone, &["rev-parse", "HEAD"]), sha);
        let landed = state.db.agent(id).unwrap().unwrap();
        assert_eq!(landed.landed, Some(Landed::Checkout { sha: sha.clone() }));
        assert_eq!(landed.base_sha, sha);
        let event = state
            .db
            .agent_events(id)
            .unwrap()
            .last()
            .unwrap()
            .kind
            .clone();
        assert_eq!(event, AgentEventKind::Landed(Landed::Checkout { sha }));

        // A checkout the session's commits conflict with tells the agent
        // to rebase and call the tool again, without queuing a prompt.
        commit(&clone, "b", "clone\n");
        send(
            &state,
            id,
            "commit b more".into(),
            PermissionMode::from("auto"),
            None,
        );
        wait_for_turns(&state, id, 2).await;
        let err = land_now(
            &state,
            id,
            WrapUpTarget::Checkout,
            PrsRequest::default(),
            &begin_landing(&state, id).unwrap(),
        )
        .await
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("Rebase your commits onto"), "{text}");
        assert!(text.contains("call `land_on_checkout` again"), "{text}");
        let prompts = state
            .db
            .agent_events(id)
            .unwrap()
            .iter()
            .filter(|e| matches!(e.kind, AgentEventKind::Prompt(_)))
            .count();
        assert_eq!(prompts, 2);
    }

    /// A landing's PRs sync right away, so their pages don't wait for a
    /// poll. The test's GitHub is unreachable, so each sync ends in a
    /// stored error.
    #[tokio::test]
    async fn landed_prs_sync_right_away() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let pr = |number| LandedPr {
            number,
            url: format!("https://github.com/owner/name/pull/{number}"),
            branch: format!("b{number}"),
        };
        record_opened(&state, &session.id, &Landed::from_prs(vec![pr(24), pr(25)]));
        for number in [24, 25] {
            let key = PrKey {
                repo: "owner/name".into(),
                number,
            };
            tokio::time::timeout(Duration::from_secs(10), async {
                while state.db.pr_sync_error(&key).unwrap().is_none() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("#{number} wasn't synced"));
        }
    }

    /// `update_prs` pushes the session's commits to their PRs' branches,
    /// an amended one included.
    #[tokio::test]
    async fn updates_the_prs_it_opened() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let id = &session.id;
        let worktree = Path::new(&session.worktree);
        let tip = |branch: &str| {
            run(
                &fx.upstream,
                &["rev-parse", &format!("refs/heads/{branch}")],
            )
        };

        // An earlier landing opened the session's PR.
        let pr = Landed::PullRequest {
            number: 24,
            url: "https://github.com/owner/name/pull/24".into(),
            branch: session.branch.clone(),
        };
        record_opened(&state, id, &pr);
        run(worktree, &["commit", "--amend", "-qm", "Amended b"]);

        let (landed, _) = land_now(
            &state,
            id,
            WrapUpTarget::PullRequest,
            PrsRequest::default(),
            &begin_landing(&state, id).unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(landed, pr);
        assert_eq!(tip(&session.branch), run(worktree, &["rev-parse", "HEAD"]));
        assert_eq!(
            state.db.agent(id).unwrap().unwrap().landed,
            Some(pr.clone())
        );
        let event = state
            .db
            .agent_events(id)
            .unwrap()
            .last()
            .unwrap()
            .kind
            .clone();
        assert_eq!(event, AgentEventKind::Landed(pr));
    }

    /// A new commit's branch is pushed before its PR fails to open, and
    /// the PRs already open are kept.
    #[tokio::test]
    async fn pushes_new_commits_before_opening_their_prs() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let id = &session.id;
        let worktree = Path::new(&session.worktree);
        let tip = |branch: &str| {
            run(
                &fx.upstream,
                &["rev-parse", &format!("refs/heads/{branch}")],
            )
        };
        let pr = Landed::PullRequest {
            number: 24,
            url: "https://github.com/owner/name/pull/24".into(),
            branch: session.branch.clone(),
        };
        record_opened(&state, id, &pr);
        send(
            &state,
            id,
            "commit c more".into(),
            PermissionMode::from("auto"),
            None,
        );
        wait_for_turns(&state, id, 2).await;

        // The test state's GitHub is unreachable, so only the push works.
        let specs = vec![
            PrSpec {
                commit: run(worktree, &["rev-parse", "HEAD~"]),
                pr: Some(24),
                branch: None,
                ..PrSpec::default()
            },
            PrSpec {
                commit: run(worktree, &["rev-parse", "HEAD"]),
                pr: None,
                branch: None,
                ..PrSpec::default()
            },
        ];
        land_now(
            &state,
            id,
            WrapUpTarget::PullRequest,
            PrsRequest {
                prs: Some(specs),
                ..PrsRequest::default()
            },
            &begin_landing(&state, id).unwrap(),
        )
        .await
        .unwrap_err();
        assert_eq!(tip(&session.branch), run(worktree, &["rev-parse", "HEAD~"]));
        assert_eq!(
            tip(&format!("{}-2", session.branch)),
            run(worktree, &["rev-parse", "HEAD"])
        );
        assert_eq!(state.db.agent(id).unwrap().unwrap().landed, Some(pr));
    }

    /// A new PR whose `prs` entry names the top of two commits takes both:
    /// only its tip is pushed, to its branch.
    #[tokio::test]
    async fn pushes_a_new_pr_spanning_two_commits() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let id = &session.id;
        let worktree = Path::new(&session.worktree);
        let pr = Landed::PullRequest {
            number: 24,
            url: "https://github.com/owner/name/pull/24".into(),
            branch: session.branch.clone(),
        };
        record_opened(&state, id, &pr);
        for prompt in ["commit c more", "commit d last"] {
            send(
                &state,
                id,
                prompt.into(),
                PermissionMode::from("auto"),
                None,
            );
        }
        wait_for_turns(&state, id, 3).await;

        let specs = vec![
            PrSpec {
                commit: run(worktree, &["rev-parse", "HEAD~2"]),
                pr: Some(24),
                branch: None,
                ..PrSpec::default()
            },
            PrSpec {
                commit: run(worktree, &["rev-parse", "HEAD"]),
                pr: None,
                branch: Some("dev/me/both".into()),
                ..PrSpec::default()
            },
        ];
        // The test state's GitHub is unreachable, so only the push works.
        land_now(
            &state,
            id,
            WrapUpTarget::PullRequest,
            PrsRequest {
                prs: Some(specs),
                ..PrsRequest::default()
            },
            &begin_landing(&state, id).unwrap(),
        )
        .await
        .unwrap_err();
        let tip = |branch: &str| {
            run(
                &fx.upstream,
                &[
                    "for-each-ref",
                    "--format=%(objectname)",
                    &format!("refs/heads/{branch}"),
                ],
            )
        };
        assert_eq!(
            tip(&session.branch),
            run(worktree, &["rev-parse", "HEAD~2"])
        );
        assert_eq!(tip("dev/me/both"), run(worktree, &["rev-parse", "HEAD"]));
        assert_eq!(tip(&format!("{}-2", session.branch)), "");
    }

    /// Commits that reached the default branch since the session started
    /// aren't the session's own, so they aren't pushed or stacked.
    #[tokio::test]
    async fn update_prs_skips_commits_already_on_the_default_branch() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let id = &session.id;
        let worktree = Path::new(&session.worktree);
        let tip = |branch: &str| {
            run(
                &fx.upstream,
                &["rev-parse", &format!("refs/heads/{branch}")],
            )
        };

        // The session's worktree is rebased onto a default branch that
        // moved on since the session started.
        run(&fx.upstream, &["checkout", "-q", "main"]);
        commit(&fx.upstream, "c", "1\n");
        run(
            worktree,
            &[
                "fetch",
                "--quiet",
                "https://github.com/owner/name.git",
                "main",
            ],
        );
        run(worktree, &["rebase", "--quiet", "FETCH_HEAD"]);

        // The test state's GitHub is unreachable, so only the push works.
        land_now(
            &state,
            id,
            WrapUpTarget::PullRequest,
            PrsRequest::default(),
            &begin_landing(&state, id).unwrap(),
        )
        .await
        .unwrap_err();
        assert_eq!(tip(&session.branch), run(worktree, &["rev-parse", "HEAD"]));
        assert_eq!(
            run(
                &fx.upstream,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    &format!("refs/heads/{}-2", session.branch)
                ],
            ),
            ""
        );
    }

    /// A stack of open PRs `(number, parent, head)`, bottom first.
    fn open_stack(prs: &[(u64, Option<u64>, &str)]) -> Stack {
        Stack {
            base_ref: "main".into(),
            prs: prs
                .iter()
                .map(|(number, parent, head)| grenadine_core::api::StackPr {
                    number: *number,
                    title: "t".into(),
                    state: "OPEN".into(),
                    is_draft: false,
                    url: "u".into(),
                    updated_at: String::new(),
                    head_oid: (*head).into(),
                    parent: *parent,
                    queued: false,
                })
                .collect(),
            more_ancestors: false,
            more_descendants: false,
        }
    }

    /// Pushes a chain of PRs to the upstream: #40 on `pr-a` into main,
    /// #41 on `pr-b` into `pr-a`, then `extra`'s PRs, each `(number,
    /// branch, parent number, parent branch)`, and returns the heads by
    /// PR. Nothing is stored; the upstream is left on main.
    fn push_chain(
        fx: &crate::git::tests::Fixture,
        extra: &[(u64, &str, u64, &str)],
    ) -> BTreeMap<u64, String> {
        use crate::git::tests::{commit, run};
        let mut heads = BTreeMap::new();
        let prs = [(40, "pr-a", 0, "main"), (41, "pr-b", 40, "pr-a")];
        for (number, branch, _, base) in prs.iter().chain(extra) {
            run(&fx.upstream, &["checkout", "-q", base]);
            run(&fx.upstream, &["checkout", "-qb", branch]);
            heads.insert(
                *number,
                commit(&fx.upstream, &format!("f{number}"), &format!("{number}\n")),
            );
        }
        run(&fx.upstream, &["checkout", "-q", "main"]);
        heads
    }

    /// Stores each of `prs`, `(number, branch, parent number, base)`, with
    /// `stack`.
    fn store_chain(
        state: &Arc<State>,
        fx: &crate::git::tests::Fixture,
        heads: &BTreeMap<u64, String>,
        prs: &[(u64, &str, u64, &str)],
        stack: &Stack,
    ) {
        for (number, branch, _, base) in prs {
            store_pr_on(
                state,
                fx,
                *number,
                branch,
                base,
                &heads[number],
                Some(stack),
            );
        }
    }

    const CHAIN: [(u64, &str, u64, &str); 3] = [
        (40, "pr-a", 0, "main"),
        (41, "pr-b", 40, "pr-a"),
        (42, "pr-c", 41, "pr-b"),
    ];

    /// The stack of `CHAIN` with `heads`.
    fn chain_stack(heads: &BTreeMap<u64, String>) -> Stack {
        open_stack(&[
            (40, None, &heads[&40]),
            (41, Some(40), &heads[&41]),
            (42, Some(41), &heads[&42]),
        ])
    }

    /// A PR on the `Hub`.
    #[derive(Clone, Debug)]
    struct HubPr {
        state: &'static str,
        base: String,
        branch: String,
        title: String,
        body: String,
    }

    /// The parts of GitHub's API that `update_prs` uses, over the
    /// fixture's upstream repository, without stacked PRs.
    #[derive(Clone)]
    struct Hub {
        upstream: PathBuf,
        prs: Arc<std::sync::Mutex<BTreeMap<u64, HubPr>>>,
        /// How many more times it doesn't say where PRs stand.
        mute: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Hub {
        /// Starts a hub and has `state` use it.
        async fn start(fx: &crate::git::tests::Fixture, state: &mut Arc<State>) -> Hub {
            use axum::routing::post;
            use axum::{Json, Router};
            let hub = Hub {
                upstream: fx.upstream.clone(),
                prs: Arc::default(),
                mute: Arc::default(),
            };
            let (graphql, pulls) = (hub.clone(), hub.clone());
            let app = Router::new()
                .route(
                    "/graphql",
                    post(move |Json(r): Json<Value>| async move { Json(graphql.graphql(&r)) }),
                )
                .route(
                    "/repos/{owner}/{name}/pulls",
                    post(move |Json(r): Json<Value>| async move {
                        let text = |f: &str| r[f].as_str().unwrap().to_owned();
                        let mut prs = pulls.prs.lock().unwrap();
                        let number = prs.keys().max().map_or(1, |n| n + 1);
                        prs.insert(
                            number,
                            HubPr {
                                state: "OPEN",
                                base: text("base"),
                                branch: text("head"),
                                title: text("title"),
                                body: text("body"),
                            },
                        );
                        Json(
                            serde_json::json!({"number": number, "html_url": format!("u{number}")}),
                        )
                    }),
                );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let api = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(axum::serve(listener, app).into_future());
            Arc::get_mut(state).unwrap().github =
                crate::github::GitHub::new("token", &api).unwrap();
            hub
        }

        fn graphql(&self, request: &Value) -> Value {
            let (query, vars) = (request["query"].as_str().unwrap(), &request["variables"]);
            let mut prs = self.prs.lock().unwrap();
            let number = |id: &Value| id.as_str().and_then(|id| id.parse::<u64>().ok());
            if query.contains("closePullRequest") {
                prs.get_mut(&number(&vars["pr"]).unwrap()).unwrap().state = "CLOSED";
            } else if query.contains("baseRefName: $base") {
                let pr = prs.get_mut(&number(&vars["pr"]).unwrap()).unwrap();
                pr.base = vars["base"].as_str().unwrap().into();
            } else if let Some(n) = number(&vars["input"]["pullRequestId"]) {
                let pr = prs.get_mut(&n).unwrap();
                if let Some(title) = vars["input"]["title"].as_str() {
                    pr.title = title.into();
                }
                if let Some(body) = vars["input"]["body"].as_str() {
                    pr.body = body.into();
                }
            }
            let mut data = serde_json::json!({});
            if let Some(n) = vars["number"].as_u64() {
                let pr = prs.get(&n);
                data["repository"]["pullRequest"] = serde_json::json!({
                    "id": n.to_string(),
                    "title": pr.map(|pr| &pr.title),
                    "body": pr.map(|pr| &pr.body),
                });
            }
            for i in 0.. {
                let Some(branch) = vars[format!("r{i}")].as_str() else {
                    break;
                };
                assert!(query.contains("baseRefName: $r0"), "{query}");
                let on: Vec<Value> = prs
                    .iter()
                    .filter(|(_, pr)| pr.base == branch && pr.state != "CLOSED")
                    .map(|(n, pr)| serde_json::json!({"number": n, "state": pr.state}))
                    .collect();
                data["repository"][format!("p{i}")]["nodes"] = on.into();
            }
            use std::sync::atomic::Ordering::Relaxed;
            if vars["x0"].is_u64()
                && self
                    .mute
                    .fetch_update(Relaxed, Relaxed, |n| n.checked_sub(1))
                    .is_ok()
            {
                return serde_json::json!({"data": data});
            }
            for i in 0.. {
                let Some(n) = vars[format!("x{i}")].as_u64() else {
                    break;
                };
                if let Some(pr) = prs.get(&n) {
                    data[format!("p{i}")]["pullRequest"] = serde_json::json!({
                        "state": pr.state,
                        "mergeable": "MERGEABLE",
                        "title": pr.title,
                        "baseRefName": pr.base,
                        "headRefOid": self.tip(&pr.branch),
                    });
                }
            }
            serde_json::json!({"data": data})
        }

        /// Where `branch` is; empty when it's gone.
        fn tip(&self, branch: &str) -> String {
            crate::git::tests::run(
                &self.upstream,
                &[
                    "for-each-ref",
                    "--format=%(objectname)",
                    &format!("refs/heads/{branch}"),
                ],
            )
        }

        fn add(&self, number: u64, branch: &str, base: &str) {
            let pr = HubPr {
                state: "OPEN",
                base: base.into(),
                branch: branch.into(),
                title: "t".into(),
                body: String::new(),
            };
            self.prs.lock().unwrap().insert(number, pr);
        }

        fn pr(&self, number: u64) -> HubPr {
            self.prs.lock().unwrap()[&number].clone()
        }

        fn edit(&self, number: u64, f: impl FnOnce(&mut HubPr)) {
            f(self.prs.lock().unwrap().get_mut(&number).unwrap());
        }

        /// Someone else commits `file` to `branch`; returns its new tip.
        fn push(&self, branch: &str, file: &str) -> String {
            use crate::git::tests::{commit, run};
            run(&self.upstream, &["checkout", "-q", branch]);
            let tip = commit(&self.upstream, file, "theirs\n");
            run(&self.upstream, &["checkout", "-q", "main"]);
            tip
        }

        /// Someone else replaces `branch` with one commit of `file` on
        /// main; returns it.
        fn rewrite(&self, branch: &str, file: &str) -> String {
            crate::git::tests::run(&self.upstream, &["branch", "-f", branch, "main"]);
            self.push(branch, file)
        }
    }

    /// A state whose GitHub is a `Hub`.
    async fn hub_state(fx: &crate::git::tests::Fixture, dir: &Path) -> (Arc<State>, Hub) {
        let (mut state, _) = wrap_up_state(fx, dir);
        let hub = Hub::start(fx, &mut state).await;
        (state, hub)
    }

    /// `hub_state` with the PRs of `CHAIN` on GitHub and synced, and their
    /// heads.
    async fn hub_chain(
        fx: &crate::git::tests::Fixture,
        dir: &Path,
    ) -> (Arc<State>, Hub, BTreeMap<u64, String>) {
        let (state, hub) = hub_state(fx, dir).await;
        let heads = push_chain(fx, &CHAIN[2..]);
        store_chain(&state, fx, &heads, &CHAIN, &chain_stack(&heads));
        for (number, branch, _, base) in CHAIN {
            hub.add(number, branch, base);
        }
        (state, hub, heads)
    }

    fn entry(commit: &str, pr: impl Into<Option<u64>>) -> PrSpec {
        PrSpec {
            commit: commit.into(),
            pr: pr.into(),
            ..PrSpec::default()
        }
    }

    /// `update_prs` with `prs`, as `(commit, pr)`, and `close`, as when
    /// the user allows it.
    async fn update(
        state: &Arc<State>,
        id: &str,
        prs: &[(&str, u64)],
        close: &[u64],
    ) -> Result<(Landed, Vec<String>)> {
        let request = PrsRequest {
            prs: Some(prs.iter().map(|(c, pr)| entry(c, *pr)).collect()),
            close: close.to_vec(),
            tool_use: None,
        };
        let landing = begin_landing(state, id).unwrap();
        land_now(state, id, WrapUpTarget::PullRequest, request, &landing).await
    }

    /// The error of a refused `update`.
    async fn refused(state: &Arc<State>, id: &str, prs: &[(&str, u64)]) -> String {
        format!("{:#}", update(state, id, prs, &[]).await.unwrap_err())
    }

    /// The numbers of the PRs the session is associated with.
    fn associated(state: &State, id: &str) -> Vec<u64> {
        numbers(&state.db.associated_prs(id).unwrap())
    }

    fn seen(state: &State, id: &str, number: u64) -> Option<String> {
        let prs = state.db.associated_prs(id).unwrap();
        prs.into_iter().find(|p| p.number == number).unwrap().seen
    }

    /// Merges `what` into the worktree's HEAD, returning the new HEAD.
    fn merge(worktree: &Path, what: &str) -> String {
        use crate::git::tests::run;
        run(worktree, &["merge", "-q", "--no-edit", what]);
        run(worktree, &["rev-parse", "HEAD"])
    }

    /// Two sessions change one PR in turn: a push that doesn't contain the
    /// other's commit is refused, names the new head and changes nothing,
    /// and goes through once it was merged in (AGENT-STACK-PUSH-1, -3).
    #[tokio::test]
    async fn two_sessions_push_to_one_pr_in_turn() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub) = hub_state(&fx, dir.path()).await;
        // A opens the PR.
        let a = start(&state, "commit b agent").await;
        let a_tree = Path::new(&a.worktree);
        let request = PrsRequest {
            prs: Some(vec![PrSpec {
                branch: Some("topic".into()),
                ..entry(&run(a_tree, &["rev-parse", "HEAD"]), None)
            }]),
            ..PrsRequest::default()
        };
        let landing = begin_landing(&state, &a.id).unwrap();
        land_now(&state, &a.id, WrapUpTarget::PullRequest, request, &landing)
            .await
            .unwrap();
        drop(landing);
        let opened = hub.tip("topic");
        assert_eq!(seen(&state, &a.id, 1), Some(opened.clone()));

        // B starts from it and adds a commit, which goes to the PR.
        store_pr(&state, &fx, 1, "topic", &opened);
        let b = start_from_pr(&state, "look around", 1).await;
        let theirs = commit(Path::new(&b.worktree), "fix", "1\n");
        update(&state, &b.id, &[(&theirs, 1)], &[]).await.unwrap();
        assert_eq!(hub.tip("topic"), theirs);
        assert_eq!(hub.prs.lock().unwrap().len(), 1);
        // Nothing was taken from A.
        assert_eq!(associated(&state, &a.id), [1]);

        let mine = commit(a_tree, "more", "1\n");
        // Without `prs` it's refused for the same reason.
        let landing = begin_landing(&state, &a.id).unwrap();
        let err = land_now(
            &state,
            &a.id,
            WrapUpTarget::PullRequest,
            PrsRequest::default(),
            &landing,
        )
        .await
        .unwrap_err();
        drop(landing);
        assert!(format!("{err:#}").contains("Nothing was pushed"), "{err:#}");
        let text = refused(&state, &a.id, &[(&mine, 1)]).await;
        assert!(text.contains("Nothing was pushed"), "{text}");
        assert!(text.contains(&format!("#1 is at {theirs} now")), "{text}");
        assert!(text.contains(&format!("git merge {theirs}")), "{text}");
        assert_eq!(hub.tip("topic"), theirs);
        assert_eq!(seen(&state, &a.id, 1), Some(opened));

        // The refusal fetched the head.
        let fetched = run(a_tree, &["rev-parse", &format!("{STACK_REF}/1")]);
        assert_eq!(fetched, theirs);
        let merged = follow_advice(a_tree, &text);
        update(&state, &a.id, &[(&merged, 1)], &[]).await.unwrap();
        assert_eq!(hub.tip("topic"), merged);
        assert_eq!(seen(&state, &a.id, 1), Some(merged));
    }

    /// A rewrite goes through at the head the session last saw. Once
    /// someone else pushed it takes an ordinary push first, and joining
    /// again doesn't replace that (AGENT-STACK-PUSH-2, AGENT-STACK-JOIN-2).
    #[tokio::test]
    async fn a_rewrite_needs_the_head_last_seen() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub) = hub_state(&fx, dir.path()).await;
        run(&fx.upstream, &["checkout", "-qb", "topic"]);
        let head = commit(&fx.upstream, "p", "1\n");
        run(&fx.upstream, &["checkout", "-q", "main"]);
        hub.add(5, "topic", "main");
        store_pr(&state, &fx, 5, "topic", &head);
        let session = start_from_pr(&state, "look around", 5).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let amend = |message: &str| {
            run(tree, &["commit", "-q", "--amend", "-m", message]);
            run(tree, &["rev-parse", "HEAD"])
        };

        let first = amend("One");
        update(&state, id, &[(&first, 5)], &[]).await.unwrap();
        assert_eq!(hub.tip("topic"), first);

        let theirs = hub.push("topic", "q");
        let second = amend("Two");
        let text = refused(&state, id, &[(&second, 5)]).await;
        assert!(text.contains("takes two pushes"), "{text}");
        assert!(text.contains(&theirs), "{text}");
        assert_eq!(hub.tip("topic"), theirs);

        let session = state.db.agent(id).unwrap().unwrap();
        let prs = plan_join(&state, &session, &[5]).unwrap();
        let text = join_prs(&state, &session, prs, &[5]).await.unwrap();
        assert!(text.contains("last saw another head"), "{text}");
        assert_eq!(seen(&state, id, 5), Some(first.clone()));
        refused(&state, id, &[(&second, 5)]).await;

        // The work goes on top first, and then the rewrite goes through.
        run(tree, &["reset", "-q", "--hard", &first]);
        let merged = merge(tree, &theirs);
        update(&state, id, &[(&merged, 5)], &[]).await.unwrap();
        run(tree, &["reset", "-q", "--soft", "main"]);
        run(tree, &["commit", "-qm", "Squashed"]);
        let squashed = run(tree, &["rev-parse", "HEAD"]);
        update(&state, id, &[(&squashed, 5)], &[]).await.unwrap();
        assert_eq!(hub.tip("topic"), squashed);
    }

    /// After someone else rewrote the PR, the agent is told to put its
    /// unpushed commits onto the new head rather than to merge the replaced
    /// ones back.
    #[tokio::test]
    async fn a_pr_rewritten_by_someone_else_isnt_merged() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub) = hub_state(&fx, dir.path()).await;
        run(&fx.upstream, &["checkout", "-qb", "topic"]);
        let old = commit(&fx.upstream, "p", "1\n");
        run(&fx.upstream, &["checkout", "-q", "main"]);
        hub.add(5, "topic", "main");
        store_pr(&state, &fx, 5, "topic", &old);
        let session = start_from_pr(&state, "look around", 5).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let mine = commit(tree, "w", "1\n");

        let new = hub.rewrite("topic", "p2");
        let text = refused(&state, id, &[(&mine, 5)]).await;
        assert!(text.contains("Someone rewrote it"), "{text}");
        assert!(text.contains(&format!("#5 is at {new} now")), "{text}");
        assert!(!text.contains("git merge"), "{text}");
        assert_eq!(hub.tip("topic"), new);

        let mine = move_onto(tree, &new, &["w"]);
        update(&state, id, &[(&mine, 5)], &[]).await.unwrap();
        assert_eq!(hub.tip("topic"), mine);
        assert_eq!(run(&fx.upstream, &["rev-parse", "topic~1"]), new);
    }

    /// A push to a stack is refused as a whole when one PR moved, and goes
    /// through with the merges that bring everything together.
    #[tokio::test]
    async fn a_stack_that_moved_is_refused_as_a_whole() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 40).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        // A fix to #40, merged up the stack.
        let fix = |onto: &str| {
            run(tree, &["checkout", "-q", "--detach", onto]);
        };
        fix(&heads[&40]);
        let a = commit(tree, "fix", "1\n");
        fix(&heads[&41]);
        let b = merge(tree, &a);
        fix(&heads[&42]);
        let c = merge(tree, &b);

        let theirs = hub.push("pr-b", "theirs");
        let text = refused(&state, id, &[(&a, 40), (&b, 41), (&c, 42)]).await;
        assert!(text.contains(&format!("#41 is at {theirs}")), "{text}");
        assert!(!text.contains("#40 is at"), "{text}");
        assert_eq!(hub.tip("pr-a"), heads[&40]);
        assert_eq!(hub.tip("pr-c"), heads[&42]);

        // #41 without #40's fix isn't a stack.
        let text = refused(&state, id, &[(&a, 40), (&heads[&41], 41), (&c, 42)]).await;
        assert!(text.contains("doesn't contain"), "{text}");

        fix(&b);
        let b = merge(tree, &theirs);
        fix(&c);
        let c = merge(tree, &b);
        let (landed, _) = update(&state, id, &[(&a, 40), (&b, 41), (&c, 42)], &[])
            .await
            .unwrap();
        assert_eq!(landed.prs().len(), 3);
        assert_eq!(
            [hub.tip("pr-a"), hub.tip("pr-b"), hub.tip("pr-c")],
            [a, b, c]
        );
    }

    /// An entry's `title` and `description` replace the PR's text; without
    /// them it stays.
    #[tokio::test]
    async fn update_prs_sets_titles_and_descriptions() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 41).await;
        let mut prs = vec![entry(&heads[&41], 41), entry(&heads[&42], 42)];
        prs[0].title = Some(" New title ".into());
        prs[1].description = Some("word ".repeat(20));
        let request = PrsRequest {
            prs: Some(prs),
            ..PrsRequest::default()
        };
        let landing = begin_landing(&state, &session.id).unwrap();
        let target = WrapUpTarget::PullRequest;
        land_now(&state, &session.id, target, request, &landing)
            .await
            .unwrap();
        assert_eq!(hub.pr(41).title, "New title");
        assert_eq!(hub.pr(41).body, "");
        assert_eq!(hub.pr(42).title, "t");
        let line = |n| "word ".repeat(n).trim_end().to_owned();
        assert_eq!(hub.pr(42).body, format!("{}\n{}", line(14), line(6)));
        assert_eq!(hub.tip("pr-b"), heads[&41]);
    }

    /// A session started from a PR with a linear chain of PRs stacked on
    /// it is associated with all of them, its worktree at the top's head,
    /// and hears about each one's commits (AGENT-STACK-CHAIN-2).
    #[tokio::test]
    async fn a_session_started_below_a_stack_is_associated_with_all_of_it() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let heads = push_chain(&fx, &CHAIN[2..]);
        store_chain(&state, &fx, &heads, &CHAIN, &chain_stack(&heads));

        let session = start_from_pr(&state, "look around", 40).await;
        let prs = state.db.associated_prs(&session.id).unwrap();
        assert_eq!(numbers(&prs), [40, 41, 42]);
        for pr in &prs {
            assert_eq!(pr.seen.as_ref(), Some(&heads[&pr.number]));
            assert!(!pr.opened && !pr.pushed);
        }
        assert_eq!(session.pr, Some(40));
        assert_eq!(session.base_sha, heads[&42]);
        assert_eq!(
            run(Path::new(&session.worktree), &["rev-parse", "HEAD"]),
            heads[&42]
        );

        let ctx = session_pr(&state, &session).await.unwrap();
        let note = pr_note(&ctx, &prs);
        assert!(note.contains("is associated with it and them"), "{note}");
        assert!(note.contains(ADD_COMMITS), "{note}");
        assert!(
            note.contains(&format!(
                "#41 u on branch `pr-b`, commits {}..{}",
                heads[&40], heads[&41]
            )),
            "{note}"
        );
        assert!(note.contains("(#40, #41, #42)"), "{note}");
        // Nothing was pushed yet, so there's nothing landed to note.
        assert_eq!(landed_note(&session, &prs), None);
    }

    /// Where the PRs above the starting one fork, the session is
    /// associated with that one only, the note says so, and it joins one
    /// branch but not both (AGENT-STACK-FORK-1).
    #[tokio::test]
    async fn a_session_started_below_a_fork_has_its_pr_only() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let prs = [
            (40, "pr-a", 0, "main"),
            (41, "pr-b", 40, "pr-a"),
            (43, "pr-d", 40, "pr-a"),
        ];
        let heads = push_chain(&fx, &prs[2..]);
        let stack = open_stack(&[
            (40, None, &heads[&40]),
            (41, Some(40), &heads[&41]),
            (43, Some(40), &heads[&43]),
        ]);
        store_chain(&state, &fx, &heads, &prs, &stack);

        let session = start_from_pr(&state, "look around", 40).await;
        assert_eq!(associated(&state, &session.id), [40]);
        assert_eq!(session.base_sha, heads[&40]);
        let ctx = session_pr(&state, &session).await.unwrap();
        let own = state.db.associated_prs(&session.id).unwrap();
        let note = pr_note(&ctx, &own);
        assert!(note.contains("the stack forks: #41, #43"), "{note}");
        assert!(note.contains("manage_prs"), "{note}");

        let err = plan_join(&state, &session, &[41, 43]).unwrap_err();
        assert!(format!("{err:#}").contains("linear chain"), "{err:#}");
        let joined = plan_join(&state, &session, &[43]).unwrap();
        join_prs(&state, &session, joined, &[43]).await.unwrap();
        assert_eq!(associated(&state, &session.id), [40, 43]);
        // The other branch belongs to another session now.
        let err = plan_join(&state, &session, &[41]).unwrap_err();
        assert!(format!("{err:#}").contains("handoff"), "{err:#}");
    }

    /// `manage_prs` joins PRs of the session's chain at GitHub's head
    /// without taking them from the session that opened them, and refuses
    /// a gap (AGENT-STACK-CHAIN-1, AGENT-STACK-JOIN-1).
    #[tokio::test]
    async fn manage_prs_joins_without_taking() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        // Started before #41 and #42 were stacked on #40.
        let alone = open_stack(&[(40, None, &heads[&40])]);
        store_chain(&state, &fx, &heads, &CHAIN[..1], &alone);
        let session = start_from_pr(&state, "look around", 40).await;
        store_chain(&state, &fx, &heads, &CHAIN, &chain_stack(&heads));
        let other = start(&state, "other work").await;
        let theirs = |number: u64, branch: &str| LandedPr {
            number,
            url: "u".into(),
            branch: branch.into(),
        };
        let landed = Landed::from_prs(vec![theirs(41, "pr-b"), theirs(42, "pr-c")]);
        record_opened(&state, &other.id, &landed);

        let err = plan_join(&state, &session, &[42]).unwrap_err();
        assert!(format!("{err:#}").contains("contiguous"), "{err:#}");

        // The sync hasn't seen this push yet.
        let moved = hub.push("pr-c", "q");
        let prs = plan_join(&state, &session, &[41, 42]).unwrap();
        let text = join_prs(&state, &session, prs, &[41, 42]).await.unwrap();
        assert!(text.contains("HEAD wasn't changed"), "{text}");
        assert!(
            text.contains(&format!(
                "#42 u on branch `pr-c`: head {moved}, fetched as {STACK_REF}/42; not in HEAD yet"
            )),
            "{text}"
        );
        assert_eq!(
            run(&fx.clone.path, &["rev-parse", &format!("{STACK_REF}/42")]),
            moved
        );
        assert_eq!(associated(&state, &session.id), [40, 41, 42]);
        assert_eq!(seen(&state, &session.id, 42), Some(moved));
        let kept = state.db.associated_prs(&other.id).unwrap();
        assert_eq!(numbers(&kept), [41, 42]);
        assert!(kept.iter().all(|pr| pr.opened));
        let asked = state.db.agent_events(&session.id).unwrap();
        assert!(
            !asked
                .iter()
                .any(|e| matches!(e.kind, AgentEventKind::ApprovalRequested { .. }))
        );
    }

    /// A PR of another stack is refused, and the refusal points to a
    /// handoff.
    #[tokio::test]
    async fn manage_prs_refuses_another_stack() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = hub_chain(&fx, dir.path()).await;
        run(&fx.upstream, &["checkout", "-qb", "lone"]);
        let head = commit(&fx.upstream, "l", "1\n");
        run(&fx.upstream, &["checkout", "-q", "main"]);
        store_pr(&state, &fx, 20, "lone", &head);
        let session = start_from_pr(&state, "look around", 40).await;
        let err = plan_join(&state, &session, &[20]).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("handoff"), "{text}");
        assert!(text.contains("#40, #41, #42"), "{text}");
        let err = plan_join(&state, &session, &[99]).unwrap_err();
        assert!(
            format!("{err:#}").contains("hasn't synced #99 yet"),
            "{err:#}"
        );
        assert_eq!(associated(&state, &session.id), [40, 41, 42]);
    }

    /// A PR left out that the session didn't open stays open and the base
    /// of what's left, and the session is no longer associated with it.
    /// One it opened is closed and its branch deleted
    /// (AGENT-STACK-LEAVE-1).
    #[tokio::test]
    async fn update_prs_leaves_and_closes_prs() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let first = commit(tree, "n1", "1\n");
        let second = commit(tree, "n2", "1\n");
        let request = PrsRequest {
            prs: Some(vec![entry(&first, None), entry(&second, None)]),
            ..PrsRequest::default()
        };
        let landing = begin_landing(&state, id).unwrap();
        let target = WrapUpTarget::PullRequest;
        let (_, notes) = land_now(&state, id, target, request, &landing)
            .await
            .unwrap();
        drop(landing);
        assert!(notes.iter().any(|n| n.contains("Left #42")), "{notes:?}");
        assert_eq!(associated(&state, id), [43, 44]);
        let shown = state.db.agent_pr_list(id).unwrap();
        assert!(shown.iter().all(|p| p.key.number != 42));
        assert_eq!(
            (hub.pr(42).state, hub.tip("pr-c")),
            ("OPEN", heads[&42].clone())
        );
        assert_eq!(hub.pr(43).base, "pr-c");
        // Later pushes still know where the session's commits start.
        let third = commit(tree, "n3", "1\n");
        let landed = update(&state, id, &[(&first, 43), (&third, 44)], &[]).await;
        assert_eq!(landed.unwrap().0.prs().len(), 2);
        // Naming #42 needs joining it again.
        let text = refused(&state, id, &[(&heads[&42], 42), (&third, 44)]).await;
        assert!(text.contains("manage_prs"), "{text}");

        // The session opened #44, so it's closed.
        let branch = hub.pr(44).branch;
        run(tree, &["reset", "-q", "--hard", &first]);
        update(&state, id, &[(&first, 43)], &[]).await.unwrap();
        assert_eq!(
            (hub.pr(44).state, hub.tip(&branch)),
            ("CLOSED", String::new())
        );
        assert_eq!(hub.pr(43).state, "OPEN");
        assert_eq!(associated(&state, id), [43]);
    }

    /// Leaving out the middle one of three that the session didn't open is
    /// refused, leaving the bottom one isn't, and `close` closes one the
    /// session didn't open, without deleting its branch
    /// (AGENT-STACK-LEAVE-2, AGENT-STACK-CLOSE-1).
    #[tokio::test]
    async fn update_prs_refuses_to_split_a_chain_and_closes_by_name() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 40).await;
        let id = &session.id;
        let text = refused(&state, id, &[(&heads[&40], 40), (&heads[&42], 42)]).await;
        assert!(text.contains("leaving out #41 would split"), "{text}");
        assert_eq!(associated(&state, id), [40, 41, 42]);

        update(&state, id, &[(&heads[&41], 41), (&heads[&42], 42)], &[])
            .await
            .unwrap();
        assert_eq!(associated(&state, id), [41, 42]);
        assert_eq!(hub.pr(41).base, "pr-a");

        let err = update(&state, id, &[(&heads[&42], 42)], &[42])
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("both"), "{err:#}");
        // #42's commits contain #41's, which it takes over.
        update(&state, id, &[(&heads[&42], 42)], &[41])
            .await
            .unwrap();
        assert_eq!((hub.pr(41).state, hub.pr(42).state), ("CLOSED", "OPEN"));
        assert_eq!(hub.pr(42).base, "pr-a");
        assert_eq!(hub.tip("pr-b"), heads[&41]);
        assert_eq!(associated(&state, id), [42]);

        // Closing the last one needs no `prs`.
        let landing = begin_landing(&state, id).unwrap();
        let request = PrsRequest {
            close: vec![42],
            ..PrsRequest::default()
        };
        let target = WrapUpTarget::PullRequest;
        land_now(&state, id, target, request, &landing)
            .await
            .unwrap();
        assert_eq!(hub.pr(42).state, "CLOSED");
        assert!(associated(&state, id).is_empty());
        // That landed nothing, so the session still shows what it did land.
        let landed = state.db.agent(id).unwrap().unwrap().landed.unwrap();
        assert_eq!(landed.prs()[0].number, 42);
    }

    /// A session started from a PR goes on pushing to it after the PR's
    /// base branch moved, whether that's the trunk or the PR below, and
    /// also once that PR was squash-merged (AGENT-STACK-PUSH-1).
    #[tokio::test]
    async fn a_moved_base_branch_doesnt_stop_later_pushes() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;

        // The trunk moves below #40.
        let session = start_from_pr(&state, "look around", 40).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let c = commit(tree, "w1", "1\n");
        let stack = |c: &str| {
            [
                (heads[&40].clone(), 40),
                (heads[&41].clone(), 41),
                (c.to_owned(), 42),
            ]
        };
        let push = async |c: &str| {
            let prs = stack(c);
            let prs: Vec<(&str, u64)> = prs.iter().map(|(c, n)| (c.as_str(), *n)).collect();
            update(&state, id, &prs, &[]).await.unwrap();
            assert_eq!(hub.tip("pr-c"), c);
        };
        push(&c).await;
        // Without that the whole stack can be pushed again too.
        push(&commit(tree, "w2", "1\n")).await;
        let trunk = commit(&fx.upstream, "m", "1\n");
        push(&commit(tree, "w3", "1\n")).await;
        // Merging the trunk in is fine, and so is what comes after it.
        run(
            tree,
            &["fetch", "-q", "https://github.com/owner/name.git", "main"],
        );
        push(&merge(tree, &trunk)).await;
        commit(&fx.upstream, "m", "2\n");
        push(&commit(tree, "w4", "1\n")).await;

        // #41's branch moves below #42.
        let top = hub.tip("pr-c");
        store_pr_on(&state, &fx, 42, "pr-c", "pr-b", &top, None);
        let session = start_from_pr(&state, "look around", 42).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let first = commit(tree, "x1", "1\n");
        update(&state, id, &[(&first, 42)], &[]).await.unwrap();
        hub.push("pr-b", "q");
        let second = commit(tree, "x2", "1\n");
        update(&state, id, &[(&second, 42)], &[]).await.unwrap();
        assert_eq!(hub.tip("pr-c"), second);
        // Someone rewrites it, before each of two pushes.
        for file in ["x3", "x4"] {
            hub.rewrite("pr-b", &format!("their-{file}"));
            let next = commit(tree, file, "1\n");
            update(&state, id, &[(&next, 42)], &[]).await.unwrap();
            assert_eq!(hub.tip("pr-c"), next);
        }

        // The session leaves #42 for a PR on it, and #42 is squash-merged.
        let new = commit(tree, "n1", "1\n");
        let request = PrsRequest {
            prs: Some(vec![entry(&new, None)]),
            ..PrsRequest::default()
        };
        let landing = begin_landing(&state, id).unwrap();
        land_now(&state, id, WrapUpTarget::PullRequest, request, &landing)
            .await
            .unwrap();
        drop(landing);
        assert_eq!(associated(&state, id), [43]);
        run(&fx.upstream, &["merge", "-q", "--squash", "pr-c"]);
        run(&fx.upstream, &["commit", "-qm", "squashed"]);
        hub.edit(42, |pr| pr.state = "MERGED");
        hub.edit(43, |pr| pr.base = "main".into());
        let newer = commit(tree, "n2", "1\n");
        update(&state, id, &[(&newer, 43)], &[]).await.unwrap();
        assert_eq!(hub.tip(&hub.pr(43).branch), newer);
    }

    /// A new PR still isn't opened on a history that its base branch
    /// doesn't have anymore: it would show the replaced commits.
    #[tokio::test]
    async fn a_new_pr_on_a_rewritten_branch_is_refused() {
        use crate::git::tests::commit;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        let new = commit(Path::new(&session.worktree), "n", "1\n");
        let onto = hub.rewrite("pr-c", "theirs");
        let request = PrsRequest {
            prs: Some(vec![entry(&new, None)]),
            ..PrsRequest::default()
        };
        let landing = begin_landing(&state, &session.id).unwrap();
        let target = WrapUpTarget::PullRequest;
        let err = land_now(&state, &session.id, target, request, &landing)
            .await
            .unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("commits of #40, #41, #42"), "{err}");
        assert!(err.contains(&format!("onto {onto}")), "{err}");
    }

    /// A session with `n` new PRs on #42, which it left, and its commits.
    async fn with_new_prs(state: &Arc<State>, n: usize) -> (AgentSession, Vec<String>) {
        use crate::git::tests::commit;
        let session = start_from_pr(state, "look around", 42).await;
        let commits: Vec<String> = (0..n)
            .map(|i| commit(Path::new(&session.worktree), &format!("n{i}"), "1\n"))
            .collect();
        let request = PrsRequest {
            prs: Some(commits.iter().map(|c| entry(c, None)).collect()),
            ..PrsRequest::default()
        };
        let landing = begin_landing(state, &session.id).unwrap();
        let target = WrapUpTarget::PullRequest;
        land_now(state, &session.id, target, request, &landing)
            .await
            .unwrap();
        (session, commits)
    }

    /// The branch of a PR that's closed stays while someone else's PR is
    /// stacked on it, also one the last sync doesn't know, and when
    /// someone else pushed to it (AGENT-STACK-LEAVE-1).
    #[tokio::test]
    async fn a_closed_prs_branch_stays_while_others_need_it() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let (session, commits) = with_new_prs(&state, 3).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        assert_eq!(associated(&state, id), [43, 44, 45]);
        let branches = [44, 45].map(|n| hub.pr(n).branch);
        run(&fx.upstream, &["branch", "theirs", &branches[0]]);
        hub.add(50, "theirs", &branches[0]);
        let theirs = hub.push(&branches[1], "q");

        run(tree, &["reset", "-q", "--hard", &commits[0]]);
        let (_, notes) = update(&state, id, &[(&commits[0], 43)], &[]).await.unwrap();
        assert_eq!([44, 45].map(|n| hub.pr(n).state), ["CLOSED", "CLOSED"]);
        assert_eq!(hub.tip(&branches[0]), commits[1]);
        assert_eq!(hub.tip(&branches[1]), theirs);
        let noted = |text: &str| notes.iter().any(|n| n.contains(text));
        assert!(noted("which #50 is stacked on"), "{notes:?}");
        assert!(noted("Kept #45's branch"), "{notes:?}");
        assert!(noted(&theirs), "{notes:?}");
        assert_eq!(hub.pr(50).state, "OPEN");
    }

    /// A call that only closes PRs has to name each one the session
    /// opened, but may leave the others.
    #[tokio::test]
    async fn closing_only_names_every_pr_it_closes() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let (session, _) = with_new_prs(&state, 2).await;
        let id = &session.id;
        let err = update(&state, id, &[], &[43, 43]).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("#44, which this session opened, would be closed"),
            "{err:#}"
        );
        assert_eq!([43, 44].map(|n| hub.pr(n).state), ["OPEN", "OPEN"]);
        update(&state, id, &[], &[43, 44]).await.unwrap();
        assert_eq!([43, 44].map(|n| hub.pr(n).state), ["CLOSED", "CLOSED"]);

        let session = start_from_pr(&state, "look around", 41).await;
        update(&state, &session.id, &[], &[42]).await.unwrap();
        assert_eq!([41, 42].map(|n| hub.pr(n).state), ["OPEN", "CLOSED"]);
        assert!(associated(&state, &session.id).is_empty());
    }

    /// A call that only closes PRs doesn't hide a merge: the next push
    /// still has the agent follow it.
    #[tokio::test]
    async fn closing_only_leaves_a_merge_to_the_next_push() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 40).await;
        let id = &session.id;
        run(&fx.upstream, &["merge", "-q", "--squash", "pr-a"]);
        run(&fx.upstream, &["commit", "-qm", "squashed"]);
        hub.edit(40, |pr| pr.state = "MERGED");
        update(&state, id, &[], &[41, 42]).await.unwrap();
        assert_eq!(associated(&state, id), [40]);

        commit(Path::new(&session.worktree), "w", "1\n");
        let landing = begin_landing(&state, id).unwrap();
        let target = WrapUpTarget::PullRequest;
        let err = land_now(&state, id, target, PrsRequest::default(), &landing)
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("#40 merged into main"),
            "{err:#}"
        );
    }

    /// Opens one PR with `commit`, returning its number.
    async fn open_one(state: &Arc<State>, id: &str, commit: &str) -> Result<u64> {
        let request = PrsRequest {
            prs: Some(vec![entry(commit, None)]),
            ..PrsRequest::default()
        };
        let landing = begin_landing(state, id).unwrap();
        let (landed, _) = land_now(state, id, WrapUpTarget::PullRequest, request, &landing).await?;
        Ok(landed.prs()[0].number)
    }

    /// The files that PR `number` shows on GitHub.
    fn files(hub: &Hub, number: u64) -> Vec<String> {
        let pr = hub.pr(number);
        let range = format!("refs/heads/{}...refs/heads/{}", pr.base, pr.branch);
        let out = crate::git::tests::run(&hub.upstream, &["diff", "--name-only", &range]);
        out.lines().map(str::to_owned).collect()
    }

    /// Runs the git commands that `advice` has, as they are.
    fn follow_advice(tree: &Path, advice: &str) -> String {
        use crate::git::tests::run;
        let commands: Vec<&str> = advice
            .split('`')
            .skip(1)
            .step_by(2)
            .filter_map(|quoted| quoted.strip_prefix("git "))
            .collect();
        assert!(!commands.is_empty(), "{advice}");
        for command in commands {
            run(tree, &command.split(' ').collect::<Vec<_>>());
        }
        run(tree, &["rev-parse", "HEAD"])
    }

    /// Puts the commits with the subjects `own` onto `target`, as an agent
    /// does that knows which are its own.
    fn move_onto(tree: &Path, target: &str, own: &[&str]) -> String {
        use crate::git::tests::run;
        let log = run(
            tree,
            &["log", "--reverse", "--topo-order", "--format=%H %s"],
        );
        let own = log.lines().filter_map(|line| {
            let (sha, subject) = line.split_once(' ').unwrap();
            own.contains(&subject).then(|| sha.to_owned())
        });
        let own: Vec<String> = own.collect();
        run(tree, &["reset", "-q", "--keep", target]);
        for sha in own {
            run(tree, &["cherry-pick", &sha]);
        }
        run(tree, &["rev-parse", "HEAD"])
    }

    /// Asks for a PR with a new commit of `file` and checks that it's
    /// refused, naming `base`'s tip as what the session's own commits have
    /// to go onto. Puts `own` and the new one there and opens the PR,
    /// which has to go into `base` and show only their files.
    async fn open_moved(
        state: &Arc<State>,
        hub: &Hub,
        session: &AgentSession,
        base: &str,
        own: &[&str],
        file: &str,
    ) -> u64 {
        let tree = Path::new(&session.worktree);
        let new = crate::git::tests::commit(tree, file, "1\n");
        let err = open_one(state, &session.id, &new).await.unwrap_err();
        let err = format!("{err:#}");
        let target = hub.tip(base);
        assert!(err.contains(&format!("onto {target}")), "{err}");
        let mut own = own.to_vec();
        own.push(file);
        let new = move_onto(tree, &target, &own);
        let n = open_one(state, &session.id, &new).await.unwrap();
        assert_eq!(hub.pr(n).base, base);
        own.sort();
        assert_eq!(files(hub, n), own);
        n
    }

    /// Joins `n`, with its head merged into the worktree.
    async fn rejoin(state: &Arc<State>, session: &AgentSession, n: u64) {
        let session = state.db.agent(&session.id).unwrap().unwrap();
        let prs = plan_join(state, &session, &[n]).unwrap();
        join_prs(state, &session, prs, &[n]).await.unwrap();
        merge(Path::new(&session.worktree), &format!("{STACK_REF}/{n}"));
    }

    /// Why a new PR of `commit` is refused; it names `others` as the PRs
    /// whose commits it would show.
    async fn refused_others(state: &Arc<State>, id: &str, commit: &str, others: &str) -> String {
        let err = format!("{:#}", open_one(state, id, commit).await.unwrap_err());
        let shows = format!("ould show commits of {others}\n");
        assert!(err.contains(&shows), "{others}: {err}");
        err
    }

    /// Once the PRs that the session's work sits on aren't its own, a new
    /// PR into the trunk would show their commits, so it's refused. It goes
    /// on top of one that's joined again, or into the trunk once only the
    /// session's own commits are on that (AGENT-STACK-CHAIN-4).
    #[tokio::test]
    async fn a_new_pr_doesnt_show_the_commits_of_prs_the_session_left() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        // #43 on #42, which was left, is closed.
        let (session, _) = with_new_prs(&state, 1).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        update(&state, id, &[], &[43]).await.unwrap();
        let new = commit(tree, "a1", "1\n");
        let err = refused_others(&state, id, &new, "#40, #41, #42").await;
        assert!(err.contains("manage_prs"), "{err}");
        rejoin(&state, &session, 42).await;
        let n = open_one(&state, id, &new).await.unwrap();
        assert_eq!(hub.pr(n).base, "pr-c");
        assert_eq!(files(&hub, n), ["a1", "n0"]);
        update(&state, id, &[], &[n]).await.unwrap();
        open_moved(&state, &hub, &session, "main", &["n0", "a1"], "a2").await;

        // Closing #42 while leaving #41, whose head HEAD goes back to; then
        // to the one below that, which the session never had.
        let session = start_from_pr(&state, "look around", 41).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        update(&state, id, &[], &[42]).await.unwrap();
        for (n, others) in [(41, "#40, #41"), (40, "#40")] {
            run(tree, &["reset", "-q", "--hard", &heads[&n]]);
            let new = commit(tree, "b1", "1\n");
            refused_others(&state, id, &new, others).await;
        }
    }

    /// The commits of a branch that's gone don't come along into the trunk,
    /// whoever closed the PRs, and also not those merged in since the
    /// session started.
    #[tokio::test]
    async fn a_new_pr_doesnt_bring_the_commits_of_a_branch_thats_gone() {
        use crate::git::tests::run;
        // The session closed its PR on #42.
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let (session, _) = with_new_prs(&state, 1).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let theirs = hub.push("pr-c", "theirs");
        run(
            tree,
            &["fetch", "-q", "https://github.com/owner/name.git", "pr-c"],
        );
        let merged = merge(tree, &theirs);
        update(&state, id, &[(&merged, 43)], &[]).await.unwrap();
        update(&state, id, &[], &[43]).await.unwrap();
        hub.edit(42, |pr| pr.state = "CLOSED");
        // The hub reads a PR's head from its branch.
        run(&fx.upstream, &["branch", "-m", "pr-c", "was-c"]);
        open_moved(&state, &hub, &session, "main", &["n0"], "a1").await;

        // Someone else closed #42, which the session never pushed to, and
        // the one below.
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        for n in [41, 42] {
            hub.edit(n, |pr| pr.state = "CLOSED");
        }
        run(&fx.upstream, &["branch", "-m", "pr-b", "was-b"]);
        open_moved(&state, &hub, &session, "main", &["f42"], "a1").await;
    }

    /// A PR that someone else closed is replaced by a new one on the same
    /// base, unless HEAD started over from the trunk.
    #[tokio::test]
    async fn a_new_pr_replaces_a_closed_one() {
        use crate::git::tests::{commit, run};
        for (over, base) in [(false, "pr-b"), (true, "main")] {
            let fx = crate::git::tests::fixture();
            let dir = tempfile::tempdir().unwrap();
            let (state, hub, _) = hub_chain(&fx, dir.path()).await;
            let session = start_from_pr(&state, "look around", 42).await;
            let tree = Path::new(&session.worktree);
            hub.edit(42, |pr| pr.state = "CLOSED");
            if over {
                run(tree, &["reset", "-q", "--hard", "main"]);
            }
            let new = commit(tree, "a1", "1\n");
            let n = open_one(&state, &session.id, &new).await.unwrap();
            assert_eq!(hub.pr(n).base, base);
            assert_eq!(
                files(&hub, n),
                if over { vec!["a1"] } else { vec!["a1", "f42"] }
            );
        }
    }

    /// Landing on the checkout rebases the work off the PRs it was on, so
    /// more of it goes into the trunk. When their commits were landed too,
    /// it's refused as before.
    #[tokio::test]
    async fn a_new_pr_after_landing_on_the_checkout() {
        use crate::git::tests::commit;
        for local in [true, false] {
            let fx = crate::git::tests::fixture();
            let dir = tempfile::tempdir().unwrap();
            let (state, hub, _) = hub_chain(&fx, dir.path()).await;
            let (session, _) = with_new_prs(&state, 1).await;
            let (id, tree) = (&session.id, Path::new(&session.worktree));
            update(&state, id, &[], &[43]).await.unwrap();
            if local {
                commit(&fx.clone.path, "local", "1\n");
            }
            let landing = begin_landing(&state, id).unwrap();
            let request = PrsRequest::default();
            land_now(&state, id, WrapUpTarget::Checkout, request, &landing)
                .await
                .unwrap();
            drop(landing);
            let new = commit(tree, "a1", "1\n");
            if !local {
                refused_others(&state, id, &new, "#40, #41, #42").await;
                continue;
            }
            let n = open_one(&state, id, &new).await.unwrap();
            assert_eq!(hub.pr(n).base, "main");
            assert_eq!(files(&hub, n), ["a1", "local", "n0"]);
        }
    }

    /// Joins #42 again, which a sync saw since it was rewritten, below #43
    /// if the session still has that. HEAD stays.
    async fn rejoin_rewritten(
        state: &Arc<State>,
        fx: &crate::git::tests::Fixture,
        hub: &Hub,
        id: &str,
    ) {
        let head = hub.tip("pr-c");
        let own = associated(state, id);
        if own.is_empty() {
            store_pr_on(state, fx, 42, "pr-c", "pr-b", &head, None);
        } else {
            let branch = hub.pr(43).branch;
            let tip = hub.tip(&branch);
            let stack = open_stack(&[(42, None, &head), (43, Some(42), &tip)]);
            store_pr_on(state, fx, 42, "pr-c", "pr-b", &head, Some(&stack));
            store_pr_on(state, fx, 43, &branch, "pr-c", &tip, Some(&stack));
        }
        let session = state.db.agent(id).unwrap().unwrap();
        let prs = plan_join(state, &session, &[42]).unwrap();
        join_prs(state, &session, prs, &[42]).await.unwrap();
        assert_eq!(associated(state, id).first(), Some(&42));
    }

    /// Commits that someone replaced by rewriting a branch stay out of new
    /// PRs on it: whether the session pushed since it started or not, when
    /// it leaves the rewritten PR, joins it again, or joined another one on
    /// top of its own.
    #[tokio::test]
    async fn a_new_pr_doesnt_show_replaced_commits() {
        use crate::git::tests::{commit, run};
        // The session never pushed, and #42 synced after the rewrite.
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        hub.rewrite("pr-b", "theirs");
        store_pr_on(&state, &fx, 42, "pr-c", "pr-b", &heads[&42], None);
        hub.edit(42, |pr| pr.state = "CLOSED");
        open_moved(&state, &hub, &session, "pr-b", &["f42"], "a1").await;

        for joins in ["none", "above", "again", "left"] {
            let fx = crate::git::tests::fixture();
            let dir = tempfile::tempdir().unwrap();
            let (state, hub, _) = hub_chain(&fx, dir.path()).await;
            let (session, _) = with_new_prs(&state, 1).await;
            let (id, tree) = (&session.id, Path::new(&session.worktree));
            hub.rewrite("pr-c", "theirs");
            let more = commit(tree, "more", "1\n");
            update(&state, id, &[(&more, 43)], &[]).await.unwrap();
            if joins == "left" {
                // It's joined again, and left by closing the one on it.
                rejoin_rewritten(&state, &fx, &hub, id).await;
                update(&state, id, &[], &[43]).await.unwrap();
            } else if joins == "above" {
                let branch = hub.pr(43).branch;
                run(&fx.upstream, &["branch", "pr-d", &more]);
                hub.add(44, "pr-d", &branch);
                let stack = open_stack(&[(43, None, &more), (44, Some(43), &more)]);
                store_pr_on(&state, &fx, 43, &branch, "pr-c", &more, Some(&stack));
                store_pr_on(&state, &fx, 44, "pr-d", &branch, &more, Some(&stack));
                rejoin(&state, &session, 44).await;
                update(&state, id, &[], &[43, 44]).await.unwrap();
            } else {
                update(&state, id, &[], &[43]).await.unwrap();
            }
            if joins == "again" {
                rejoin_rewritten(&state, &fx, &hub, id).await;
            }
            let base = if joins == "again" { "pr-c" } else { "main" };
            open_moved(&state, &hub, &session, base, &["n0", "more"], "a1").await;
        }

        // Leaving #42 in the call that opens a PR on it.
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        hub.rewrite("pr-c", "theirs");
        open_moved(&state, &hub, &session, "pr-c", &[], "a1").await;
    }

    /// Where a PR of the session went on GitHub counts, not where it was
    /// when the session last pushed or it last synced.
    #[tokio::test]
    async fn a_new_pr_follows_a_retarget_on_github() {
        use crate::git::tests::{commit, run};
        // #43 is retargeted to the trunk, and merged, closed, or replaced.
        for end in ["merged", "closed", "replaced"] {
            let fx = crate::git::tests::fixture();
            let dir = tempfile::tempdir().unwrap();
            let (state, hub, _) = hub_chain(&fx, dir.path()).await;
            let (session, _) = with_new_prs(&state, 1).await;
            let branch = hub.pr(43).branch;
            hub.edit(43, |pr| pr.base = "main".into());
            if end == "merged" {
                run(&fx.upstream, &["merge", "-q", "--squash", &branch]);
                run(&fx.upstream, &["commit", "-qm", "squashed"]);
                hub.edit(43, |pr| pr.state = "MERGED");
            } else if end == "closed" {
                hub.edit(43, |pr| pr.state = "CLOSED");
            }
            let own: &[&str] = if end == "merged" { &[] } else { &["n0"] };
            open_moved(&state, &hub, &session, "main", own, "a1").await;
        }

        // #42 is retargeted, which no sync saw, pushed to and closed, and
        // the PR it was on merges.
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        hub.edit(42, |pr| pr.base = "main".into());
        let more = commit(tree, "more", "1\n");
        update(&state, id, &[(&more, 42)], &[]).await.unwrap();
        hub.edit(42, |pr| pr.state = "CLOSED");
        hub.edit(41, |pr| pr.state = "MERGED");
        open_moved(&state, &hub, &session, "main", &["f42", "more"], "a1").await;
    }

    /// Work on top of a PR that merged goes onto where that merged, without
    /// that PR's commits.
    #[tokio::test]
    async fn a_new_pr_leaves_a_merged_ones_commits_behind() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let (session, _) = with_new_prs(&state, 1).await;
        let branch = hub.pr(43).branch;
        hub.push(&branch, "n0");
        run(&fx.upstream, &["checkout", "-q", "pr-c"]);
        run(&fx.upstream, &["merge", "-q", "--squash", &branch]);
        run(&fx.upstream, &["commit", "-qm", "squashed"]);
        run(&fx.upstream, &["checkout", "-q", "main"]);
        hub.edit(43, |pr| pr.state = "MERGED");
        open_moved(&state, &hub, &session, "pr-c", &[], "a1").await;
    }

    /// A PR below the starting one or a joined one that never synced is
    /// synced then, so that its commits are known, also once they're
    /// replaced.
    #[tokio::test]
    async fn getting_a_pr_syncs_the_ones_below() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let heads = push_chain(&fx, &[]);
        let stack = open_stack(&[(40, None, &heads[&40]), (41, Some(40), &heads[&41])]);
        store_pr_on(&state, &fx, 41, "pr-b", "pr-a", &heads[&41], Some(&stack));
        start_from_pr(&state, "look around", 41).await;
        // The test state's GitHub is unreachable, so the sync fails.
        let synced = async |state: &Arc<State>| {
            let key = PrKey {
                repo: "owner/name".into(),
                number: 40,
            };
            tokio::time::timeout(Duration::from_secs(10), async {
                while state.db.pr_sync_error(&key).unwrap().is_none() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        };
        synced(&state).await;

        // So does joining it.
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        store_pr_on(&state, &fx, 41, "pr-b", "pr-a", &heads[&41], Some(&stack));
        let session = start(&state, "look around").await;
        plan_join(&state, &session, &[41]).unwrap();
        synced(&state).await;
    }

    /// The commits of PRs that the session closed in an earlier call are
    /// still its own: they can go into a new PR, also when the trunk moved
    /// or someone else has a PR with the same head.
    #[tokio::test]
    async fn a_closed_prs_commits_go_into_a_new_one_later() {
        use crate::git::tests::commit;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 40).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        update(&state, id, &[], &[40, 41, 42]).await.unwrap();
        store_pr_on(&state, &fx, 50, "pr-c", "main", &heads[&42], None);
        commit(&fx.upstream, "trunk", "1\n");
        let new = commit(tree, "a1", "1\n");
        let n = open_one(&state, id, &new).await.unwrap();
        assert_eq!(hub.pr(n).base, "main");
        assert_eq!(files(&hub, n), ["a1", "f40", "f41", "f42"]);
    }

    /// A merge below the PR that a new one goes on is that PR's business.
    #[tokio::test]
    async fn a_merge_below_a_left_pr_doesnt_stop_a_new_one() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 40).await;
        run(&fx.upstream, &["merge", "-q", "--squash", "pr-a"]);
        run(&fx.upstream, &["commit", "-qm", "squashed"]);
        hub.edit(40, |pr| pr.state = "MERGED");
        hub.edit(41, |pr| pr.base = "main".into());
        hub.push("pr-c", "theirs");
        let new = commit(Path::new(&session.worktree), "a1", "1\n");
        let n = open_one(&state, &session.id, &new).await.unwrap();
        assert_eq!(hub.pr(n).base, "pr-c");
        assert_eq!(files(&hub, n), ["a1"]);
    }

    /// Squash-merges PR `number` on GitHub into its base; returns the
    /// base's new tip.
    fn squash_merge(hub: &Hub, number: u64) -> String {
        use crate::git::tests::run;
        let pr = hub.pr(number);
        run(&hub.upstream, &["checkout", "-q", &pr.base]);
        run(&hub.upstream, &["merge", "-q", "--squash", &pr.branch]);
        run(&hub.upstream, &["commit", "-qm", "squashed"]);
        let tip = run(&hub.upstream, &["rev-parse", "HEAD"]);
        run(&hub.upstream, &["checkout", "-q", "main"]);
        hub.edit(number, |pr| pr.state = "MERGED");
        tip
    }

    /// A merge counts for the PRs that go into the same branch, whatever
    /// else the call leaves, and the refusal names the branch that GitHub
    /// says each PR went into.
    #[tokio::test]
    async fn a_merge_counts_where_it_went() {
        use crate::git::tests::{commit, run};
        // #43 went into the branch of #42, which the call leaves.
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let n0 = commit(tree, "n0", "1\n");
        let request = PrsRequest {
            prs: Some(vec![entry(&heads[&42], 42), entry(&n0, None)]),
            ..PrsRequest::default()
        };
        let landing = begin_landing(&state, id).unwrap();
        let target = WrapUpTarget::PullRequest;
        land_now(&state, id, target, request, &landing)
            .await
            .unwrap();
        drop(landing);
        let tip = squash_merge(&hub, 43);
        let new = commit(tree, "a1", "1\n");
        let err = format!("{:#}", open_one(&state, id, &new).await.unwrap_err());
        assert_eq!(hub.pr(43).base, "pr-c");
        assert!(err.contains("#43 merged into pr-c\n"), "{err}");
        assert!(
            err.contains(&format!("onto {tip}, the tip of pr-c")),
            "{err}"
        );
        assert_eq!(associated(&state, id), [42, 43]);
        let new = move_onto(tree, &tip, &["a1"]);
        let n = open_one(&state, id, &new).await.unwrap();
        assert_eq!(
            (hub.pr(n).base, files(&hub, n)),
            ("pr-c".into(), vec!["a1".into()])
        );

        // #40 went into main, where the kept #41 goes; #42 above is left.
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 40).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        run(tree, &["reset", "-q", "--hard", &heads[&41]]);
        let tip = squash_merge(&hub, 40);
        hub.edit(41, |pr| pr.base = "main".into());
        let text = refused(&state, id, &[(&heads[&41], 41)]).await;
        assert!(text.contains("#40 merged into main\n"), "{text}");
        assert!(text.contains("open pull requests, #41:"), "{text}");
        assert!(text.contains(&tip), "{text}");
        assert_eq!(associated(&state, id), [40, 41, 42]);
        let merged = follow_advice(tree, &text);
        update(&state, id, &[(&merged, 41)], &[]).await.unwrap();
        assert_eq!(hub.tip("pr-b"), merged);
    }

    /// Merges into another PR's branch don't stop a push elsewhere: to the
    /// PR they went into, when its base moved, or a new one on the trunk.
    #[tokio::test]
    async fn a_merge_elsewhere_doesnt_stop_a_push() {
        use crate::git::tests::{commit, run};
        for starts_over in [false, true] {
            let fx = crate::git::tests::fixture();
            let dir = tempfile::tempdir().unwrap();
            let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
            let session = start_from_pr(&state, "look around", 41).await;
            let (id, tree) = (&session.id, Path::new(&session.worktree));
            if starts_over {
                update(&state, id, &[(&heads[&42], 42)], &[]).await.unwrap();
            }
            let tip = squash_merge(&hub, 42);
            hub.push("pr-a", "theirs");
            commit(&fx.upstream, "trunk", "1\n");
            let from = if starts_over { "main" } else { "pr-b" };
            run(
                tree,
                &["fetch", "-q", "https://github.com/owner/name.git", from],
            );
            if starts_over {
                run(tree, &["reset", "-q", "--hard", &heads[&40]]);
                run(tree, &["reset", "-q", "--hard", "HEAD~1"]);
                let new = commit(tree, "a1", "1\n");
                let n = open_one(&state, id, &new).await.unwrap();
                assert_eq!(hub.pr(n).base, "main");
                assert_eq!(files(&hub, n), ["a1"]);
            } else {
                merge(tree, &tip);
                let new = commit(tree, "a1", "1\n");
                update(&state, id, &[(&new, 41)], &[]).await.unwrap();
                assert_eq!(hub.tip("pr-b"), new);
            }
        }
    }

    /// A new PR on top of one that the session keeps doesn't show other
    /// PRs' commits either. The refusal names the commit it goes on.
    #[tokio::test]
    async fn a_new_pr_on_a_kept_one_doesnt_show_others_commits() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start(&state, "commit w agent").await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let w = run(tree, &["rev-parse", "HEAD"]);
        let own = open_one(&state, id, &w).await.unwrap();
        merge(tree, &heads[&42]);
        let push = async |tip: &str| {
            let request = PrsRequest {
                prs: Some(vec![entry(&w, own), entry(tip, None)]),
                ..PrsRequest::default()
            };
            let landing = begin_landing(&state, id).unwrap();
            land_now(&state, id, WrapUpTarget::PullRequest, request, &landing).await
        };
        let err = push(&commit(tree, "a1", "1\n")).await.unwrap_err();
        let err = format!("{err:#}");
        let branch = hub.pr(own).branch;
        let reason = format!("into {branch} would show commits of #40, #41, #42\n");
        assert!(err.contains(&reason), "{err}");
        assert!(err.contains(&format!("onto {w}, which")), "{err}");
        assert!(!err.contains("manage_prs"), "{err}");
        let (landed, _) = push(&move_onto(tree, &w, &["a1"])).await.unwrap();
        let n = landed.prs()[1].number;
        assert_eq!(
            (hub.pr(n).base, files(&hub, n)),
            (branch, vec!["a1".into()])
        );
    }

    /// A new PR below one that the session keeps doesn't show other PRs'
    /// commits either.
    #[tokio::test]
    async fn a_new_pr_below_a_kept_one_doesnt_show_others_commits() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start(&state, "commit w agent").await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let w = run(tree, &["rev-parse", "HEAD"]);
        let own = open_one(&state, id, &w).await.unwrap();
        let push = async |prep: &str| {
            let top = merge(tree, &w);
            let request = PrsRequest {
                prs: Some(vec![entry(prep, None), entry(&top, own)]),
                ..PrsRequest::default()
            };
            let landing = begin_landing(&state, id).unwrap();
            land_now(&state, id, WrapUpTarget::PullRequest, request, &landing).await
        };
        let main = hub.tip("main");
        run(tree, &["reset", "-q", "--hard", &main]);
        run(tree, &["merge", "-q", "--no-ff", "--no-edit", &heads[&42]]);
        let err = push(&commit(tree, "prep", "1\n")).await.unwrap_err();
        let err = format!("{err:#}");
        let reason = "into main would show commits of #40, #41, #42\n";
        assert!(err.contains(reason), "{err}");
        assert!(err.contains(&format!("onto {main}, which")), "{err}");
        run(tree, &["reset", "-q", "--hard", &main]);
        let (landed, _) = push(&commit(tree, "prep", "1\n")).await.unwrap();
        let n = landed.prs()[0].number;
        assert_eq!(
            (hub.pr(n).base, files(&hub, n)),
            ("main".into(), vec!["prep".into()])
        );
        assert_eq!(hub.pr(own).base, hub.pr(n).branch);
    }

    /// When the session's PRs went into different branches, a new one goes
    /// where the top one went.
    #[tokio::test]
    async fn a_new_pr_goes_where_the_top_one_went() {
        use crate::git::tests::commit;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let request = PrsRequest {
            prs: Some(vec![
                entry(&heads[&42], 42),
                entry(&commit(tree, "n0", "1\n"), None),
            ]),
            ..PrsRequest::default()
        };
        let landing = begin_landing(&state, id).unwrap();
        land_now(&state, id, WrapUpTarget::PullRequest, request, &landing)
            .await
            .unwrap();
        drop(landing);
        hub.edit(43, |pr| pr.base = "main".into());
        let tip = squash_merge(&hub, 43);
        hub.edit(42, |pr| pr.state = "CLOSED");
        let new = commit(tree, "a1", "1\n");
        let err = format!("{:#}", open_one(&state, id, &new).await.unwrap_err());
        assert!(err.contains("#43 merged into main\n"), "{err}");
        assert!(
            err.contains(&format!("onto {tip}, the tip of main")),
            "{err}"
        );
        let new = move_onto(tree, &tip, &["a1"]);
        let n = open_one(&state, id, &new).await.unwrap();
        assert_eq!(
            (hub.pr(n).base, files(&hub, n)),
            ("main".into(), vec!["a1".into()])
        );
    }

    /// A new PR that builds on one the call forgot is refused, and naming
    /// that one, as the refusal says, puts it below the new one.
    #[tokio::test]
    async fn a_new_pr_on_a_forgotten_one_says_which() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 41).await;
        let id = &session.id;
        let tree = Path::new(&session.worktree);
        let new = crate::git::tests::commit(tree, "a1", "1\n");
        let push = async |mut prs: Vec<PrSpec>| {
            prs.push(entry(&new, None));
            let request = PrsRequest {
                prs: Some(prs),
                ..PrsRequest::default()
            };
            let landing = begin_landing(&state, id).unwrap();
            land_now(&state, id, WrapUpTarget::PullRequest, request, &landing).await
        };
        let err = push(vec![entry(&heads[&41], 41)]).await.unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.contains("into pr-b would show commits of #42\n"),
            "{err}"
        );
        assert!(err.contains("This call leaves out #42."), "{err}");
        assert!(err.contains("name it in `prs`, below the new"), "{err}");
        assert_eq!(associated(&state, id), [41, 42]);
        push(vec![entry(&heads[&41], 41), entry(&heads[&42], 42)])
            .await
            .unwrap();
        assert_eq!(hub.pr(43).base, "pr-c");
        assert_eq!(files(&hub, 43), ["a1"]);
    }

    /// PRs that merged one into another count where the last one went, each
    /// named with its own branch.
    #[tokio::test]
    async fn merges_are_followed_through_each_other() {
        use crate::git::tests::commit;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 40).await;
        for n in [42, 41, 40] {
            squash_merge(&hub, n);
        }
        let new = commit(Path::new(&session.worktree), "a1", "1\n");
        let err = open_one(&state, &session.id, &new).await.unwrap_err();
        let reason = "#40 merged into main, #41 merged into pr-a, #42 merged into pr-b\n";
        assert!(format!("{err:#}").contains(reason), "{err:#}");
        open_moved(&state, &hub, &session, "main", &["a1"], "a2").await;
    }

    /// What the bottom PR's base has isn't another PR's anymore for a new
    /// PR further up either.
    #[tokio::test]
    async fn the_base_may_be_merged_in_above_a_kept_pr() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let theirs = hub.push("pr-b", "theirs");
        store_pr_on(&state, &fx, 41, "pr-b", "pr-a", &theirs, None);
        run(
            tree,
            &["fetch", "-q", "https://github.com/owner/name.git", "pr-b"],
        );
        merge(tree, &theirs);
        let request = PrsRequest {
            prs: Some(vec![
                entry(&heads[&42], 42),
                entry(&commit(tree, "a1", "1\n"), None),
            ]),
            ..PrsRequest::default()
        };
        let landing = begin_landing(&state, id).unwrap();
        land_now(&state, id, WrapUpTarget::PullRequest, request, &landing)
            .await
            .unwrap();
        assert_eq!(hub.pr(43).base, "pr-c");
    }

    /// Commits of a PR that the session left count as that PR's when it
    /// merged newer ones in, and when both sides merged the trunk in.
    #[tokio::test]
    async fn merges_dont_hide_the_commits_of_a_left_pr() {
        use crate::git::tests::{commit, run};
        let fetch = |tree: &Path, branch: &str| {
            let url = "https://github.com/owner/name.git";
            run(tree, &["fetch", "-q", url, branch]);
        };
        // Someone else's commit on #42 is in HEAD when #42 is left.
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let theirs = hub.push("pr-c", "theirs");
        fetch(tree, "pr-c");
        merge(tree, &theirs);
        let n = open_one(&state, id, &commit(tree, "n0", "1\n"))
            .await
            .unwrap();
        assert_eq!(files(&hub, n), ["n0"]);
        update(&state, id, &[], &[n]).await.unwrap();
        open_moved(&state, &hub, &session, "main", &["n0"], "a1").await;

        // Both #42 and the session's #43 get the trunk merged in.
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let (session, _) = with_new_prs(&state, 1).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let trunk = commit(&fx.upstream, "trunk", "1\n");
        fetch(tree, "main");
        let merged = merge(tree, &trunk);
        update(&state, id, &[(&merged, 43)], &[]).await.unwrap();
        run(&fx.upstream, &["checkout", "-q", "pr-c"]);
        run(&fx.upstream, &["merge", "-q", "--no-edit", "main"]);
        run(&fx.upstream, &["checkout", "-q", "main"]);
        rejoin_rewritten(&state, &fx, &hub, id).await;
        update(&state, id, &[], &[43]).await.unwrap();
        open_moved(&state, &hub, &session, "main", &["n0"], "a1").await;
    }

    /// The trunk's commits in HEAD aren't another PR's, also when they are
    /// the head of one that merged there.
    #[tokio::test]
    async fn a_new_pr_may_have_the_trunk_merged_in() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        let tree = Path::new(&session.worktree);
        let trunk = commit(&fx.upstream, "trunk", "1\n");
        store_pr(&state, &fx, 30, "main", &trunk);
        run(
            tree,
            &["fetch", "-q", "https://github.com/owner/name.git", "main"],
        );
        merge(tree, &trunk);
        let new = commit(tree, "a1", "1\n");
        let n = open_one(&state, &session.id, &new).await.unwrap();
        assert_eq!(hub.pr(n).base, "pr-c");
    }

    /// After someone rewrote PRs of a stack, the refusal says which ones
    /// and where they are, and assigns no commits to them, with `prs` or
    /// without.
    #[tokio::test]
    async fn a_rewritten_stack_leaves_the_commits_to_the_agent() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 41).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        run(tree, &["checkout", "-q", "--detach", &heads[&41]]);
        let low = commit(tree, "for41", "1\n");
        run(tree, &["checkout", "-q", "--detach", &heads[&42]]);
        merge(tree, &low);
        let high = commit(tree, "for42", "1\n");
        // Someone else rewrote #42 only.
        let new_head = hub.rewrite("pr-c", "theirs");
        let with = refused(&state, id, &[(&low, 41), (&high, 42)]).await;
        let landing = begin_landing(&state, id).unwrap();
        let target = WrapUpTarget::PullRequest;
        let without = land_now(&state, id, target, PrsRequest::default(), &landing).await;
        drop(landing);
        for text in [with, format!("{:#}", without.unwrap_err())] {
            assert!(
                text.contains(&format!("#42 is at {new_head} now")),
                "{text}"
            );
            assert!(!text.contains("#41 is at"), "{text}");
            assert!(!text.contains("cherry-pick"), "{text}");
            assert!(!text.contains(&high), "{text}");
        }
        move_onto(tree, &new_head, &["for42"]);
        let high = merge(tree, &low);
        update(&state, id, &[(&low, 41), (&high, 42)], &[])
            .await
            .unwrap();
        assert_eq!([hub.tip("pr-b"), hub.tip("pr-c")], [low, high]);
    }

    /// The commits of a PR that merged after the session left it stay out
    /// of the trunk's new PR.
    #[tokio::test]
    async fn a_new_pr_after_the_one_below_merged() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let (session, _) = with_new_prs(&state, 1).await;
        update(&state, &session.id, &[], &[43]).await.unwrap();
        run(&fx.upstream, &["merge", "-q", "--squash", "pr-c"]);
        run(&fx.upstream, &["commit", "-qm", "squashed"]);
        hub.edit(42, |pr| pr.state = "MERGED");
        open_moved(&state, &hub, &session, "main", &["n0"], "a1").await;
    }

    /// A session from a trunk that's newer than the stack joins one of its
    /// PRs, merges it in as told, and pushes to it: that only adds commits
    /// (AGENT-STACK-PUSH-1).
    #[tokio::test]
    async fn pushes_to_a_joined_pr_below_a_newer_trunk() {
        use crate::git::tests::{commit, run};
        for resets in [false, true] {
            let fx = crate::git::tests::fixture();
            let dir = tempfile::tempdir().unwrap();
            let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
            let trunk = commit(&fx.upstream, "m1", "1\n");
            let prompt = if resets {
                "look around"
            } else {
                "commit w agent"
            };
            let session = start(&state, prompt).await;
            let (id, tree) = (&session.id, Path::new(&session.worktree));
            assert_eq!(session.base_sha, trunk);
            rejoin(&state, &session, 42).await;
            if resets {
                run(tree, &["reset", "-q", "--keep", &heads[&42]]);
                commit(tree, "w", "1\n");
                merge(tree, &trunk);
            }
            let new = commit(tree, "a1", "1\n");
            update(&state, id, &[(&new, 42)], &[]).await.unwrap();
            assert_eq!(hub.tip("pr-c"), new);
            run(tree, &["merge-base", "--is-ancestor", &heads[&42], &new]);

            // A new PR on top of it, which it leaves, has its own only.
            let n = open_one(&state, id, &commit(tree, "a2", "1\n"))
                .await
                .unwrap();
            assert_eq!(hub.pr(n).base, "pr-c");
            assert_eq!(files(&hub, n), ["a2"]);

            // Another session replaces the PR it joined.
            let session = start(&state, "look around").await;
            let (id, tree) = (&session.id, Path::new(&session.worktree));
            rejoin(&state, &session, 42).await;
            let new = commit(tree, "a3", "1\n");
            update(&state, id, &[(&new, 42)], &[]).await.unwrap();
            let request = PrsRequest {
                prs: Some(vec![entry(&new, None)]),
                close: vec![42],
                tool_use: None,
            };
            let landing = begin_landing(&state, id).unwrap();
            let (landed, _) = land_now(&state, id, WrapUpTarget::PullRequest, request, &landing)
                .await
                .unwrap();
            let n = landed.prs()[0].number;
            assert_eq!(hub.pr(n).base, "pr-b");
            assert!(files(&hub, n).contains(&"a3".to_owned()));
        }
    }

    /// Following the advice about commits that go nowhere gets a push
    /// through, whether they're on the trunk already or in no entry.
    #[tokio::test]
    async fn advice_about_surplus_commits_works() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub) = hub_state(&fx, dir.path()).await;
        let session = start(&state, "commit w agent").await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let fix = commit(&fx.upstream, "fix", "1\n");
        run(
            tree,
            &["fetch", "-q", "https://github.com/owner/name.git", "main"],
        );
        run(tree, &["cherry-pick", &fix]);
        let land = async || {
            let landing = begin_landing(&state, id).unwrap();
            let target = WrapUpTarget::PullRequest;
            land_now(&state, id, target, PrsRequest::default(), &landing).await
        };
        let text = format!("{:#}", land().await.unwrap_err());
        assert!(text.contains("already on main"), "{text}");
        let tip = move_onto(tree, &hub.tip("main"), &["Change w"]);
        land().await.unwrap();
        assert_eq!(
            (hub.tip(&hub.pr(1).branch), files(&hub, 1)),
            (tip, vec!["w".into()])
        );

        let more = commit(tree, "more", "1\n");
        commit(tree, "surplus", "1\n");
        let text = refused(&state, id, &[(&more, 1)]).await;
        assert!(text.contains("would go into no pull request"), "{text}");
        assert_eq!(follow_advice(tree, &text), more);
        update(&state, id, &[(&more, 1)], &[]).await.unwrap();
        assert_eq!(files(&hub, 1), ["more", "w"]);
    }

    /// A new PR on top of one the call leaves needs HEAD to build on that.
    #[tokio::test]
    async fn a_new_pr_needs_the_commits_of_the_one_it_goes_on() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        for to in ["main", &heads[&41]] {
            let session = start_from_pr(&state, "look around", 42).await;
            let tree = Path::new(&session.worktree);
            run(tree, &["reset", "-q", "--hard", to]);
            let new = crate::git::tests::commit(tree, "a1", "1\n");
            let err = open_one(&state, &session.id, &new).await.unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains("doesn't have the commits of #42"), "{err}");
            assert!(err.contains("handoff"), "{err}");
            assert_eq!(associated(&state, &session.id), [42]);
            let new = follow_advice(tree, &err);
            let n = open_one(&state, &session.id, &new).await.unwrap();
            assert_eq!(hub.pr(n).base, "pr-c");
            assert_eq!(files(&hub, n), ["a1"]);
        }
    }

    /// The commits of both lines count after the PR below was rewritten and
    /// the work moved onto its new commits.
    #[tokio::test]
    async fn the_commits_of_a_rewritten_pr_stay_out_too() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let (session, _) = with_new_prs(&state, 1).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let new_head = hub.rewrite("pr-c", "theirs");
        rejoin_rewritten(&state, &fx, &hub, id).await;
        update(&state, id, &[], &[43]).await.unwrap();
        for (head, others) in [(&heads[&42], "#40, #41, #42"), (&new_head, "#42")] {
            crate::git::tests::run(tree, &["reset", "-q", "--hard", head]);
            let new = crate::git::tests::commit(tree, "a1", "1\n");
            refused_others(&state, id, &new, others).await;
        }
        open_moved(&state, &hub, &session, "main", &["a1"], "a2").await;
    }

    /// Joining PRs below the session's own makes their commits its own.
    #[tokio::test]
    async fn joining_below_makes_the_commits_the_sessions() {
        use crate::git::tests::commit;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let session = start(&state, "look around").await;
        let id = &session.id;
        for n in [42, 41] {
            rejoin(&state, &session, n).await;
        }
        for n in [41, 42] {
            hub.edit(n, |pr| pr.state = "CLOSED");
        }
        let new = commit(Path::new(&session.worktree), "a1", "1\n");
        let n = open_one(&state, id, &new).await.unwrap();
        assert_eq!(hub.pr(n).base, "pr-a");
        assert_eq!(files(&hub, n), ["a1", "f41", "f42"]);
    }

    /// A commit that the base branch has too may go into an open PR
    /// (AGENT-STACK-PUSH-1). Only a new PR of nothing else is refused, and
    /// the open ones aren't to be rewritten for it.
    #[tokio::test]
    async fn a_commit_picked_from_the_base_goes_into_an_open_pr() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let fix = hub.push("pr-b", "fix");
        run(
            tree,
            &["fetch", "-q", "https://github.com/owner/name.git", "pr-b"],
        );
        run(tree, &["cherry-pick", &fix]);
        let picked = run(tree, &["rev-parse", "HEAD"]);

        let request = PrsRequest {
            prs: Some(vec![entry(&heads[&42], 42), entry(&picked, None)]),
            ..PrsRequest::default()
        };
        let landing = begin_landing(&state, id).unwrap();
        let err = land_now(&state, id, WrapUpTarget::PullRequest, request, &landing)
            .await
            .unwrap_err();
        drop(landing);
        let text = format!("{err:#}");
        assert!(text.contains("already on pr-b"), "{text}");
        assert!(!text.contains("git rebase"), "{text}");
        // The other thing it says to do.
        let merged = follow_advice(tree, &text);
        update(&state, id, &[(&merged, 42)], &[]).await.unwrap();
        run(tree, &["reset", "-q", "--hard", &picked]);

        update(&state, id, &[(&picked, 42)], &[]).await.unwrap();
        assert_eq!(hub.tip("pr-c"), picked);
        let mine = commit(tree, "w", "1\n");
        update(&state, id, &[(&mine, 42)], &[]).await.unwrap();
        assert_eq!(hub.tip("pr-c"), mine);
    }

    /// When GitHub doesn't say where the PRs stand, a kept PR is moved off
    /// the branch of a closed one before that's deleted, or the branch
    /// stays.
    #[tokio::test]
    async fn a_kept_pr_never_loses_its_base_branch() {
        use crate::git::tests::run;
        use std::sync::atomic::Ordering;
        for (mute, base_moves) in [(1, true), (usize::MAX, false)] {
            let fx = crate::git::tests::fixture();
            let dir = tempfile::tempdir().unwrap();
            let (state, hub, _) = hub_chain(&fx, dir.path()).await;
            let (session, commits) = with_new_prs(&state, 3).await;
            let [first, dropped] = [43, 44].map(|n| hub.pr(n).branch);
            hub.mute.store(mute, Ordering::Relaxed);
            let prs = [(commits[0].as_str(), 43), (commits[2].as_str(), 45)];
            let (_, notes) = update(&state, &session.id, &prs, &[]).await.unwrap();
            assert_eq!(hub.pr(44).state, "CLOSED");
            let tip = run(
                &fx.upstream,
                &["for-each-ref", &format!("refs/heads/{dropped}")],
            );
            if base_moves {
                assert_eq!((hub.pr(45).base, tip.as_str()), (first, ""));
            } else {
                assert_eq!(hub.pr(45).base, dropped);
                assert!(!tip.is_empty());
                assert!(notes.iter().any(|n| n.contains("#45 is stacked on")));
            }
        }
    }

    /// A closed PR's branch that can't be deleted doesn't stop the rest of
    /// the call.
    #[tokio::test]
    async fn a_branch_that_cant_be_deleted_is_noted() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, _) = hub_chain(&fx, dir.path()).await;
        let (session, commits) = with_new_prs(&state, 2).await;
        let id = &session.id;
        let branch = hub.pr(44).branch;
        run(&fx.upstream, &["config", "receive.denyDeletes", "true"]);
        run(
            Path::new(&session.worktree),
            &["reset", "-q", "--hard", &commits[0]],
        );
        let (_, notes) = update(&state, id, &[(&commits[0], 43)], &[]).await.unwrap();
        assert!(
            notes.iter().any(|n| n.contains("Couldn't delete")),
            "{notes:?}"
        );
        assert_eq!(hub.pr(44).state, "CLOSED");
        assert_eq!(hub.tip(&branch), commits[1]);
        assert_eq!(associated(&state, id), [43]);
    }

    /// A PR from a fork's branch of the same name as its base is on its
    /// own, so joining it gives the real reason it can't be pushed to.
    #[tokio::test]
    async fn manage_prs_explains_a_forks_trunk() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        crate::git::tests::run(&fx.upstream, &["branch", "fork", &heads[&40]]);
        hub.add(70, "fork", "main");
        store_pr(&state, &fx, 70, "main", &heads[&40]);
        let session = start(&state, "look around").await;
        let prs = plan_join(&state, &session, &[70]).unwrap();
        assert_eq!(numbers(&prs), [70]);
        let err = join_prs(&state, &session, prs, &[70]).await.unwrap_err();
        assert!(format!("{err:#}").contains("come from a fork"), "{err:#}");
    }

    /// A PR that was closed and reopened is joined again as what it was to
    /// the session: only one it opened counts as opened by it.
    #[tokio::test]
    async fn joining_a_reopened_pr_keeps_who_opened_it() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = hub_chain(&fx, dir.path()).await;
        let session = start(&state, "look around").await;
        let id = &session.id;
        for opened in [false, true] {
            let prs = plan_join(&state, &session, &[42]).unwrap();
            join_prs(&state, &session, prs, &[42]).await.unwrap();
            let mut prs = state.db.associated_prs(id).unwrap();
            prs[0].opened = opened;
            state.db.associate_prs(id, "owner/name", 0, &prs).unwrap();
            state.db.retire_prs(id, "owner/name", &[42]).unwrap();
            assert!(associated(&state, id).is_empty());
            let prs = plan_join(&state, &session, &[42]).unwrap();
            assert_eq!((prs[0].number, prs[0].opened), (42, opened));
        }
    }

    /// Only PRs that are known not to be one chain are left to another
    /// session. One that isn't open says so, one that isn't synced is to
    /// be tried again, and PRs stacked since their stacks were looked up
    /// are joined.
    #[tokio::test]
    async fn manage_prs_offers_a_handoff_only_for_another_chain() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _, heads) = hub_chain(&fx, dir.path()).await;
        for (number, branch, _, base) in CHAIN {
            let head = &heads[&number];
            let alone = open_stack(&[(number, None, head)]);
            store_pr_on(&state, &fx, number, branch, base, head, Some(&alone));
        }
        let session = start_from_pr(&state, "look around", 40).await;
        assert_eq!(associated(&state, &session.id), [40]);
        let prs = plan_join(&state, &session, &[42, 41]).unwrap();
        assert_eq!(numbers(&prs), [40, 41, 42]);

        // One it just opened isn't synced yet.
        let opened = AssociatedPr {
            number: 60,
            opened: true,
            ..prs[0].clone()
        };
        state
            .db
            .associate_prs(&session.id, "owner/name", 1, &[opened])
            .unwrap();
        let text = format!("{:#}", plan_join(&state, &session, &[41]).unwrap_err());
        assert!(text.contains("hasn't synced #60 yet"), "{text}");
        assert!(!text.contains("handoff"), "{text}");
        state
            .db
            .dissociate_prs(&session.id, "owner/name", &[60])
            .unwrap();

        // The stack knows #41 as closed, but it's open again.
        let mut old = chain_stack(&heads);
        old.prs[1].state = "CLOSED".into();
        store_chain(&state, &fx, &heads, &CHAIN, &old);
        let text = format!("{:#}", plan_join(&state, &session, &[41]).unwrap_err());
        assert!(text.contains("hasn't synced #41 yet"), "{text}");
        assert!(!text.contains("handoff"), "{text}");
    }

    /// A PR above the starting one without a usable head doesn't cost the
    /// session the starting one.
    #[tokio::test]
    async fn a_pr_above_without_a_head_leaves_the_starting_one() {
        let state = crate::sync::test_state();
        let (seven, eight) = ("7".repeat(40), "8".repeat(40));
        let stack = open_stack(&[(7, None, &seven), (8, Some(7), &eight)]);
        store_pr_meta(&state, 7, &[pr_version(1, &seven, None)], Some(&stack));
        let gone = Version {
            missing: true,
            ..pr_version(1, &eight, None)
        };
        store_pr_meta(&state, 8, &[gone], Some(&stack));
        let session = pr_session(7, "", SessionKind::Interactive);
        state.db.create_agent(&session).unwrap();
        associate_on_start(&state, &session).unwrap();
        assert_eq!(associated(&state, &session.id), [7]);
    }

    /// The start note covers what the session's PRs became: ones it opened
    /// or joined, and a starting PR that's done with.
    #[tokio::test]
    async fn the_pr_note_follows_the_sessions_prs() {
        let state = crate::sync::test_state();
        let head = |n: u64| n.to_string().repeat(40);
        let stack = open_stack(&[
            (6, None, &head(6)),
            (7, Some(6), &head(7)),
            (8, Some(7), &head(8)),
        ]);
        let version = pr_version(1, &head(7), Some(&head(5)));
        store_pr_meta(&state, 7, &[version], Some(&stack));
        let pr = |number: u64, opened| AssociatedPr {
            number,
            url: "u".into(),
            branch: format!("b{number}"),
            opened,
            pushed: false,
            seen: Some(head(number)),
        };
        let session = pr_session(7, &head(7), SessionKind::Interactive);
        let mut ctx = session_pr(&state, &session).await.unwrap();

        // It opened #8.
        let note = pr_note(&ctx, &[pr(7, false), pr(8, true)]);
        assert!(
            note.contains("this session opened, #8: leaving one of these out closes it"),
            "{note}"
        );
        // It joined #6, and #8 isn't its own.
        let note = pr_note(&ctx, &[pr(6, false), pr(7, false)]);
        assert!(note.contains("(#6, #7)"), "{note}");
        assert!(
            note.contains(&format!("#6 u on branch `b6`, head {}", head(6))),
            "{note}"
        );
        assert!(
            note.contains(&format!("commits {}..{}", head(5), head(7))),
            "{note}"
        );
        assert!(
            note.contains("pull requests #8 are stacked on #7"),
            "{note}"
        );
        assert!(!note.contains("closes it"), "{note}");

        // It's done with #7 but still has #8.
        for (gone, text) in [
            ("MERGED", "#7 merged since"),
            ("CLOSED", "#7 was closed since"),
        ] {
            ctx.detail.as_mut().unwrap().summary.state = gone.into();
            let prs = [pr(8, false)];
            let note = pr_note(&ctx, &prs);
            assert!(note.contains(text), "{note}");
            assert!(!note.contains("manage_prs"), "{note}");
            let landed = landed_note(&session, &prs).unwrap();
            assert!(landed.contains("- #8 u"), "{landed}");

            // Before its next `update_prs` #7 is still associated.
            let id = format!("still-{gone}");
            let mut ctx = session_pr(&state, &session).await.unwrap();
            let session = AgentSession {
                id: id.clone(),
                ..session.clone()
            };
            state.db.create_agent(&session).unwrap();
            let prs = [pr(7, false), pr(8, false)];
            state.db.associate_prs(&id, "o/n", 0, &prs).unwrap();
            let poll = |state_now: &str| {
                let status = PrStatus {
                    state: state_now.into(),
                    queued: false,
                    conflicting: None,
                    title: "t".into(),
                    base_ref: "main".into(),
                    head_oid: head(7),
                    ci: None,
                };
                let key = PrKey {
                    repo: "o/n".into(),
                    number: 7,
                };
                state.db.set_agent_pr_state(&key, &status).unwrap();
            };
            let open = |ctx: &mut SessionPr| {
                still_open(&state, &session, Some(ctx), prs.to_vec()).unwrap()
            };
            poll(gone);
            let left = open(&mut ctx);
            assert_eq!(numbers(&left), [8]);
            let note = pr_note(&ctx, &left);
            assert!(note.contains(text), "{note}");
            if gone == "MERGED" {
                continue;
            }
            // Reopened, the last sync of it doesn't hide it. A merge that
            // only the sync saw does.
            poll("OPEN");
            assert_eq!(numbers(&open(&mut ctx)), [7, 8]);
            assert!(pr_note(&ctx, &prs).contains("(#7, #8)"));
            ctx.detail.as_mut().unwrap().summary.state = "MERGED".into();
            assert_eq!(numbers(&open(&mut ctx)), [8]);
        }
    }

    /// A chain that someone else's retarget or close broke is refused with
    /// what changed, and nothing is dropped until the agent leaves out one
    /// side (AGENT-STACK-BROKEN-1).
    #[tokio::test]
    async fn update_prs_explains_a_broken_chain() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 40).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let all = [
            (heads[&40].as_str(), 40),
            (heads[&41].as_str(), 41),
            (heads[&42].as_str(), 42),
        ];

        hub.edit(41, |pr| pr.state = "CLOSED");
        let text = refused(&state, id, &[all[0], all[2]]).await;
        assert!(
            text.contains("#41, which #42 is stacked on, was closed"),
            "{text}"
        );
        assert!(text.contains("#40 and #42"), "{text}");
        assert_eq!(associated(&state, id), [40, 41, 42]);
        hub.edit(41, |pr| pr.state = "OPEN");

        hub.edit(42, |pr| pr.base = "main".into());
        let text = refused(&state, id, &all).await;
        assert!(text.contains("#42 now merges into `main`"), "{text}");
        assert!(text.contains("no longer stacked on #41"), "{text}");
        assert!(text.contains("#40, #41, #42 stay open"), "{text}");
        assert_eq!(hub.pr(42).base, "main");
        assert_eq!(associated(&state, id), [40, 41, 42]);

        // Its commits may stay in the worktree.
        update(&state, id, &all[..2], &[]).await.unwrap();
        assert_eq!(associated(&state, id), [40, 41]);
        assert_eq!(
            (hub.pr(42).state, hub.tip("pr-c")),
            ("OPEN", heads[&42].clone())
        );
        run(tree, &["reset", "-q", "--hard", &heads[&41]]);
        let fix = commit(tree, "fix", "1\n");
        update(&state, id, &[all[0], (&fix, 41)], &[])
            .await
            .unwrap();
        assert_eq!(hub.tip("pr-b"), fix);
    }

    /// Merged PRs don't count for the chain: the ones above get the trunk
    /// merged in and move down, and once all merged, new work opens a PR
    /// on the trunk (AGENT-STACK-CHAIN-3).
    #[tokio::test]
    async fn merged_prs_dont_count_for_the_chain() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 40).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let squash = |branch: &str| {
            run(&fx.upstream, &["merge", "-q", "--squash", branch]);
            run(&fx.upstream, &["commit", "-qm", branch]);
            run(&fx.upstream, &["rev-parse", "HEAD"])
        };
        let trunk = squash("pr-a");
        hub.edit(40, |pr| pr.state = "MERGED");
        let rest = [(heads[&41].as_str(), 41), (heads[&42].as_str(), 42)];
        let text = refused(&state, id, &rest).await;
        assert!(text.contains("#40 merged into main"), "{text}");
        assert!(text.contains(&format!("git merge {trunk}")), "{text}");

        run(tree, &["checkout", "-q", "--detach", &heads[&41]]);
        let b = merge(tree, &trunk);
        run(tree, &["checkout", "-q", "--detach", &heads[&42]]);
        let c = merge(tree, &b);
        update(&state, id, &[(&b, 41), (&c, 42)], &[])
            .await
            .unwrap();
        assert_eq!(hub.pr(41).base, "main");
        assert_eq!(associated(&state, id), [41, 42]);

        let trunk = squash("pr-c");
        for n in [41, 42] {
            hub.edit(n, |pr| pr.state = "MERGED");
        }
        run(
            tree,
            &["fetch", "-q", "https://github.com/owner/name.git", "main"],
        );
        run(tree, &["reset", "-q", "--hard", &trunk]);
        let new = commit(tree, "new", "1\n");
        let landing = begin_landing(&state, id).unwrap();
        let target = WrapUpTarget::PullRequest;
        let (landed, _) = land_now(&state, id, target, PrsRequest::default(), &landing)
            .await
            .unwrap();
        assert_eq!(landed.prs()[0].number, 43);
        assert_eq!(hub.pr(43).base, "main");
        assert_eq!(hub.tip(&hub.pr(43).branch), new);
        assert_eq!(associated(&state, id), [43]);
    }

    /// The head last seen of a session from before it was recorded is the
    /// PR's newest version its worktree had, not what someone else pushed.
    #[tokio::test]
    async fn an_old_session_last_saw_what_its_worktree_had() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub) = hub_state(&fx, dir.path()).await;
        run(&fx.upstream, &["checkout", "-qb", "topic"]);
        let head = commit(&fx.upstream, "p", "1\n");
        run(&fx.upstream, &["checkout", "-q", "main"]);
        hub.add(5, "topic", "main");
        store_pr(&state, &fx, 5, "topic", &head);
        let session = start_from_pr(&state, "look around", 5).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let forget = || {
            let mut prs = state.db.associated_prs(id).unwrap();
            prs[0].seen = None;
            state.db.associate_prs(id, "owner/name", 0, &prs).unwrap();
        };
        forget();
        run(tree, &["commit", "-q", "--amend", "-m", "Amended"]);
        let amended = run(tree, &["rev-parse", "HEAD"]);
        // It pushed nothing yet: it last saw where it started.
        update(&state, id, &[(&amended, 5)], &[]).await.unwrap();
        assert_eq!(hub.tip("topic"), amended);

        forget();
        let theirs = hub.push("topic", "q");
        run(
            &fx.clone.path,
            &["fetch", "-q", "https://github.com/owner/name.git", "topic"],
        );
        let version = |number, sha: &str| Version {
            sha: sha.into(),
            ..pr_version(number, sha, None)
        };
        let detail = |head: &str| crate::db::PrMeta {
            key: PrKey {
                repo: "owner/name".into(),
                number: 5,
            },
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
            head_ref: "topic".into(),
            head_oid: head.into(),
            ci: None,
            review: None,
            review_error: None,
        };
        let versions = [version(1, &head), version(2, &amended), version(3, &theirs)];
        state
            .db
            .store_sync(&detail(&theirs), &versions, &[], None, false, None)
            .unwrap();
        run(tree, &["commit", "-q", "--amend", "-m", "Again"]);
        let again = run(tree, &["rev-parse", "HEAD"]);
        let text = refused(&state, id, &[(&again, 5)]).await;
        assert!(
            text.contains(&format!("last saw it at {amended}")),
            "{text}"
        );
        // It's recorded now, so merging doesn't move it.
        assert_eq!(seen(&state, id, 5), Some(amended));
    }

    /// A PR from a fork, whose head isn't on a branch here, isn't pushed
    /// to, even when a branch of that name exists.
    #[tokio::test]
    async fn update_prs_refuses_a_pr_from_a_fork() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        // #42's branch is in a fork, and `pr-c` here is another one.
        run(&fx.upstream, &["branch", "fork", &heads[&42]]);
        hub.add(42, "fork", "pr-b");
        let other = hub.rewrite("pr-c", "unrelated");
        let mine = commit(Path::new(&session.worktree), "w", "1\n");
        let text = refused(&state, &session.id, &[(&mine, 42)]).await;
        assert!(text.contains("come from a fork"), "{text}");
        assert_eq!(hub.tip("pr-c"), other);
    }

    /// The requests for approval in the session's transcript, with their
    /// inputs.
    fn requests(state: &State, id: &str) -> Vec<(String, Value)> {
        let events = state.db.agent_events(id).unwrap();
        events
            .into_iter()
            .filter_map(|e| match e.kind {
                AgentEventKind::ApprovalRequested {
                    id,
                    tool_name,
                    input,
                    ..
                } if tool_name == "update_prs" => Some((id, serde_json::from_str(&input).unwrap())),
                _ => None,
            })
            .collect()
    }

    /// Calls `update_prs` as the agent does and answers its card, if it
    /// shows one, with `allow`. Returns the card, unless a setting
    /// answered it, and the result.
    async fn update_asking(
        state: &Arc<State>,
        id: &str,
        prs: Vec<PrSpec>,
        close: &[u64],
        allow: bool,
    ) -> (Option<Value>, Result<(Landed, Vec<String>)>) {
        let tool_use = uuid();
        let request = PrsRequest {
            prs: Some(prs),
            close: close.to_vec(),
            tool_use: Some(tool_use.clone()),
        };
        let call = tokio::spawn({
            let (state, id) = (state.clone(), id.to_owned());
            async move {
                let landing = begin_landing(&state, &id).unwrap();
                land_now(&state, &id, WrapUpTarget::PullRequest, request, &landing).await
            }
        });
        let mut card = None;
        for _ in 0..1500 {
            if call.is_finished() {
                break;
            }
            let decision = Decision {
                allow,
                ..Decision::default()
            };
            let asked = requests(state, id).into_iter().find(|r| r.0 == tool_use);
            if card.is_none()
                && let Some((_, input)) = asked
                && approve(state, id, &tool_use, decision).unwrap()
            {
                card = Some(input);
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        (card, call.await.unwrap())
    }

    fn set_approve_pr_pushes(state: &State, approve_pr_pushes: ApprovePrPushes) {
        state
            .db
            .set_global_settings(&grenadine_core::api::GlobalSettings { approve_pr_pushes })
            .unwrap();
    }

    /// Pushes to PRs the session didn't open ask first, one it started
    /// from as well as one it joined, and the card says what changes. A
    /// refused push shows none, and neither does one to PRs the session
    /// opened (AGENT-STACK-APPROVE-1, -2).
    #[tokio::test]
    async fn update_prs_asks_before_changing_others_prs() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        let (id, tree) = (&session.id, Path::new(&session.worktree));
        let mine = commit(tree, "w", "1\n");

        let (card, result) = update_asking(&state, id, vec![entry(&mine, 42)], &[], false).await;
        assert_eq!(
            card.unwrap(),
            serde_json::json!({"changes": ["#42 on pr-c"]})
        );
        let err = format!("{:#}", result.unwrap_err());
        assert_eq!(err, "The user didn't allow the push to #42.");
        assert_eq!(hub.tip("pr-c"), heads[&42]);
        let (card, result) = update_asking(&state, id, vec![entry(&mine, 42)], &[], true).await;
        assert!(card.is_some());
        result.unwrap();
        assert_eq!(hub.tip("pr-c"), mine);

        // Pushed to or not, one it didn't open asks again; a rewrite says
        // that it replaces commits.
        run(tree, &["commit", "-q", "--amend", "-m", "Amended"]);
        let amended = run(tree, &["rev-parse", "HEAD"]);
        let (card, result) = update_asking(&state, id, vec![entry(&amended, 42)], &[], true).await;
        result.unwrap();
        assert_eq!(card.unwrap()["replaces"], "the commits of #42");

        // One it joined; the card names what's closed too.
        let session = state.db.agent(id).unwrap().unwrap();
        let prs = plan_join(&state, &session, &[40, 41]).unwrap();
        join_prs(&state, &session, prs, &[40, 41]).await.unwrap();
        let prs = vec![entry(&heads[&40], 40), entry(&amended, 42)];
        let (card, result) = update_asking(&state, id, prs, &[41], true).await;
        result.unwrap();
        assert_eq!(
            card.unwrap(),
            serde_json::json!({"changes": ["#42 on pr-c"], "closes": ["#41"]})
        );

        // A new PR on one it leaves alone asks, pushes to it don't.
        let new = commit(tree, "n", "1\n");
        let spec = PrSpec {
            branch: Some("new".into()),
            ..entry(&new, None)
        };
        let (card, result) = update_asking(&state, id, vec![spec], &[], true).await;
        result.unwrap();
        assert_eq!(
            card.unwrap(),
            serde_json::json!({"opens": ["new into pr-c"]})
        );
        let newer = commit(tree, "n", "2\n");
        let (card, result) = update_asking(&state, id, vec![entry(&newer, 43)], &[], true).await;
        result.unwrap();
        assert_eq!(card, None);

        // A push that's refused has nothing to allow.
        let asked = requests(&state, id).len();
        hub.push(&hub.pr(43).branch, "q");
        let newest = commit(tree, "n", "3\n");
        let (card, result) = update_asking(&state, id, vec![entry(&newest, 43)], &[], true).await;
        assert!(result.is_err());
        assert_eq!((card, requests(&state, id).len()), (None, asked));
    }

    /// Calls `update_prs` with `prs`, makes `change` while its card waits,
    /// allows it, and returns why it was refused.
    async fn refused_after(
        state: &Arc<State>,
        id: &str,
        prs: Vec<PrSpec>,
        change: impl FnOnce(),
    ) -> String {
        let card = uuid();
        let request = PrsRequest {
            prs: Some(prs),
            close: Vec::new(),
            tool_use: Some(card.clone()),
        };
        let call = tokio::spawn({
            let (state, id) = (state.clone(), id.to_owned());
            async move {
                let landing = begin_landing(&state, &id).unwrap();
                land_now(&state, &id, WrapUpTarget::PullRequest, request, &landing).await
            }
        });
        for _ in 0..1500 {
            if requests(state, id).iter().any(|r| r.0 == card) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        change();
        let decision = Decision {
            allow: true,
            ..Decision::default()
        };
        assert!(approve(state, id, &card, decision).unwrap());
        format!("{:#}", call.await.unwrap().unwrap_err())
    }

    /// A PR that moves while the card is open isn't pushed over, and a
    /// title or description that someone edits meanwhile isn't replaced.
    /// GitHub not answering isn't taken for a change of the PRs
    /// (AGENT-STACK-APPROVE-2).
    #[tokio::test]
    async fn what_changes_while_the_user_is_asked_is_refused() {
        use crate::git::tests::commit;
        use std::sync::atomic::Ordering;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, hub, heads) = hub_chain(&fx, dir.path()).await;
        let session = start_from_pr(&state, "look around", 42).await;
        let id = &session.id;
        let mine = commit(Path::new(&session.worktree), "w", "1\n");
        let prs = || vec![entry(&mine, 42)];

        let text = refused_after(&state, id, prs(), || {
            hub.mute.store(1, Ordering::Relaxed);
        })
        .await;
        assert!(text.contains("GitHub didn't say where #42 stood"), "{text}");
        assert!(!text.contains("retargeted"), "{text}");

        let text = refused_after(&state, id, prs(), || {
            hub.edit(42, |pr| pr.base = "main".into());
        })
        .await;
        hub.edit(42, |pr| pr.base = "pr-b".into());
        assert!(text.contains("closed or retargeted"), "{text}");

        let described = || {
            let mut prs = prs();
            prs[0].description = Some("Mine.".into());
            prs
        };
        let text = refused_after(&state, id, described(), || {
            hub.edit(42, |pr| pr.body = "Theirs.".into());
        })
        .await;
        assert!(text.contains("the description of #42 changed"), "{text}");
        assert_eq!(hub.pr(42).body, "Theirs.");
        assert_eq!(hub.tip("pr-c"), heads[&42]);

        let theirs = hub.push("pr-c", "q");
        let text = refused(&state, id, &[(&mine, 42)]).await;
        assert!(text.contains(&format!("#42 is at {theirs} now")), "{text}");
        let merged = merge(Path::new(&session.worktree), &theirs);
        let mut again = String::new();
        let text = refused_after(&state, id, vec![entry(&merged, 42)], || {
            again = hub.push("pr-c", "r");
        })
        .await;
        assert!(text.contains(&format!("#42 is at {again} now")), "{text}");
        assert_eq!(hub.tip("pr-c"), again);

        // An edit of the title doesn't stop a new description.
        let merged = merge(Path::new(&session.worktree), &again);
        let mut spec = entry(&merged, 42);
        spec.description = Some("Mine.".into());
        hub.edit(42, |pr| pr.title = "Theirs".into());
        let (card, result) = update_asking(&state, id, vec![spec], &[], true).await;
        assert!(card.is_some());
        result.unwrap();
        assert_eq!(
            (hub.pr(42).title.as_str(), hub.pr(42).body.as_str()),
            ("Theirs", "Mine.")
        );
    }

    /// "Never ask" lets such a push through, which the transcript still
    /// shows, and "Ask unless my PR" does when the viewer wrote each PR.
    #[tokio::test]
    async fn update_prs_asks_as_the_setting_says() {
        use crate::git::tests::commit;
        for (setting, viewer, asks) in [
            (ApprovePrPushes::AlwaysAsk, Some("me"), true),
            (ApprovePrPushes::NeverAsk, None, false),
            (ApprovePrPushes::UnlessMine, Some("me"), false),
            (ApprovePrPushes::UnlessMine, Some("someone"), true),
            // The hub doesn't say who the viewer is.
            (ApprovePrPushes::UnlessMine, None, true),
        ] {
            let fx = crate::git::tests::fixture();
            let dir = tempfile::tempdir().unwrap();
            let (state, hub, _) = hub_chain(&fx, dir.path()).await;
            set_approve_pr_pushes(&state, setting);
            if let Some(viewer) = viewer {
                state.set_viewer(viewer);
            }
            let session = start_from_pr(&state, "look around", 42).await;
            let mine = commit(Path::new(&session.worktree), "w", "1\n");
            let prs = vec![entry(&mine, 42)];
            let (card, result) = update_asking(&state, &session.id, prs, &[], true).await;
            result.unwrap();
            assert_eq!(card.is_some(), asks, "{setting:?} {viewer:?}");
            assert_eq!(requests(&state, &session.id).len(), 1);
            assert_eq!(hub.tip("pr-c"), mine);
        }
    }

    /// A commit the target already has a patch-equivalent of is called
    /// out for the agent to drop instead of being pushed.
    #[tokio::test]
    async fn update_prs_asks_to_drop_a_commit_already_on_the_target() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit w agent").await;
        let id = &session.id;
        let worktree = Path::new(&session.worktree);

        // The default branch gains a commit the worktree then picks up
        // as a different sha.
        let merged = commit(&fx.upstream, "m", "1\n");
        run(
            worktree,
            &[
                "fetch",
                "--quiet",
                "https://github.com/owner/name.git",
                "main",
            ],
        );
        run(worktree, &["cherry-pick", &merged]);
        let picked = run(worktree, &["rev-parse", "HEAD"]);

        let err = land_now(
            &state,
            id,
            WrapUpTarget::PullRequest,
            PrsRequest::default(),
            &begin_landing(&state, id).unwrap(),
        )
        .await
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("already on main"), "{text}");
        assert!(text.contains(&picked[..12]), "{text}");
        assert!(text.contains("Take them out of HEAD"), "{text}");
        assert_eq!(
            run(
                &fx.upstream,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    &format!("refs/heads/{}", session.branch)
                ],
            ),
            ""
        );
    }

    /// A checkout and a worktree that share no history with each other or
    /// with the session's base can't say which commits are the session's,
    /// so the agent is asked to rebase.
    #[tokio::test]
    async fn land_on_checkout_asks_when_histories_are_unrelated() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, clone) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit w agent").await;
        let worktree = Path::new(&session.worktree);

        // The checkout moves to a root commit, and the worktree resets
        // to another.
        run(&clone, &["checkout", "--orphan", "unrelated"]);
        run(&clone, &["commit", "-qm", "unrelated"]);
        let onto = run(&clone, &["rev-parse", "HEAD"]);
        run(worktree, &["checkout", "--orphan", "other"]);
        run(worktree, &["commit", "-qm", "other"]);

        let err = land_now(
            &state,
            &session.id,
            WrapUpTarget::Checkout,
            PrsRequest::default(),
            &begin_landing(&state, &session.id).unwrap(),
        )
        .await
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("don't build on the checkout"), "{text}");
        assert!(text.contains("git rebase --onto"), "{text}");
        assert_eq!(run(&clone, &["rev-parse", "HEAD"]), onto);
    }

    /// A checkout behind the trunk with a commit of its own takes the
    /// session's commits rebased onto it: the worktree still builds on
    /// the session's base, so they start after it.
    #[tokio::test]
    async fn lands_on_a_checkout_behind_the_trunk() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        // The trunk moves on before the session starts, so the clone's
        // checkout is behind it.
        commit(&fx.upstream, "x", "1\n");
        let dir = tempfile::tempdir().unwrap();
        let (state, clone) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit w agent").await;
        commit(&clone, "l", "local\n");

        let (Landed::Checkout { sha }, _) = land_now(
            &state,
            &session.id,
            WrapUpTarget::Checkout,
            PrsRequest::default(),
            &begin_landing(&state, &session.id).unwrap(),
        )
        .await
        .unwrap() else {
            panic!("expected a checkout landing");
        };
        let worktree = Path::new(&session.worktree);
        assert_eq!(run(&clone, &["rev-parse", "HEAD"]), sha);
        assert_eq!(run(worktree, &["rev-parse", "HEAD"]), sha);
        // The checkout's own commit is the landed head's parent, so only
        // the session's commit was rebased onto it.
        assert_eq!(run(&clone, &["log", "--format=%s", "-2"]), "Change w\nl");
    }

    /// Commits landed on the checkout aren't pushed again: the session's
    /// base moved to them, so a follow-up lands in the PR alone.
    #[tokio::test]
    async fn update_prs_after_landing_on_the_checkout() {
        use crate::git::tests::run;
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, clone) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let id = &session.id;
        let worktree = Path::new(&session.worktree);
        let tip = |branch: &str| {
            run(
                &fx.upstream,
                &["rev-parse", &format!("refs/heads/{branch}")],
            )
        };

        // The first commit lands on the checkout.
        let (Landed::Checkout { sha }, _) = land_now(
            &state,
            id,
            WrapUpTarget::Checkout,
            PrsRequest::default(),
            &begin_landing(&state, id).unwrap(),
        )
        .await
        .unwrap() else {
            panic!("expected a checkout landing");
        };
        assert_eq!(run(&clone, &["rev-parse", "HEAD"]), sha);
        assert_eq!(state.db.agent(id).unwrap().unwrap().base_sha, sha);

        // A follow-up commit goes to the session's branch on its own.
        send(
            &state,
            id,
            "commit c more".into(),
            PermissionMode::from("auto"),
            None,
        );
        wait_for_turns(&state, id, 2).await;

        // The test state's GitHub is unreachable, so only the push works.
        land_now(
            &state,
            id,
            WrapUpTarget::PullRequest,
            PrsRequest::default(),
            &begin_landing(&state, id).unwrap(),
        )
        .await
        .unwrap_err();
        assert_eq!(tip(&session.branch), run(worktree, &["rev-parse", "HEAD"]));
        assert_eq!(
            run(
                &fx.upstream,
                &["rev-parse", &format!("refs/heads/{}~1", session.branch)],
            ),
            sha
        );
        assert_eq!(
            run(
                &fx.upstream,
                &[
                    "for-each-ref",
                    "--format=%(refname)",
                    &format!("refs/heads/{}-2", session.branch)
                ],
            ),
            ""
        );
    }

    /// A worktree that isn't ready gets an instruction, not a prompt.
    #[tokio::test]
    async fn update_prs_tells_the_agent_to_commit() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "write b agent").await;
        let id = &session.id;

        let err = land_now(
            &state,
            id,
            WrapUpTarget::PullRequest,
            PrsRequest::default(),
            &begin_landing(&state, id).unwrap(),
        )
        .await
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("uncommitted changes"), "{text}");
        assert!(text.contains("Commit all of your changes"), "{text}");
        assert!(!text.contains("Wrap up:"), "{text}");
        assert!(text.contains("call `update_prs` again"), "{text}");
        let prompts = state
            .db
            .agent_events(id)
            .unwrap()
            .iter()
            .filter(|e| matches!(e.kind, AgentEventKind::Prompt(_)))
            .count();
        assert_eq!(prompts, 1);
    }

    /// Without `prs`, fewer commits than open PRs don't say which PR
    /// lost its commits, so the agent is asked for each PR's tip.
    #[tokio::test]
    async fn update_prs_asks_for_tips_without_a_commit_per_pr() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let pr = |number| LandedPr {
            number,
            url: format!("https://github.com/owner/name/pull/{number}"),
            branch: format!("b{number}"),
        };
        record_opened(&state, &session.id, &Landed::from_prs(vec![pr(24), pr(25)]));

        let err = land_now(
            &state,
            &session.id,
            WrapUpTarget::PullRequest,
            PrsRequest::default(),
            &begin_landing(&state, &session.id).unwrap(),
        )
        .await
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains("The 1 commits don't map one per pull request onto the session's 2"),
            "{text}"
        );
        assert!(text.contains("Pass `prs` set to"), "{text}");
        assert!(text.contains("names a pull request's tip commit"), "{text}");
        assert!(text.contains("#24, #25"), "{text}");
        assert!(text.contains("Then call `update_prs` again."), "{text}");
    }

    /// Without `prs`, a commit added on top of an open PR doesn't say
    /// whether it's a new PR or part of the open one.
    #[tokio::test]
    async fn update_prs_asks_for_tips_for_a_new_commit() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let id = &session.id;
        let pr = Landed::PullRequest {
            number: 24,
            url: "https://github.com/owner/name/pull/24".into(),
            branch: session.branch.clone(),
        };
        record_opened(&state, id, &pr);
        send(
            &state,
            id,
            "commit c more".into(),
            PermissionMode::from("auto"),
            None,
        );
        wait_for_turns(&state, id, 2).await;

        let err = land_now(
            &state,
            id,
            WrapUpTarget::PullRequest,
            PrsRequest::default(),
            &begin_landing(&state, id).unwrap(),
        )
        .await
        .unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("The 2 commits don't map"), "{text}");
        assert_eq!(
            crate::git::tests::run(&fx.upstream, &["for-each-ref", "--format=%(refname)"]),
            "refs/heads/main"
        );
    }

    /// The tools wait when the user is wrapping the session up from the
    /// page already, and unattended reviews never land.
    #[tokio::test]
    async fn land_now_refuses_a_pending_wrap_up_and_reviews() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        state.agents.with_live(&session.id, |l| {
            l.wrap_up = Some(Pending {
                target: WrapUpTarget::Checkout,
                mode: PermissionMode::from("auto"),
                model: None,
                asked: false,
            });
        });
        let err = begin_landing(&state, &session.id).err().unwrap();
        assert!(
            format!("{err:#}").contains("wrapping up this session"),
            "{err:#}"
        );
        state.agents.with_live(&session.id, |l| l.wrap_up = None);

        let review = AgentSession {
            kind: SessionKind::AutoReview,
            ..session_row(&uuid(), "o/n", dir.path())
        };
        state.db.create_agent(&review).unwrap();
        for target in [WrapUpTarget::Checkout, WrapUpTarget::PullRequest] {
            let landing = begin_landing(&state, &review.id).unwrap();
            let err = land_now(&state, &review.id, target, PrsRequest::default(), &landing)
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains("review"), "{err:#}");
        }
    }

    /// A prompt sent while a handoff is being written waits for it, and
    /// starts once it's written.
    #[tokio::test]
    async fn prompts_wait_for_the_handoff_being_written() {
        let state = crate::sync::test_state();
        let id = uuid();
        assert!(begin_handoff(&state, &id));
        send(
            &state,
            &id,
            "go on".into(),
            PermissionMode::from("auto"),
            None,
        );
        let live = |state: &State| state.agents.with_live(&id, |l| (l.running, l.queue.len()));
        assert_eq!(live(&state), (false, 1));
        assert!(!begin_handoff(&state, &id));
        // The turn's task doesn't get to run before the next await.
        end_handoff(&state, &id);
        assert_eq!(live(&state), (true, 1));
    }

    /// The end of a deleted session's handoff doesn't bring its entry
    /// back.
    #[test]
    fn ending_a_deleted_sessions_handoff_leaves_no_entry() {
        let state = crate::sync::test_state();
        let id = uuid();
        assert!(begin_handoff(&state, &id));
        state.agents.live.lock().unwrap().remove(&id);
        end_handoff(&state, &id);
        assert!(!state.agents.live.lock().unwrap().contains_key(&id));
    }

    /// One landing at a time: a second call fails while a landing's guard
    /// lives, and a dropped guard doesn't bring back a deleted session's
    /// entry.
    #[test]
    fn begin_landing_allows_only_one_landing() {
        let state = crate::sync::test_state();
        let id = uuid();
        let landing = begin_landing(&state, &id).unwrap();
        let err = begin_landing(&state, &id).err().unwrap();
        assert!(
            format!("{err:#}").contains("landing this session's work already"),
            "{err:#}"
        );
        drop(landing);
        let landing = begin_landing(&state, &id).unwrap();
        state.agents.live.lock().unwrap().remove(&id);
        drop(landing);
        assert!(!state.agents.live.lock().unwrap().contains_key(&id));
    }

    /// A wrap-up started while a landing tool call holds the session
    /// fails instead of landing the same work over it.
    #[tokio::test]
    async fn a_landing_fails_a_wrap_up() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let id = &session.id;
        let _landing = begin_landing(&state, id).unwrap();
        let AgentEventKind::WrapUpFailed(message) = wrap(&state, id, WrapUpTarget::Checkout).await
        else {
            panic!("{:?}", state.db.agent_events(id));
        };
        assert!(
            message.contains("landing this session's work already"),
            "{message}"
        );
    }

    /// Repo sessions hear about the landing tools; general sessions and
    /// unattended reviews don't.
    #[test]
    fn tells_agents_about_the_landing_tools() {
        let session = |repo: &str, kind| AgentSession {
            repo: repo.into(),
            kind,
            ..session_row("abcdef01-2345", repo, Path::new("/w"))
        };
        let note = prs_note(&session("o/n", SessionKind::Interactive)).unwrap();
        assert!(note.contains("update_prs"), "{note}");
        assert!(note.contains("land_on_checkout"), "{note}");
        assert_eq!(prs_note(&session(GENERAL, SessionKind::Interactive)), None);
        assert_eq!(prs_note(&session("o/n", SessionKind::AutoReview)), None);
    }

    /// Sessions are told to show images through the MCP tool, not
    /// Markdown links to files.
    #[test]
    fn tells_agents_about_showing_images() {
        let note = images_note();
        assert!(note.contains("show_image"), "{note}");
    }

    /// Sessions are told about the handoff tool, except unattended
    /// reviews, which can't use it.
    #[test]
    fn tells_agents_about_handing_off() {
        let session = |kind| AgentSession {
            kind,
            ..session_row("abcdef01-2345", "o/n", Path::new("/w"))
        };
        let note = handoff_note(&session(SessionKind::Interactive)).unwrap();
        assert!(note.contains("handoff"), "{note}");
        assert_eq!(handoff_note(&session(SessionKind::AutoReview)), None);
    }

    /// A version of a stored PR, in the shape `store_sync` takes.
    fn pr_version(number: u32, sha: &str, merge_base: Option<&str>) -> Version {
        Version {
            number,
            sha: sha.into(),
            merge_base: merge_base.map(str::to_owned),
            kind: VersionKind::Initial,
            pushed_at: None,
            pushed_by: None,
            pushed_by_is_guess: false,
            missing: false,
        }
    }

    /// Records an open PR in repo `o/n` without fetching anything.
    fn store_pr_meta(state: &Arc<State>, number: u64, versions: &[Version], stack: Option<&Stack>) {
        state
            .db
            .store_sync(
                &crate::db::PrMeta {
                    key: PrKey {
                        repo: "o/n".into(),
                        number,
                    },
                    title: "The PR".into(),
                    body: String::new(),
                    author: "me".into(),
                    state: "OPEN".into(),
                    is_draft: false,
                    queued: false,
                    url: format!("https://github.com/o/n/pull/{number}"),
                    created_at: "2026-01-01T00:00:00Z".into(),
                    updated_at: "2026-01-01T00:00:00Z".into(),
                    base_ref: "main".into(),
                    head_ref: "feature".into(),
                    head_oid: versions.last().map(|v| v.sha.clone()).unwrap_or_default(),
                    ci: None,
                    review: None,
                    review_error: None,
                },
                versions,
                &[],
                stack,
                false,
                None,
            )
            .unwrap();
    }

    /// A session in repo `o/n` started from PR `number` at `base_sha`.
    fn pr_session(number: u64, base_sha: &str, kind: SessionKind) -> AgentSession {
        AgentSession {
            pr: Some(number),
            base_sha: base_sha.into(),
            kind,
            ..session_row("abcdef01-2345", "o/n", Path::new("/w"))
        }
    }

    /// A session started from a PR hears which commits are the PR's own:
    /// the stored merge base with its target branch — a stacked PR's
    /// parent branch, not the trunk — through the session's base.
    #[tokio::test]
    async fn tells_the_agent_the_prs_commit_range() {
        let state = crate::sync::test_state();
        let base = "b".repeat(40);
        let parent_tip = "a".repeat(40);
        store_pr_meta(&state, 7, &[pr_version(1, &base, Some(&parent_tip))], None);

        for kind in [SessionKind::Interactive, SessionKind::AutoReview] {
            let session = pr_session(7, &base, kind);
            let ctx = session_pr(&state, &session).await.unwrap();
            assert_eq!(ctx.merge_base.as_deref(), Some(parent_tip.as_str()));
            let note = pr_note(&ctx, &[]);
            assert!(
                note.contains(
                    "pull request #7 \"The PR\" (https://github.com/o/n/pull/7), \
                     which merges `feature` into `main`"
                ),
                "{note}"
            );
            assert!(
                note.contains(&format!("its commits {parent_tip}..{base}")),
                "{note}"
            );
            assert!(
                note.contains(&format!("Commits after {base} are this session's own work")),
                "{note}"
            );
            assert!(note.contains("git merge-base @{u} HEAD"), "{note}");
            assert!(note.contains("session_pr"), "{note}");
            assert!(!note.contains("moved on"), "{note}");
        }
    }

    /// Without the version's merge base, the range comes from the PR's
    /// `target` ref in the clone.
    #[tokio::test]
    async fn the_pr_range_falls_back_to_the_target_ref() {
        use crate::git::tests::{commit, run};
        let f = crate::git::tests::fixture();
        let main = run(&f.upstream, &["rev-parse", "HEAD"]);
        run(&f.upstream, &["checkout", "-q", "-b", "feature"]);
        let head = commit(&f.upstream, "p", "1\n");
        run(&f.upstream, &["checkout", "-q", "main"]);
        f.clone.fetch_commits(std::slice::from_ref(&head));
        f.clone
            .update_refs(&[(format!("{REF_PREFIX}/7/target"), main.clone())], &[])
            .unwrap();
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: f.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state =
            crate::sync::test_state_with([("o/n".to_owned(), cloned)].into_iter().collect());
        store_pr_meta(&state, 7, &[pr_version(1, &head, None)], None);

        let session = pr_session(7, &head, SessionKind::Interactive);
        let ctx = session_pr(&state, &session).await.unwrap();
        assert_eq!(ctx.merge_base.as_deref(), Some(main.as_str()));
        let note = pr_note(&ctx, &[]);
        assert!(
            note.contains(&format!("its commits {main}..{head}")),
            "{note}"
        );
    }

    /// A session whose PR moved on since it started hears that its
    /// worktree doesn't include the PR's new head.
    #[tokio::test]
    async fn the_pr_note_mentions_a_moved_head() {
        let state = crate::sync::test_state();
        let base = "b".repeat(40);
        let moved = "c".repeat(40);
        store_pr_meta(
            &state,
            7,
            &[
                pr_version(1, &base, Some(&"a".repeat(40))),
                pr_version(2, &moved, Some(&"a".repeat(40))),
            ],
            None,
        );

        let session = pr_session(7, &base, SessionKind::Interactive);
        let note = pr_note(&session_pr(&state, &session).await.unwrap(), &[]);
        assert!(
            note.contains(&format!(
                "The pull request has since moved on to {moved}, which this \
                 worktree doesn't include."
            )),
            "{note}"
        );
    }

    /// Trunk and general sessions get no PR note; an unsynced PR gets a
    /// shorter one.
    #[tokio::test]
    async fn only_pr_sessions_get_the_pr_note() {
        let state = crate::sync::test_state();

        let trunk = session_row("abcdef01-2345", "o/n", Path::new("/w"));
        assert!(session_pr(&state, &trunk).await.is_none());

        let general = AgentSession {
            repo: GENERAL.into(),
            pr: Some(7),
            ..session_row("abcdef01-2345", "o/n", Path::new("/w"))
        };
        assert!(session_pr(&state, &general).await.is_none());

        let unsynced = pr_session(9, &"b".repeat(40), SessionKind::Interactive);
        let ctx = session_pr(&state, &unsynced).await.unwrap();
        let note = pr_note(&ctx, &[]);
        assert!(note.contains("pull request #9"), "{note}");
        assert!(note.contains("hasn't synced yet"), "{note}");
        assert!(note.contains("session_pr"), "{note}");
    }

    /// A PR session's branch tracks the PR's target ref so `@{u}` is its
    /// base; a trunk session's has no upstream.
    #[tokio::test]
    async fn a_pr_sessions_branch_tracks_its_target() {
        use crate::git::tests::{commit, run};
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, clone) = wrap_up_state(&fx, dir.path());
        run(&fx.upstream, &["checkout", "-qb", "pr-branch"]);
        let head = commit(&fx.upstream, "p", "1\n");
        store_pr(&state, &fx, 5, "pr-branch", &head);

        let session = start_from_pr(&state, "commit w agent", 5).await;
        assert_eq!(
            run(
                &clone,
                &[
                    "config",
                    "--get",
                    &format!("branch.{}.merge", session.branch)
                ]
            ),
            format!("{REF_PREFIX}/5/target")
        );
        assert_eq!(
            run(
                &clone,
                &[
                    "config",
                    "--get",
                    &format!("branch.{}.remote", session.branch)
                ]
            ),
            "."
        );

        let trunk = start(&state, "commit b agent").await;
        assert_eq!(
            run(
                &clone,
                &[
                    "config",
                    "--default",
                    "",
                    "--get",
                    &format!("branch.{}.merge", trunk.branch)
                ]
            ),
            ""
        );
    }

    /// `capture_markdown_images` with a store that takes every
    /// destination; returns the rewritten text and what it was asked
    /// for.
    fn rewrite(text: &str) -> (String, Vec<String>) {
        let mut seen = Vec::new();
        let out = capture_markdown_images(text, |dest| {
            seen.push(dest.to_owned());
            Some(format!("/api/images/{}", seen.len()))
        });
        (out, seen)
    }

    /// Relative and absolute local destinations are rewritten; `<>`-
    /// wrapped ones keep their brackets.
    #[test]
    fn captures_local_markdown_images() {
        let (out, seen) = rewrite("a ![i](shot.png) b");
        assert_eq!(out, "a ![i](/api/images/1) b");
        assert_eq!(seen, ["shot.png"]);

        let (out, _) = rewrite("![a](/abs/x.png)");
        assert_eq!(out, "![a](/api/images/1)");

        let (out, _) = rewrite("![a](<path with space.png>)");
        assert_eq!(out, "![a](</api/images/1>)");

        let (out, _) = rewrite("![a](x.png \"a title\")");
        assert_eq!(out, "![a](/api/images/1 \"a title\")");
    }

    /// URLs, stored images, declined destinations and images that don't
    /// parse as inline images stay byte-identical.
    #[test]
    fn leaves_other_markdown_images_alone() {
        for text in [
            "![a](https://e.com/x.png)",
            "![a](data:image/png;base64,AAAA)",
            "![a](file:///x.png)",
            "![a](/api/images/abc)",
            "```\n![a](x.png)\n```",
            "`![a](x.png)`",
            "![a][r]\n\n[r]: /x.png",
        ] {
            let (out, _) = rewrite(text);
            assert_eq!(out, text, "{text}");
        }
        let out = capture_markdown_images("![a](x.png)", |_| None);
        assert_eq!(out, "![a](x.png)");
    }

    /// In text with several images only the captured ones are rewritten;
    /// the rest of the text is untouched.
    #[test]
    fn captures_only_some_markdown_images() {
        let out = capture_markdown_images(
            "pre ![a](have.png) mid ![b](https://e.com/x.png) and ![c](two.png) post",
            |dest| (dest != "two.png").then(|| format!("/u/{dest}")),
        );
        assert_eq!(
            out,
            "pre ![a](/u/have.png) mid ![b](https://e.com/x.png) and ![c](two.png) post"
        );
    }

    /// Text events' Markdown images of local files are stored and
    /// rewritten to `/api/images/` URLs; missing and non-image files
    /// stay as written.
    #[test]
    fn captures_text_events_local_images() {
        let state = crate::sync::test_state();
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        std::fs::write(work.join("shot.png"), b"\x89PNG\r\n\x1a\nrel").unwrap();
        let abs = dir.path().join("abs.png");
        std::fs::write(&abs, b"\x89PNG\r\n\x1a\nabs").unwrap();
        std::fs::write(work.join("notes.txt"), "hi").unwrap();

        let session = session_row(&uuid(), "o/n", &work);
        state.db.create_agent(&session).unwrap();
        let mut sink = TurnSink::new(&state, &session.id, "o/n");
        sink.event(AgentEventKind::Text(format!(
            "rel ![s](shot.png) abs ![a]({}) miss ![m](gone.png) txt ![t](notes.txt)",
            abs.display()
        )))
        .unwrap();

        let events = state.db.agent_events(&session.id).unwrap();
        let [event] = &events[..] else {
            panic!("{events:?}")
        };
        let AgentEventKind::Text(text) = &event.kind else {
            panic!("{event:?}")
        };
        let image_at = |marker: &str| {
            let at = text.find(marker).unwrap() + marker.len();
            text[at..at + 36].to_owned()
        };
        let rel = image_at("![s](/api/images/");
        let abs = image_at("![a](/api/images/");
        assert!(text.contains("![m](gone.png)"), "{text}");
        assert!(text.contains("![t](notes.txt)"), "{text}");
        assert_eq!(
            state.db.agent_image(&rel).unwrap(),
            Some(("image/png".into(), b"\x89PNG\r\n\x1a\nrel".to_vec()))
        );
        assert_eq!(
            state.db.agent_image(&abs).unwrap(),
            Some(("image/png".into(), b"\x89PNG\r\n\x1a\nabs".to_vec()))
        );
    }

    #[test]
    fn notes_what_landed() {
        let pr = |number, branch: &str, opened| AssociatedPr {
            number,
            url: format!("https://github.com/o/n/pull/{number}"),
            branch: branch.into(),
            opened,
            pushed: false,
            seen: None,
        };
        let session = |landed| AgentSession {
            branch: "grenadine/agent/abc".into(),
            landed,
            ..session_row("abcdef01-2345", "o/n", Path::new("/w"))
        };
        assert_eq!(landed_note(&session(None), &[]), None);

        let checkout = session(Some(Landed::Checkout { sha: "f00".into() }));
        let note = landed_note(&checkout, &[]).unwrap();
        assert!(note.contains("checkout, up to f00"), "{note}");

        let prs = [pr(4, "topic", true), pr(5, "topic-2", false)];
        let note = landed_note(&checkout, &prs).unwrap();
        assert!(note.contains("checkout, up to f00"), "{note}");
        assert!(
            note.contains(
                "- #4 https://github.com/o/n/pull/4 from branch `topic`, opened by this session\n"
            ),
            "{note}"
        );
        assert!(
            note.contains("- #5 https://github.com/o/n/pull/5 from branch `topic-2`\n"),
            "{note}"
        );
        assert!(note.contains("by adding commits"), "{note}");
        assert!(note.contains("update_prs"), "{note}");
        assert!(!note.contains("Open PR"), "{note}");
    }

    #[tokio::test]
    async fn tells_claude_about_open_terminals() {
        let mut state = crate::sync::test_state();
        Arc::get_mut(&mut state).unwrap().agents.terminals =
            crate::terminal::Terminals::new("/bin/sh".into());
        let dir = tempfile::tempdir().unwrap();
        let session = session_row(&uuid(), "o/n", dir.path());
        assert_eq!(terminals_note(&state, &session.id), None);
        crate::terminal::open(&state, &session).unwrap();
        crate::terminal::open(&state, &session).unwrap();
        let note = terminals_note(&state, &session.id).unwrap();
        assert!(
            note.contains("this session's page: Terminal 1, Terminal 2."),
            "{note}"
        );
        state.agents.terminals.close_all(&session.id).await;
    }

    #[tokio::test]
    async fn tells_claude_about_the_prs_it_opened() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let (state, _) = wrap_up_state(&fx, dir.path());
        let session = start(&state, "commit b agent").await;
        let id = &session.id;
        let args = || std::fs::read_to_string(dir.path().join("log.args")).unwrap();
        assert!(args().contains("update_prs"), "{}", args());

        // The test state's GitHub is unreachable, so the PR is recorded as
        // wrapping up would have.
        let landed = Landed::PullRequest {
            number: 24,
            url: "https://github.com/owner/name/pull/24".into(),
            branch: session.branch.clone(),
        };
        record_opened(&state, id, &landed);
        send(
            &state,
            id,
            "what PR?".into(),
            PermissionMode::from("auto"),
            None,
        );
        wait_for_turns(&state, id, 2).await;
        let args = args();
        assert!(
            args.contains(&format!(
                "#24 https://github.com/owner/name/pull/24 from branch `{}`",
                session.branch
            )),
            "{args}"
        );
    }
}

#[cfg(test)]
pub(crate) mod devin_tests {
    use grenadine_core::api::NewAgent;
    use serde_json::json;

    use super::*;
    use crate::acp::{fake, fake_log};

    /// A state whose agents run `devin` as devin.
    pub(crate) fn state_with_devin(
        fx: &crate::git::tests::Fixture,
        dir: &Path,
        devin: PathBuf,
    ) -> Arc<State> {
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        crate::sync::test_state_with_agents(
            [(fx.clone.slug.clone(), cloned)].into_iter().collect(),
            "claude".into(),
            devin,
            dir.join("worktrees"),
        )
    }

    /// A session/update with a chunk of the answer.
    fn chunk(text: &str) -> Value {
        json!({"update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text},
        }})
    }

    /// A session/update with the process's ACU total.
    fn usage(acu: f64) -> Value {
        json!({"update": {
            "sessionUpdate": "usage_update",
            "used": 100,
            "size": 200000,
            "_meta": {"cognition.ai/totalAcuCost": acu},
        }})
    }

    /// The steps that start an `exec` call and ask permission for it,
    /// waiting for the answer unless `wait` is false.
    fn exec_asking(wait: bool) -> [Value; 2] {
        [
            json!({"update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "exec:0#t",
                "rawInput": {"command": "touch f"},
                "_meta": {"cognition.ai/inferenceToolName": "exec"},
            }}),
            json!({
                "request": "session/request_permission",
                "params": {
                    "sessionId": "s",
                    "toolCall": {"toolCallId": "exec:0#t"},
                    "options": [
                        {"optionId": "allow_once", "name": "Allow", "kind": "allow_once"},
                        {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                    ],
                },
                "wait": wait,
            }),
        ]
    }

    /// The steps that ask the user to approve a plan, and wait for the
    /// answer.
    fn plan_asking() -> [Value; 2] {
        [
            json!({"update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "exit_plan_mode:0#p",
                "rawInput": {"plan": "the plan"},
                "_meta": {"cognition.ai/inferenceToolName": "exit_plan_mode"},
            }}),
            json!({
                "request": "session/request_permission",
                "params": {
                    "sessionId": "s",
                    "toolCall": {"toolCallId": "exit_plan_mode:0#p"},
                    "options": [
                        {"optionId": "plan_accept_edits", "name": "Accept edits", "kind": "allow_once"},
                        {"optionId": "plan_bypass", "name": "Bypass", "kind": "allow_once"},
                        {"optionId": "reject_once", "name": "Keep planning", "kind": "reject_once"},
                    ],
                },
            }),
        ]
    }

    /// A scenario whose prompts take `steps`; resuming the session
    /// replays an answer.
    fn scenario(session: &str, steps: Vec<Value>) -> Value {
        json!({
            "session_id": session,
            "model": "swe-2",
            "load": [chunk("replayed")["update"]],
            "prompts": [{"steps": steps}],
        })
    }

    /// A Devin session that starts on `prompt`.
    async fn start(state: &Arc<State>, fx: &crate::git::tests::Fixture) -> AgentSession {
        create(
            state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Devin,
                repo: fx.clone.slug.clone(),
                pr: None,
                prompt: "hi".into(),
                permission_mode: "accept-edits".into(),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap()
    }

    /// Waits until the session has finished `turns` turns.
    pub(crate) async fn wait_for_turns(state: &State, id: &str, turns: usize) {
        for _ in 0..300 {
            let ended = state
                .db
                .agent_events(id)
                .unwrap()
                .iter()
                .filter(|e| {
                    matches!(
                        e.kind,
                        AgentEventKind::TurnEnded { .. } | AgentEventKind::Error(_)
                    )
                })
                .count();
            let running = state.agents.with_live(id, |l| l.running);
            if ended >= turns && !running {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("{id} didn't finish its turns");
    }

    /// Waits until the session's status is `AwaitingApproval`.
    pub(crate) async fn wait_for_approval(state: &State, id: &str) {
        for _ in 0..1500 {
            if state.db.agent(id).unwrap().unwrap().status == AgentStatus::AwaitingApproval {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{id} never waited for approval");
    }

    /// Waits until the fake devin in `dir` was sent `method`.
    pub(crate) async fn wait_for_method(dir: &Path, method: &str) {
        for _ in 0..1500 {
            if fake_log(dir).iter().any(|m| m["method"] == method) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("devin was never sent {method}");
    }

    /// Allows the `exec` call with its option.
    fn allow(state: &State, id: &str) {
        let decision = Decision {
            allow: true,
            option: Some("allow_once".into()),
            ..Default::default()
        };
        assert!(approve(state, id, "exec:0#t", decision).unwrap());
    }

    /// The modes Devin reports while it applies an approved plan, on the
    /// way to the mode the user approved it in, are the user's change,
    /// not one of Devin's own: the transcript doesn't record them.
    #[tokio::test]
    async fn an_approved_plans_mode_reports_are_no_change_of_devins_own() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let [plan_call, plan_request] = plan_asking();
        let devin = fake(
            dir.path(),
            json!({
                "session_id": "s",
                "echo_mode": true,
                "prompts": [{"steps": [
                    plan_call,
                    plan_request,
                    // Devin applying `plan_accept_edits`.
                    {"update": {"sessionUpdate": "current_mode_update", "currentModeId": "accept-edits"}},
                    chunk("done"),
                    {"end": "end_turn"},
                ]}],
            }),
        );
        let state = state_with_devin(&fx, dir.path(), devin);
        let session = create(
            &state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Devin,
                repo: fx.clone.slug.clone(),
                pr: None,
                prompt: "hi".into(),
                permission_mode: "plan".into(),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        wait_for_approval(&state, &session.id).await;
        let decision = Decision {
            allow: true,
            mode: Some(PermissionMode::from("smart")),
            ..Default::default()
        };
        assert!(approve(&state, &session.id, "exit_plan_mode:0#p", decision).unwrap());
        wait_for_turns(&state, &session.id, 1).await;
        wait_for_method(dir.path(), "session/set_mode").await;
        let changed: Vec<_> = state
            .db
            .agent_events(&session.id)
            .unwrap()
            .into_iter()
            .filter(|e| matches!(e.kind, AgentEventKind::ModeChanged(_)))
            .collect();
        assert!(changed.is_empty(), "{changed:?}");
        let outcome = fake_log(dir.path()).into_iter().find_map(|m| {
            m["result"]["outcome"]["optionId"]
                .as_str()
                .map(str::to_owned)
        });
        assert_eq!(outcome.as_deref(), Some("plan_accept_edits"));
    }

    /// Neither Devin's own switch to bypass mode, in which handoffs start
    /// without asking, nor a subagent's mode changes the mode the turn's
    /// handoffs go by. Only Devin's own switch is in the transcript.
    #[tokio::test]
    async fn devins_own_bypass_and_a_subagents_mode_dont_change_the_turns() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let [exec_call, exec_request] = exec_asking(true);
        let devin = fake(
            dir.path(),
            json!({
                "session_id": "s",
                "prompts": [{"steps": [
                    {"update": {
                        "sessionUpdate": "current_mode_update",
                        "currentModeId": "ask",
                        "_meta": {"cognition.ai/subagent_context": {"parentAgentId": "sub-1"}},
                    }},
                    {"update": {"sessionUpdate": "current_mode_update", "currentModeId": "bypass"}},
                    exec_call,
                    exec_request,
                    {"end": "end_turn"},
                ]}],
            }),
        );
        let state = state_with_devin(&fx, dir.path(), devin);
        let session = start(&state, &fx).await;
        wait_for_approval(&state, &session.id).await;
        let (mode, _) = turn_settings(&state, &session.id).unwrap();
        assert_eq!(mode.as_str(), "accept-edits");
        let changed: Vec<_> = state
            .db
            .agent_events(&session.id)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.kind {
                AgentEventKind::ModeChanged(m) => Some(m),
                _ => None,
            })
            .collect();
        assert_eq!(changed, [PermissionMode::from("bypass")]);
        allow(&state, &session.id);
        wait_for_turns(&state, &session.id, 1).await;
    }

    /// When Devin enters plan mode on its own, approving its plan takes
    /// the turn out of it again: feedback on a command denied after that
    /// goes on in the approved mode rather than back in planning.
    #[tokio::test]
    async fn feedback_after_devins_own_plan_goes_on_in_the_approved_mode() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let [plan_call, plan_request] = plan_asking();
        let [exec_call, exec_request] = exec_asking(true);
        let devin = fake(
            dir.path(),
            json!({
                "session_id": "s",
                "echo_mode": true,
                "prompts": [
                    {"match": "Use git log", "steps": [chunk("ok"), {"end": "end_turn"}]},
                    {"steps": [
                        {"update": {"sessionUpdate": "current_mode_update", "currentModeId": "plan"}},
                        plan_call,
                        plan_request,
                        exec_call,
                        exec_request,
                        chunk("done"),
                        {"end": "end_turn"},
                    ]},
                ],
            }),
        );
        let state = state_with_devin(&fx, dir.path(), devin);
        let session = start(&state, &fx).await;
        let turn_mode = || {
            let (mode, _) = turn_settings(&state, &session.id).unwrap();
            mode.as_str().to_owned()
        };
        wait_for_approval(&state, &session.id).await;
        assert_eq!(turn_mode(), "plan");
        let decision = Decision {
            allow: true,
            mode: Some(PermissionMode::from("smart")),
            ..Default::default()
        };
        assert!(approve(&state, &session.id, "exit_plan_mode:0#p", decision).unwrap());

        let asked = || {
            state
                .agents
                .with_live(&session.id, |l| l.pending.contains_key("exec:0#t"))
        };
        for _ in 0..1500 {
            if asked() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(asked(), "devin never asked for the command");
        assert_eq!(turn_mode(), "smart");
        let deny = Decision {
            allow: false,
            message: Some("Use git log".into()),
            ..Default::default()
        };
        assert!(approve(&state, &session.id, "exec:0#t", deny).unwrap());
        wait_for_turns(&state, &session.id, 2).await;
        // The turn's own, the approval's follow-up and the feedback's turn.
        let set: Vec<_> = fake_log(dir.path())
            .into_iter()
            .filter(|m| m["method"] == "session/set_mode")
            .map(|m| m["params"]["modeId"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(set, ["accept-edits", "smart", "smart"]);
    }

    /// A listing without models is kept like a failure, not for good.
    #[tokio::test]
    async fn an_empty_listing_is_a_failure() {
        let list = ModelList::default();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        for _ in 0..2 {
            let listed = list
                .get("Fake", || async {
                    calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    Ok(Vec::new())
                })
                .await;
            assert!(listed.is_err());
        }
        assert_eq!(calls.into_inner(), 1);
    }

    /// A devin that can't list its models stays offered, its error with
    /// it, and prompts with its default or any model that can't pass for
    /// a flag still go; devin isn't asked again for a while.
    #[tokio::test]
    async fn a_failed_listing_is_kept() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join("runs");
        let devin = dir.path().join("devin");
        crate::test_util::write_executable(
            &devin,
            &format!("#!/bin/sh\necho run >> {}\nexit 1\n", runs.display()),
        );
        let state = state_with_devin(&fx, dir.path(), devin);
        let backends = state.agents.backends().await;
        // Only Devin is there: claude's executable isn't.
        assert_eq!(backends.len(), 1);
        assert_eq!(backends[0].backend, AgentBackend::Devin);
        assert!(backends[0].models.is_empty());
        assert!(backends[0].error.is_some());
        assert!(state.agents.offered(AgentBackend::Devin).await);
        assert!(!state.agents.offered(AgentBackend::Claude).await);
        assert!(state.agents.offers(AgentBackend::Devin, None).await);
        assert!(
            state
                .agents
                .offers(AgentBackend::Devin, Some("swe-2"))
                .await
        );
        assert!(
            !state
                .agents
                .offers(AgentBackend::Devin, Some("--help"))
                .await
        );
        assert_eq!(std::fs::read_to_string(&runs).unwrap(), "run\n");
    }

    /// A backend whose executable isn't there isn't offered, on a
    /// repeated ask either.
    #[tokio::test]
    async fn a_missing_backend_isnt_offered() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let devin = fake(
            dir.path(),
            json!({"models": [{"value": "swe-2", "name": "SWE-2"}]}),
        );
        // claude's path doesn't exist.
        let state = state_with_devin(&fx, dir.path(), devin);
        let backends = state.agents.backends().await;
        assert_eq!(backends.len(), 1);
        assert_eq!(backends[0].backend, AgentBackend::Devin);
        assert!(!state.agents.offered(AgentBackend::Claude).await);
        let backends = state.agents.backends().await;
        assert_eq!(backends.len(), 1);
        assert!(!state.agents.offered(AgentBackend::Claude).await);
    }

    /// A claude that can't list its models stays offered, its error
    /// with it.
    #[tokio::test]
    async fn a_failed_listing_offers_claude() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = tests::state_with_claude(&fx, dir.path(), "#!/bin/sh\nexit 1\n");
        let backends = state.agents.backends().await;
        // Only Claude is there: devin's and agy's executables aren't.
        assert_eq!(backends.len(), 1);
        assert_eq!(backends[0].backend, AgentBackend::Claude);
        assert!(backends[0].models.is_empty());
        assert!(backends[0].error.is_some());
        assert!(state.agents.offered(AgentBackend::Claude).await);
    }

    /// A turn with a subagent costs what `agent_stopped` reports, which
    /// counts the subagent, rather than the root's total, whether it comes
    /// before the prompt's answer or after it, and it isn't billed twice.
    #[tokio::test]
    async fn a_devin_turn_costs_what_agent_stopped_reports() {
        let stopped = json!({
            "notify": "_cognition.ai/agent_stopped",
            "params": {"stats": {"acuCost": 0.4}},
        });
        let mut sub = usage(0.1);
        sub["update"]["_meta"]["cognition.ai/subagent_context"] = json!({"parentAgentId": "sub-1"});
        // A subagent's own agent_stopped doesn't count, and the wait goes
        // on for the root's.
        let sub_stopped = json!({
            "notify": "_cognition.ai/agent_stopped",
            "params": {
                "stats": {"acuCost": 0.9},
                "_meta": {"cognition.ai/subagent_context": {"parentAgentId": "sub-1"}},
            },
        });
        let end = json!({"end": "end_turn"});
        for (steps, cost) in [
            (
                vec![usage(0.25), sub.clone(), stopped.clone(), end.clone()],
                0.4,
            ),
            (
                vec![usage(0.25), sub.clone(), end.clone(), stopped.clone()],
                0.4,
            ),
            (
                vec![
                    usage(0.25),
                    sub.clone(),
                    sub_stopped,
                    end.clone(),
                    stopped.clone(),
                ],
                0.4,
            ),
            // What's billed never goes down.
            (
                vec![usage(0.5), sub.clone(), stopped.clone(), end.clone()],
                0.5,
            ),
        ] {
            let fx = crate::git::tests::fixture();
            let dir = tempfile::tempdir().unwrap();
            let devin = fake(dir.path(), scenario("turn-stopped", steps));
            let state = state_with_devin(&fx, dir.path(), devin);
            let session = start(&state, &fx).await;
            wait_for_turns(&state, &session.id, 1).await;
            let ended: Vec<_> = state
                .db
                .agent_events(&session.id)
                .unwrap()
                .into_iter()
                .filter_map(|e| match e.kind {
                    AgentEventKind::TurnEnded { cost, .. } => Some(cost),
                    _ => None,
                })
                .collect();
            assert_eq!(ended, [Some(cost)]);
            assert_eq!(state.db.agent(&session.id).unwrap().unwrap().cost, cost);
        }
    }

    /// A Devin session's first prompt claims its uploads, and Devin is
    /// told where the files are in a block before the prompt's text.
    #[tokio::test]
    async fn a_devin_prompt_lists_its_attachments() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let devin = fake(
            dir.path(),
            scenario("turn-files", vec![json!({"end": "end_turn"})]),
        );
        let state = state_with_devin(&fx, dir.path(), devin);
        let bytes = futures::stream::iter([Ok::<_, std::io::Error>(
            axum::body::Bytes::from_static(b"a,b\n"),
        )]);
        let up = crate::attachments::store(state.agents.uploads(), "data.csv", bytes)
            .await
            .unwrap()
            .unwrap();
        let session = create(
            &state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Devin,
                repo: fx.clone.slug.clone(),
                pr: None,
                prompt: "hi".into(),
                permission_mode: "accept-edits".into(),
                model: None,
                images: Vec::new(),
                attachments: vec![up.id.clone()],
                draft: None,
            },
        )
        .await
        .unwrap();
        wait_for_turns(&state, &session.id, 1).await;
        assert!(crate::attachments::upload(state.agents.uploads(), &up.id).is_none());
        let path = state
            .agents
            .attachments()
            .join(&session.id)
            .join(&up.id)
            .join("data.csv");
        assert_eq!(std::fs::read(&path).unwrap(), b"a,b\n");
        let prompt = fake_log(dir.path())
            .into_iter()
            .find(|m| m["method"] == "session/prompt")
            .unwrap();
        let blocks = prompt["params"]["prompt"].as_array().unwrap();
        let texts: Vec<_> = blocks.iter().map(|b| b["text"].as_str().unwrap()).collect();
        // The notes come first.
        assert_eq!(texts.len(), 3, "{texts:?}");
        assert_eq!(
            texts[1..],
            [
                format!(
                    "The user attached these files to this message. Read them with your tools \
                     as needed:\n- {} (4 B)",
                    path.display()
                )
                .as_str(),
                "hi"
            ]
        );
    }

    /// A Devin session's turn goes over ACP: the session id is stored,
    /// its permission request waits on the page, and the turn's cost is
    /// in ACUs. The next turn resumes the session without the answers
    /// session/load replays.
    #[tokio::test]
    async fn a_devin_turn_runs_and_resumes() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let [tool_call, ask] = exec_asking(true);
        let steps = vec![
            chunk("Hi"),
            tool_call,
            ask,
            json!({"update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "exec:0#t",
                "status": "completed",
                "content": [{"type": "content", "content": {"type": "text", "text": "done"}}],
            }}),
            usage(0.25),
            json!({"end": "end_turn"}),
        ];
        let devin = fake(dir.path(), scenario("turn-slate", steps));
        let state = state_with_devin(&fx, dir.path(), devin);
        let session = start(&state, &fx).await;

        wait_for_approval(&state, &session.id).await;
        allow(&state, &session.id);
        wait_for_turns(&state, &session.id, 1).await;
        let stored = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(stored.cost, 0.25);
        assert_eq!(stored.cost_unit, grenadine_core::api::CostUnit::Acu);
        assert_eq!(stored.model.as_deref(), Some("swe-2"));
        assert_eq!(
            state.db.backend_session(&session.id).unwrap().as_deref(),
            Some("turn-slate")
        );

        send(
            &state,
            &session.id,
            "again".into(),
            "accept-edits".into(),
            None,
        );
        wait_for_approval(&state, &session.id).await;
        allow(&state, &session.id);
        wait_for_turns(&state, &session.id, 2).await;
        let load = fake_log(dir.path())
            .into_iter()
            .find(|m| m["method"] == "session/load")
            .expect("the second turn resumed the session");
        assert_eq!(load["params"]["sessionId"], "turn-slate");
        let events = state.db.agent_events(&session.id).unwrap();
        let texts: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.kind {
                AgentEventKind::Text(t) => Some(t.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["Hi", "Hi"], "no replayed answer");
        // Each turn's process reports its own total.
        assert_eq!(state.db.agent(&session.id).unwrap().unwrap().cost, 0.5);
    }

    /// A prompt asked to stop before its turn got to running it never
    /// reaches Devin: the interrupt that landed while the session was
    /// being set up ends it as Interrupted without a `session/prompt`.
    #[tokio::test]
    async fn an_early_interrupt_skips_the_prompt() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("gate");
        let mut scenario = scenario("early-oak", vec![json!({"end": "end_turn"})]);
        scenario["gate"] = gate.to_str().unwrap().into();
        let devin = fake(dir.path(), scenario);
        let state = state_with_devin(&fx, dir.path(), devin);
        let session = start(&state, &fx).await;
        // Devin holds session/new until the interrupt is in.
        wait_for_method(dir.path(), "session/new").await;
        interrupt(&state, &session.id);
        std::fs::write(&gate, "").unwrap();
        wait_for_turns(&state, &session.id, 1).await;
        assert_eq!(
            state.db.agent(&session.id).unwrap().unwrap().status,
            AgentStatus::Interrupted
        );
        let methods: Vec<_> = fake_log(dir.path())
            .iter()
            .filter_map(|m| m["method"].as_str().map(str::to_owned))
            .collect();
        assert!(
            !methods.iter().any(|m| m == "session/prompt"),
            "fake devin received a prompt: {methods:?}"
        );
    }

    /// An interrupt asks Devin to cancel, which ends the turn, and the
    /// ACUs spent so far are billed.
    #[tokio::test]
    async fn an_interrupt_cancels() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        // Devin ignores the answer to its permission request, so only
        // session/cancel ends the turn.
        let [tool_call, ask] = exec_asking(false);
        let steps = vec![usage(0.125), tool_call, ask];
        let devin = fake(dir.path(), scenario("stop-pine", steps));
        let state = state_with_devin(&fx, dir.path(), devin);
        let session = start(&state, &fx).await;
        wait_for_approval(&state, &session.id).await;
        interrupt(&state, &session.id);
        wait_for_turns(&state, &session.id, 1).await;
        let stored = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(stored.status, AgentStatus::Interrupted);
        assert_eq!(stored.cost, 0.125);
        assert!(
            fake_log(dir.path())
                .iter()
                .any(|m| m["method"] == "session/cancel")
        );
        let ended: Vec<_> = state
            .db
            .agent_events(&session.id)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.kind {
                AgentEventKind::TurnEnded { error, .. } => Some(error),
                _ => None,
            })
            .collect();
        assert_eq!(ended, [Some("interrupted".to_owned())]);
    }

    /// A devin that dies while a permission request waits takes the
    /// request with it, and the error says what devin printed. The ACUs
    /// it reported are billed.
    #[tokio::test]
    async fn a_dead_devin_drops_its_approvals() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let [tool_call, ask] = exec_asking(false);
        let steps = vec![
            usage(0.0625),
            tool_call,
            ask,
            json!({"stderr": "Not logged in"}),
            json!({"exit": true}),
        ];
        let devin = fake(dir.path(), scenario("gone-fern", steps));
        let state = state_with_devin(&fx, dir.path(), devin);
        let session = start(&state, &fx).await;
        wait_for_turns(&state, &session.id, 1).await;
        let stored = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(stored.status, AgentStatus::Failed);
        assert_eq!(stored.cost, 0.0625);
        let error = state
            .db
            .agent_events(&session.id)
            .unwrap()
            .into_iter()
            .find_map(|e| match e.kind {
                AgentEventKind::TurnEnded { error, .. } => error,
                _ => None,
            })
            .unwrap();
        assert!(error.contains("Not logged in"), "{error}");
        for _ in 0..1500 {
            if state
                .agents
                .with_live(&session.id, |l| l.pending.is_empty())
            {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the request outlived the turn");
    }
}

#[cfg(test)]
mod devin_job_tests {
    use super::devin_tests::{state_with_devin, wait_for_turns};
    use super::*;
    use crate::acp::{fake, fake_log};
    use serde_json::json;

    /// A fake devin whose prompts that contain `matching` reply with
    /// `answer` as JSON; other prompts just end.
    fn devin_job_fake(dir: &Path, matching: &str, answer: Value) -> PathBuf {
        fake(
            dir,
            json!({"models": [{"value": "swe", "name": "SWE"}], "prompts": [{"match": matching, "steps": [
                {"update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": answer.to_string()},
                }},
                {"end": "end_turn"},
            ]}]}),
        )
    }

    /// A Devin session's summary comes from a `devin acp` job.
    #[tokio::test]
    async fn a_devin_summary_goes_through_devin() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let devin = devin_job_fake(
            dir.path(),
            "Summarize it as a title",
            json!({"summary": "Write a note"}),
        );
        let state = state_with_devin(&fx, dir.path(), devin);
        state
            .agents
            .summaries
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let session = create(
            &state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Devin,
                repo: fx.clone.slug.clone(),
                pr: None,
                prompt: "please write a note".into(),
                permission_mode: "accept-edits".into(),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        let mut summary = None;
        for _ in 0..300 {
            summary = state.db.agent(&session.id).unwrap().unwrap().summary;
            if summary.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(summary.as_deref(), Some("Write a note"));
        wait_for_turns(&state, &session.id, 1).await;
    }

    /// Prune groups items by backend: each backend runs once with only
    /// its own item.
    #[tokio::test]
    async fn prunes_by_backend() {
        let dir = tempfile::tempdir().unwrap();
        let fx = crate::git::tests::fixture();
        let claude_script = format!(
            r#"#!/bin/sh
case " $* " in
*" --input-format "*)
  read -r request
  echo '{{"type":"control_response","response":{{"request_id":"models","response":{{"models":[{{"value":"claude-test","displayName":"Test","description":""}}]}}}}}}'
  ;;
*)
  echo "$*" >> {dir}/prune_args
  cat >> {dir}/prune_input
  cat {dir}/answer
  ;;
esac
"#,
            dir = dir.path().display()
        );
        let claude = dir.path().join("claude");
        crate::test_util::write_executable(&claude, &claude_script);
        let devin = devin_job_fake(dir.path(), "", json!({"stale": []}));
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        let state = crate::sync::test_state_with_agents(
            [(fx.clone.slug.clone(), cloned)].into_iter().collect(),
            claude,
            devin,
            dir.path().join("worktrees"),
        );
        let session = |id: &str, backend: AgentBackend| AgentSession {
            backend,
            ..AgentSession::fixture(id, &fx.clone.slug)
        };
        state
            .db
            .add_cleanup_items(
                &session("claude-s", AgentBackend::Claude),
                &[("Claude leftover".into(), "d".into())],
                now(),
            )
            .unwrap();
        state
            .db
            .add_cleanup_items(
                &session("devin-s", AgentBackend::Devin),
                &[("Devin leftover".into(), "d".into())],
                now(),
            )
            .unwrap();
        let items = crate::cleanup::cleanup_state(&state).unwrap().items;
        let claude_item = items.iter().find(|i| i.title == "Claude leftover").unwrap();
        std::fs::write(
            dir.path().join("answer"),
            json!({
                "type": "result",
                "is_error": false,
                "structured_output": {"stale": [{"id": claude_item.id, "reason": "gone"}]},
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(crate::cleanup::prune(&state).await.unwrap(), 1);
        let input = std::fs::read_to_string(dir.path().join("prune_input")).unwrap();
        assert!(input.contains("Claude leftover"), "{input}");
        assert!(!input.contains("Devin leftover"), "{input}");
        let prompts: Vec<_> = fake_log(dir.path())
            .into_iter()
            .filter(|m| m["method"] == "session/prompt")
            .map(|m| m["params"].to_string())
            .collect();
        assert_eq!(prompts.len(), 1, "{prompts:?}");
        assert!(prompts[0].contains("Devin leftover"), "{}", prompts[0]);
        assert!(!prompts[0].contains("Claude leftover"), "{}", prompts[0]);
        let left = crate::cleanup::cleanup_state(&state).unwrap().items;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].title, "Devin leftover");
    }

    /// A deleted Devin session is scanned by Devin, from the digest
    /// alone, in the clone, in ask mode, and its items are Devin's. A scan
    /// that fails points at no Claude transcript.
    #[tokio::test]
    async fn a_devin_scan_goes_through_devin() {
        let marker = "A coding agent session was just deleted";
        for (reply, items) in [
            (
                json!({"items": [{"title": "Container e2e", "detail": "`docker rm -f e2e`"}]})
                    .to_string(),
                "Container e2e",
            ),
            ("no JSON".to_owned(), "Couldn't scan \u{201c}hi\u{201d}"),
        ] {
            let fx = crate::git::tests::fixture();
            let dir = tempfile::tempdir().unwrap();
            let devin = fake(
                dir.path(),
                json!({
                    "models": [{"value": "swe", "name": "SWE"}],
                    "prompts": [
                        {"match": marker, "steps": [
                            {"update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": {"type": "text", "text": reply},
                            }},
                            {"end": "end_turn"},
                        ]},
                        {"steps": [
                            {"update": {
                                "sessionUpdate": "tool_call",
                                "toolCallId": "exec:0#d",
                                "rawInput": {"command": "docker run -d --name e2e pg"},
                                "_meta": {"cognition.ai/inferenceToolName": "exec"},
                            }},
                            {"end": "end_turn"},
                        ]},
                    ],
                }),
            );
            let state = state_with_devin(&fx, dir.path(), devin);
            state
                .agents
                .scans
                .enabled
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let session = create(
                &state,
                NewAgent {
                    terminal_only: false,
                    backend: AgentBackend::Devin,
                    repo: fx.clone.slug.clone(),
                    pr: None,
                    prompt: "hi".into(),
                    permission_mode: "accept-edits".into(),
                    model: None,
                    images: Vec::new(),
                    attachments: Vec::new(),
                    draft: None,
                },
            )
            .await
            .unwrap();
            wait_for_turns(&state, &session.id, 1).await;
            assert!(delete(&state, &session.id).await.unwrap());
            let mut found = Vec::new();
            for _ in 0..300 {
                let c = crate::cleanup::cleanup_state(&state).unwrap();
                if c.scanning.is_empty() {
                    found = c.items;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!(found[0].title, items);
            assert_eq!(found[0].backend, AgentBackend::Devin);
            assert!(
                !found[0].detail.contains("transcript"),
                "{}",
                found[0].detail
            );

            let log = fake_log(dir.path());
            let prompt = log
                .iter()
                .find(|m| m["method"] == "session/prompt" && m.to_string().contains(marker))
                .unwrap()
                .to_string();
            assert!(prompt.contains("$ docker run -d --name e2e pg"), "{prompt}");
            assert!(!prompt.contains("full transcript is"), "{prompt}");
            assert!(!prompt.contains("ls-remote"), "{prompt}");
            // The job's session runs in the clone, in ask mode, and is gone
            // again.
            let job = log
                .iter()
                .rposition(|m| m["method"] == "session/new")
                .unwrap();
            assert_eq!(
                std::fs::canonicalize(log[job]["params"]["cwd"].as_str().unwrap()).unwrap(),
                std::fs::canonicalize(&fx.clone.path).unwrap()
            );
            let methods: Vec<_> = log[job..]
                .iter()
                .filter_map(|m| m["method"].as_str())
                .collect();
            assert!(methods.contains(&"session/delete"), "{methods:?}");
            assert!(
                log[job..]
                    .iter()
                    .any(|m| m["method"] == "session/set_mode" && m["params"]["modeId"] == "ask")
            );
        }
    }

    /// While Devin isn't offered, prune leaves its items alone and doesn't
    /// ask it anything.
    #[tokio::test]
    async fn prune_skips_devin_while_it_isnt_offered() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        // devin's path doesn't exist, so Devin isn't offered.
        let state = state_with_devin(&fx, dir.path(), dir.path().join("devin"));
        let session = AgentSession {
            backend: AgentBackend::Devin,
            ..AgentSession::fixture("devin-s", &fx.clone.slug)
        };
        state
            .db
            .add_cleanup_items(&session, &[("Devin leftover".into(), "d".into())], now())
            .unwrap();
        assert_eq!(crate::cleanup::prune(&state).await.unwrap(), 0);
        let left = crate::cleanup::cleanup_state(&state).unwrap().items;
        assert_eq!(left.len(), 1);
    }

    /// A scan of a Devin session tries again while Devin isn't offered,
    /// and then leaves an item that says what to do.
    #[tokio::test]
    async fn a_devin_scan_waits_for_devin() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        // devin's path doesn't exist, so Devin isn't offered.
        let state = state_with_devin(&fx, dir.path(), dir.path().join("devin"));
        state
            .agents
            .scans
            .enabled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let session = AgentSession {
            backend: AgentBackend::Devin,
            title: "Run the e2e tests".into(),
            ..AgentSession::fixture("devin-s", &fx.clone.slug)
        };
        crate::cleanup::scan(&state, session, Vec::new());
        let mut found = Vec::new();
        for _ in 0..300 {
            let c = crate::cleanup::cleanup_state(&state).unwrap();
            if c.scanning.is_empty() {
                found = c.items;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].title,
            "Couldn't scan \u{201c}Run the e2e tests\u{201d}"
        );
        assert!(
            found[0].detail.contains("Devin couldn't be reached"),
            "{}",
            found[0].detail
        );
    }

    #[tokio::test]
    async fn busy_sessions_are_those_a_restart_interrupts() {
        let state = crate::sync::test_state();
        let ids = || -> Vec<String> { busy_sessions(&state).into_iter().map(|s| s.id).collect() };
        let with = |id: &str, f: fn(&mut Live)| state.agents.with_live(id, f);
        with("idle", |_| {});
        assert!(ids().is_empty());
        with("a", |l| l.running = true);
        with("b", |l| {
            l.queue.push_back(Queued {
                prompt: String::new(),
                images: Vec::new(),
                attachments: Vec::new(),
                mode: PermissionMode::from("auto"),
                model: None,
                prepare: false,
                from_user: false,
            })
        });
        with("c", |l| l.landing = true);
        with("d", |l| l.writing_handoff = true);
        with("e", |l| {
            l.wrap_up = Some(Pending {
                target: WrapUpTarget::Checkout,
                mode: PermissionMode::from("auto"),
                model: None,
                asked: false,
            })
        });
        with("f", |l| l.finishing_review = true);
        assert_eq!(ids(), ["a", "b", "c", "d", "e", "f"]);
    }

    #[tokio::test]
    async fn deletions_and_scans_are_busy() {
        let dir = tempfile::tempdir().unwrap();
        let gate = dir.path().join("gate");
        let scan = format!(
            r#"while [ ! -e {} ]; do sleep 0.05; done
  echo '{{"type":"result","is_error":false,"structured_output":{{"items":[]}}}}'"#,
            gate.display()
        );
        let (_fx, state, session) = tests::scanned_session(dir.path(), &scan).await;
        let cloned = state.repos["owner/name"].clone();
        let until = async |done: &dyn Fn() -> bool| {
            for _ in 0..1500 {
                if done() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("stuck: {:?}", busy_sessions(&state));
        };
        until(&|| busy_sessions(&state).is_empty()).await;

        // The deletion waits for the lock to remove the worktree.
        let held = cloned.git_lock.lock().await;
        let deleting = tokio::spawn({
            let (state, id) = (state.clone(), session.id.clone());
            async move { delete(&state, &id).await }
        });
        until(&|| !busy_sessions(&state).is_empty()).await;
        assert_eq!(busy_sessions(&state)[0].id, session.id);
        drop(held);
        assert!(deleting.await.unwrap().unwrap());

        let busy = busy_sessions(&state);
        assert_eq!(busy.len(), 1);
        assert_eq!(busy[0].title, "Cleanup scan: Run the e2e tests");
        std::fs::write(gate, "").unwrap();
        until(&|| busy_sessions(&state).is_empty()).await;
    }

    /// The session's row is gone by the time the thread that removes its
    /// output bases ends.
    #[tokio::test]
    async fn a_deletion_is_busy_until_its_last_guard_goes() {
        let state = crate::sync::test_state();
        let session = tests::session_row(&uuid(), "o/n", Path::new("/w"));
        let deletion = Deleting::new(&state, &session);
        let removing = Deleting::new(&state, &session);
        drop(deletion);
        let removing = std::thread::spawn(move || removing).join().unwrap();
        let busy = busy_sessions(&state);
        assert_eq!(busy.len(), 1);
        assert_eq!(busy[0].title, "Deleting: t");
        drop(removing);
        assert!(busy_sessions(&state).is_empty());
    }

    #[tokio::test]
    async fn an_unfinished_review_is_busy() {
        let state = crate::sync::test_state();
        let key = PrKey {
            repo: "o/n".into(),
            number: 2,
        };
        let review = state
            .db
            .start_auto_review(&key, "abc", "t", "u", now())
            .unwrap()
            .unwrap();
        let busy = busy_sessions(&state);
        assert_eq!(busy.len(), 1, "its session is being created");
        assert_eq!(busy[0].title, "Review #2: t");

        // No turn runs anymore, but the review isn't posted yet.
        let dir = tempfile::tempdir().unwrap();
        let session = tests::session_row(&uuid(), "o/n", dir.path());
        state.db.create_agent(&session).unwrap();
        state
            .db
            .set_auto_review_session(review, &session.id)
            .unwrap();
        let busy = busy_sessions(&state);
        assert_eq!(busy.len(), 1);
        assert_eq!(busy[0].id, session.id);

        state
            .db
            .finish_auto_review(review, AutoReviewState::Posted, None, now())
            .unwrap();
        assert!(busy_sessions(&state).is_empty());
    }

    #[tokio::test]
    async fn a_terminal_is_busy_while_it_runs_a_command() {
        let mut state = crate::sync::test_state();
        Arc::get_mut(&mut state).unwrap().agents.terminals =
            crate::terminal::Terminals::new("/bin/sh".into());
        let dir = tempfile::tempdir().unwrap();
        let session = tests::session_row(&uuid(), "o/n", dir.path());
        let id = crate::terminal::open(&state, &session).unwrap().id;
        let terminal = state.agents.terminals.get(&session.id, id).unwrap();
        let until = async |done: &dyn Fn() -> bool| {
            for _ in 0..1500 {
                if done() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("the terminal got stuck");
        };
        until(&|| terminal.waiting_at_prompt()).await;
        assert!(busy_sessions(&state).is_empty());
        assert_eq!(state.agents.terminals.count(), 1);

        terminal.write(b"sleep 600\n").await.unwrap();
        until(&|| !busy_sessions(&state).is_empty()).await;
        let busy = busy_sessions(&state);
        assert_eq!((busy[0].id.as_str(), busy[0].terminals), (&*session.id, 1));

        terminal.write(b"\x03").await.unwrap();
        until(&|| busy_sessions(&state).is_empty()).await;
        state.agents.terminals.close_all(&session.id).await;
        assert_eq!(state.agents.terminals.count(), 0);
    }
}

#[cfg(test)]
mod antigravity_tests {
    use grenadine_core::api::CostUnit;
    use serde_json::json;

    use super::devin_tests::{wait_for_approval, wait_for_method, wait_for_turns};
    use super::*;
    use crate::acp::{fake, fake_log};

    /// A state whose agents run `agy` as Antigravity.
    fn state_with_antigravity(
        fx: &crate::git::tests::Fixture,
        dir: &Path,
        agy: PathBuf,
    ) -> Arc<State> {
        let cloned = Arc::new(crate::sync::ClonedRepo {
            repo: fx.clone.clone(),
            git_lock: tokio::sync::Mutex::new(()),
        });
        crate::sync::test_state_with_backends(
            [(fx.clone.slug.clone(), cloned)].into_iter().collect(),
            "claude".into(),
            "devin".into(),
            agy,
            dir.join("worktrees"),
        )
    }

    /// A session/update with a chunk of the answer.
    fn chunk(text: &str) -> Value {
        json!({"update": {
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": text},
        }})
    }

    /// The updates of a tool call as `agy acp` sends them: the call, then
    /// its completion.
    fn tool(id: &str, name: &str, raw_input: Value) -> [Value; 2] {
        let call = json!({
            "toolCallId": id,
            "name": name,
            "kind": "other",
            "title": "a title",
            "rawInput": raw_input,
        });
        let update = |kind: &str, status: &str| {
            let mut u = call.clone();
            u["sessionUpdate"] = kind.into();
            u["status"] = status.into();
            json!({"update": u})
        };
        [
            update("tool_call", "in_progress"),
            update("tool_call_update", "completed"),
        ]
    }

    /// The updates of a plan: an artifact that asks for feedback.
    fn plan(id: &str, text: &str) -> [Value; 2] {
        tool(
            id,
            "write_file",
            json!({
                "ArtifactMetadata": {"RequestFeedback": true, "UserFacing": true},
                "Content": text,
                "Overwrite": true,
                "Path": "/home/u/.gemini/antigravity-cli/brain/s/implementation_plan.md",
            }),
        )
    }

    /// The prompt's answer, which says what the prompt took.
    fn end(tokens: u64) -> Value {
        json!({"end": "end_turn", "usage": {"totalTokens": tokens}})
    }

    /// An Antigravity session that starts on "hi" in `mode`.
    async fn start(
        state: &Arc<State>,
        fx: &crate::git::tests::Fixture,
        mode: &str,
        model: Option<&str>,
    ) -> AgentSession {
        create(
            state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Antigravity,
                repo: fx.clone.slug.clone(),
                pr: None,
                prompt: "hi".into(),
                permission_mode: mode.into(),
                model: model.map(str::to_owned),
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap()
    }

    /// The requests the fake agy in `dir` was sent, as method and params.
    fn requests(dir: &Path) -> Vec<(String, Value)> {
        fake_log(dir)
            .into_iter()
            .filter_map(|m| Some((m["method"].as_str()?.to_owned(), m["params"].clone())))
            .collect()
    }

    /// The texts of the prompts the fake agy in `dir` was sent.
    fn prompts(dir: &Path) -> Vec<String> {
        requests(dir)
            .into_iter()
            .filter(|(method, _)| method == "session/prompt")
            .map(|(_, params)| {
                let blocks = params["prompt"].as_array().unwrap();
                let texts: Vec<_> = blocks.iter().filter_map(|b| b["text"].as_str()).collect();
                texts.join("|")
            })
            .collect()
    }

    /// The plans the session's transcript asks the user about, as each
    /// request's id and plan.
    fn plans_asked(state: &State, id: &str) -> Vec<(String, String)> {
        let events = state.db.agent_events(id).unwrap();
        events
            .into_iter()
            .filter_map(|e| match e.kind {
                AgentEventKind::ApprovalRequested {
                    id,
                    tool_name,
                    input,
                    ..
                } if tool_name == "ExitPlanMode" => {
                    let input: Value = serde_json::from_str(&input).unwrap();
                    Some((id, input["plan"].as_str().unwrap().to_owned()))
                }
                _ => None,
            })
            .collect()
    }

    /// Waits until the session asks about its `n`th plan.
    async fn wait_for_plan(state: &State, id: &str, n: usize) {
        for _ in 0..1500 {
            let waiting =
                state.db.agent(id).unwrap().unwrap().status == AgentStatus::AwaitingApproval;
            if waiting && plans_asked(state, id).len() >= n {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{id} never asked about plan {n}");
    }

    /// The costs the session's turns ended with.
    fn turn_costs(state: &State, id: &str) -> Vec<Option<f64>> {
        let events = state.db.agent_events(id).unwrap();
        events
            .into_iter()
            .filter_map(|e| match e.kind {
                AgentEventKind::TurnEnded { cost, .. } => Some(cost),
                _ => None,
            })
            .collect()
    }

    /// A turn: the models come from `agy models`, the model is set with
    /// its thinking level, the notes go with the session rather than in
    /// the prompt, the command asks under the transcript's name, and the
    /// turn costs the tokens its prompt took.
    #[tokio::test]
    async fn an_antigravity_turn_runs_and_counts_tokens() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let [call, done] = tool(
            "call_1",
            "run_command",
            json!({"CommandLine": "touch f", "toolSummary": "Make f"}),
        );
        let ask = json!({
            "request": "session/request_permission",
            "params": {
                "sessionId": "agy-turn",
                "toolCall": {"toolCallId": "call_1", "name": "run_command"},
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
                ],
            },
        });
        let agy = fake(
            dir.path(),
            json!({
                "session_id": "agy-turn",
                "model_id": "gemini-4-neon-high",
                "models": [
                    {"value": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)"},
                    {"value": "gemini-4-carbon-low", "name": "Gemini 4 Carbon (Low)"},
                ],
                "prompts": [{"steps": [call, ask, done, chunk("done"), end(42283)]}],
            }),
        );
        let state = state_with_antigravity(&fx, dir.path(), agy);
        let backends = state.agents.backends().await;
        let listed: Vec<_> = backends
            .iter()
            .filter(|b| b.backend == AgentBackend::Antigravity)
            .flat_map(|b| b.models.iter().map(|m| m.value.as_str()))
            .collect();
        assert_eq!(listed, ["gemini-4-neon-high", "gemini-4-carbon-low"]);

        let session = start(&state, &fx, "default", Some("gemini-4-carbon-low")).await;
        wait_for_approval(&state, &session.id).await;
        let asked = state.db.agent_events(&session.id).unwrap();
        let asked = asked.iter().find_map(|e| match &e.kind {
            AgentEventKind::ApprovalRequested {
                tool_name, input, ..
            } => Some((tool_name.as_str(), input.as_str())),
            _ => None,
        });
        let (tool_name, input) = asked.unwrap();
        assert_eq!(tool_name, "Bash");
        assert_eq!(
            serde_json::from_str::<Value>(input).unwrap(),
            json!({"command": "touch f", "description": "Make f"})
        );
        let decision = Decision {
            allow: true,
            option: Some("allow".into()),
            ..Default::default()
        };
        assert!(approve(&state, &session.id, "call_1", decision).unwrap());
        wait_for_turns(&state, &session.id, 1).await;

        let sent = requests(dir.path());
        let methods: Vec<_> = sent.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(
            methods,
            [
                "initialize",
                "session/new",
                "session/set_mode",
                "session/set_model",
                "session/prompt",
            ]
        );
        assert!(
            sent[1].1["_meta"]["antigravity"]["systemPrompt"]["append"].is_string(),
            "{}",
            sent[1].1
        );
        assert_eq!(sent[2].1["modeId"], "default");
        assert_eq!(
            sent[3].1,
            json!({"sessionId": "agy-turn", "modelId": "gemini-4-carbon-low"})
        );
        assert_eq!(prompts(dir.path()), ["hi"]);

        assert_eq!(turn_costs(&state, &session.id), [Some(42283.0)]);
        let stored = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(stored.cost, 42283.0);
        assert_eq!(stored.cost_unit, CostUnit::Tokens);
        assert_eq!(stored.model.as_deref(), Some("gemini-4-carbon-low"));
        assert_eq!(stored.status, AgentStatus::Idle);
    }

    /// The scenario of a session that plans: a plan in plan mode, another
    /// one for the feedback "Use tabs", and the work once it's approved.
    fn planning() -> Value {
        let [plan_call, plan_done] = plan("call_plan", "# Plan\n\nUse spaces.");
        let [again_call, again_done] = plan("call_again", "# Plan\n\nUse tabs.");
        json!({
            "session_id": "agy-plan",
            "model_id": "gemini-4-neon-high",
            "prompts": [
                {"match": "Use tabs", "steps": [again_call, again_done, end(30)]},
                {"match": "I approve the plan", "steps": [chunk("did it"), end(50)]},
                {"mode": "plan", "steps": [
                    plan_call,
                    plan_done,
                    chunk("Please reply to approve."),
                    end(100),
                ]},
            ],
        })
    }

    /// Antigravity ends its prompt once it has written a plan. The turn
    /// asks the user about it and goes on with their answer as its next
    /// prompt: feedback keeps it planning, and an approval switches to the
    /// mode picked with it. It all counts as one turn.
    #[tokio::test]
    async fn an_antigravity_plan_is_answered_within_the_turn() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_antigravity(&fx, dir.path(), fake(dir.path(), planning()));
        let session = start(&state, &fx, "plan", None).await;
        wait_for_plan(&state, &session.id, 1).await;
        assert_eq!(
            plans_asked(&state, &session.id),
            [("call_plan".to_owned(), "# Plan\n\nUse spaces.".to_owned())]
        );
        // The turn isn't over while the plan waits.
        assert!(turn_costs(&state, &session.id).is_empty());

        let feedback = Decision {
            allow: false,
            message: Some("Use tabs".into()),
            ..Default::default()
        };
        assert!(approve(&state, &session.id, "call_plan", feedback).unwrap());
        wait_for_plan(&state, &session.id, 2).await;
        assert_eq!(
            plans_asked(&state, &session.id)[1],
            ("call_again".to_owned(), "# Plan\n\nUse tabs.".to_owned())
        );

        let approval = Decision {
            allow: true,
            mode: Some(PermissionMode::from("accept-edits")),
            message: Some("And no trailing spaces. ".into()),
            ..Default::default()
        };
        assert!(approve(&state, &session.id, "call_again", approval).unwrap());
        wait_for_turns(&state, &session.id, 1).await;

        assert_eq!(
            prompts(dir.path()),
            [
                "hi",
                "Use tabs",
                "I approve the plan. Carry it out, keeping the following in mind:\n\n\
                 And no trailing spaces.",
            ]
        );
        // The mode changes between the plan's approval and its prompt.
        let modes: Vec<_> = requests(dir.path())
            .into_iter()
            .filter(|(method, _)| method == "session/set_mode" || method == "session/prompt")
            .map(|(method, params)| match params["modeId"].as_str() {
                Some(mode) => mode.to_owned(),
                None => method,
            })
            .collect();
        assert_eq!(
            modes,
            [
                "plan",
                "session/prompt",
                "session/prompt",
                "accept-edits",
                "session/prompt",
            ]
        );
        assert_eq!(turn_costs(&state, &session.id), [Some(180.0)]);
        let stored = state.db.agent(&session.id).unwrap().unwrap();
        assert_eq!(stored.cost, 180.0);
        assert_eq!(stored.status, AgentStatus::Idle);
    }

    /// An interrupt while a plan waits ends the turn. It declines the plan
    /// like every request that waits, and the agent isn't told so in a
    /// prompt nobody asked for.
    #[tokio::test]
    async fn an_interrupt_ends_a_turn_whose_plan_waits() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let state = state_with_antigravity(&fx, dir.path(), fake(dir.path(), planning()));
        let session = start(&state, &fx, "plan", None).await;
        wait_for_plan(&state, &session.id, 1).await;
        interrupt(&state, &session.id);
        wait_for_turns(&state, &session.id, 1).await;
        let events = state.db.agent_events(&session.id).unwrap();
        let declined = events.iter().any(|e| {
            matches!(
                &e.kind,
                AgentEventKind::ApprovalResolved { id, allow: false, .. } if id == "call_plan"
            )
        });
        assert!(declined);
        assert_eq!(turn_costs(&state, &session.id), [Some(100.0)]);
        assert_eq!(prompts(dir.path()), ["hi"]);
        wait_for_method(dir.path(), "session/cancel").await;
    }

    /// A `session/request_permission` step for `tool_call_id` offering
    /// `allow_once` and `reject_once`, matching `agy acp` 1.5.29.
    fn permission_step(id: &str, name: &str, raw_input: Value) -> Value {
        json!({
            "request": "session/request_permission",
            "params": {
                "sessionId": "agy-perm",
                "toolCall": {
                    "toolCallId": id,
                    "name": name,
                    "rawInput": raw_input,
                },
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"},
                ],
            },
        })
    }

    /// The ids of every `ApprovalRequested` event recorded for `id`.
    fn approvals_asked(state: &State, id: &str) -> Vec<String> {
        state
            .db
            .agent_events(id)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.kind {
                AgentEventKind::ApprovalRequested { id, .. } => Some(id),
                _ => None,
            })
            .collect()
    }

    /// Waits until the session is awaiting approval for `tool_call`.
    async fn wait_for_approval_id(state: &State, id: &str, tool_call: &str) {
        for _ in 0..1500 {
            let waiting =
                state.db.agent(id).unwrap().unwrap().status == AgentStatus::AwaitingApproval;
            if waiting && approvals_asked(state, id).iter().any(|a| a == tool_call) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{id} never waited for approval {tool_call}");
    }

    /// Interactive turns pass `--sandbox`, plus `--add-dir <git-common-dir>`
    /// for a linked git worktree so git works inside the sandbox; general
    /// sessions pass only `--sandbox`.
    #[tokio::test]
    async fn an_antigravity_turn_passes_sandbox_and_worktree_git_dir() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let agy = fake(
            dir.path(),
            json!({
                "log_acp_args": true,
                "session_id": "agy-sandbox",
                "prompts": [{"steps": [chunk("ok"), end(10)]}],
            }),
        );
        let state = state_with_antigravity(&fx, dir.path(), agy);

        let repo_session = start(&state, &fx, "plan", None).await;
        wait_for_turns(&state, &repo_session.id, 1).await;

        let general = create(
            &state,
            NewAgent {
                terminal_only: false,
                backend: AgentBackend::Antigravity,
                repo: grenadine_core::api::GENERAL.into(),
                pr: None,
                prompt: "hi".into(),
                permission_mode: "plan".into(),
                model: None,
                images: Vec::new(),
                attachments: Vec::new(),
                draft: None,
            },
        )
        .await
        .unwrap();
        wait_for_turns(&state, &general.id, 1).await;

        let common = fx
            .clone
            .path
            .join(".git")
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let args: Vec<_> = fake_log(dir.path())
            .into_iter()
            .filter_map(|m| m.get("acp_args").cloned())
            .collect();
        assert_eq!(
            args,
            [
                json!(["acp", "--sandbox", "--add-dir", common]),
                json!(["acp", "--sandbox"]),
            ]
        );
    }

    /// In `plan` mode on Antigravity, sandboxed `run_command` calls are
    /// auto-approved with `allow_once`, while unsandboxed commands and file
    /// edits still prompt. Once the plan is approved into `default` mode in
    /// the same turn, subsequent sandboxed commands prompt again.
    #[tokio::test]
    async fn an_antigravity_plan_auto_allows_only_sandboxed_commands() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let omitted_in = json!({"CommandLine": "git status"});
        let sandboxed_in = json!({"CommandLine": "git grep foo", "BypassSandbox": false});
        let unsandboxed_in =
            json!({"CommandLine": "curl https://example.com", "BypassSandbox": true});
        let edit_in = json!({"Path": "/w/a.txt", "Target": "a", "Replacement": "b"});
        let after_in = json!({"CommandLine": "git diff", "BypassSandbox": false});

        let [c1_start, c1_done] = tool("cmd_omitted", "run_command", omitted_in.clone());
        let [c2_start, c2_done] = tool("cmd_sandboxed", "run_command", sandboxed_in.clone());
        let [c3_start, c3_done] = tool("cmd_unsandboxed", "run_command", unsandboxed_in.clone());
        let [ed_start, ed_done] = tool("edit_1", "edit_file", edit_in.clone());
        let [plan_start, plan_done] = plan("call_plan", "# Plan\n\nDo it.");
        let [after_start, after_done] = tool("cmd_after", "run_command", after_in.clone());

        let agy = fake(
            dir.path(),
            json!({
                "session_id": "agy-perm",
                "echo_mode": true,
                "prompts": [
                    {
                        "match": "I approve the plan",
                        "steps": [
                            after_start,
                            permission_step("cmd_after", "run_command", after_in),
                            after_done,
                            chunk("done"),
                            end(20),
                        ],
                    },
                    {
                        "mode": "plan",
                        "steps": [
                            c1_start,
                            permission_step("cmd_omitted", "run_command", omitted_in),
                            c1_done,
                            c2_start,
                            permission_step("cmd_sandboxed", "run_command", sandboxed_in),
                            c2_done,
                            c3_start,
                            permission_step("cmd_unsandboxed", "run_command", unsandboxed_in),
                            c3_done,
                            ed_start,
                            permission_step("edit_1", "edit_file", edit_in),
                            ed_done,
                            plan_start,
                            plan_done,
                            end(10),
                        ],
                    },
                ],
            }),
        );
        let state = state_with_antigravity(&fx, dir.path(), agy);
        let session = start(&state, &fx, "plan", None).await;

        // Sandboxed commands ran without prompting; the first prompt is the
        // unsandboxed command.
        wait_for_approval_id(&state, &session.id, "cmd_unsandboxed").await;
        assert_eq!(approvals_asked(&state, &session.id), ["cmd_unsandboxed"]);
        let allow = || Decision {
            allow: true,
            ..Default::default()
        };
        assert!(approve(&state, &session.id, "cmd_unsandboxed", allow()).unwrap());

        wait_for_approval_id(&state, &session.id, "edit_1").await;
        assert!(approve(&state, &session.id, "edit_1", allow()).unwrap());

        wait_for_plan(&state, &session.id, 1).await;
        let approve_plan = Decision {
            allow: true,
            mode: Some(PermissionMode::from("default")),
            ..Default::default()
        };
        assert!(approve(&state, &session.id, "call_plan", approve_plan).unwrap());

        // Now in `default` mode in the same turn, a sandboxed command prompts.
        wait_for_approval_id(&state, &session.id, "cmd_after").await;
        // What feedback on a denial and a handoff go by.
        let (mode, _) = turn_settings(&state, &session.id).unwrap();
        assert_eq!(mode.as_str(), "default");
        assert!(approve(&state, &session.id, "cmd_after", allow()).unwrap());
        wait_for_turns(&state, &session.id, 1).await;

        assert_eq!(
            approvals_asked(&state, &session.id),
            ["cmd_unsandboxed", "edit_1", "call_plan", "cmd_after"]
        );
        // agy reported each mode Grenadine set, which isn't a change of
        // its own.
        assert!(modes_changed(&state, &session.id).is_empty());
        // Every permission response selected `allow` (`allow_once`).
        let outcomes: Vec<_> = fake_log(dir.path())
            .into_iter()
            .filter_map(|m| {
                m["result"]["outcome"]["optionId"]
                    .as_str()
                    .map(str::to_owned)
            })
            .collect();
        assert_eq!(outcomes, ["allow", "allow", "allow", "allow", "allow"]);
    }

    /// A session/update saying agy now runs in `mode`.
    fn mode_update(mode: &str) -> Value {
        json!({"update": {"sessionUpdate": "current_mode_update", "currentModeId": mode}})
    }

    /// The modes the session's transcript says the agent switched to.
    fn modes_changed(state: &State, id: &str) -> Vec<String> {
        state
            .db
            .agent_events(id)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.kind {
                AgentEventKind::ModeChanged(m) => Some(m.as_str().to_owned()),
                _ => None,
            })
            .collect()
    }

    /// When agy leaves plan mode on its own, the turn follows it: sandboxed
    /// commands ask again, and the transcript says so, after what agy wrote
    /// before. Feedback on a denied command goes on in agy's mode too. A
    /// report of the mode the turn is already in is only an echo and isn't
    /// recorded.
    #[tokio::test]
    async fn an_antigravity_turn_follows_the_agents_own_mode_changes() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let before_in = json!({"CommandLine": "git status", "BypassSandbox": false});
        let after_in = json!({"CommandLine": "git diff", "BypassSandbox": false});
        let [b_start, b_done] = tool("cmd_before", "run_command", before_in.clone());
        let [a_start, a_done] = tool("cmd_after", "run_command", after_in.clone());
        let agy = fake(
            dir.path(),
            json!({
                "session_id": "agy-perm",
                "prompts": [
                    {"match": "Use git log", "steps": [chunk("ok"), end(20)]},
                    {
                        "mode": "plan",
                        "steps": [
                            mode_update("plan"),
                            b_start,
                            permission_step("cmd_before", "run_command", before_in),
                            b_done,
                            chunk("one"),
                            mode_update("default"),
                            chunk("two"),
                            a_start,
                            permission_step("cmd_after", "run_command", after_in),
                            a_done,
                            chunk("done"),
                            end(10),
                        ],
                    },
                ],
            }),
        );
        let state = state_with_antigravity(&fx, dir.path(), agy);
        let session = start(&state, &fx, "plan", None).await;

        wait_for_approval_id(&state, &session.id, "cmd_after").await;
        assert_eq!(approvals_asked(&state, &session.id), ["cmd_after"]);
        let written: Vec<_> = state
            .db
            .agent_events(&session.id)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.kind {
                AgentEventKind::Text(t) => Some(t),
                AgentEventKind::ModeChanged(m) => Some(format!("switched to {}", m.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(written, ["one", "switched to default", "two"]);
        // What a handoff goes by.
        let (mode, _) = turn_settings(&state, &session.id).unwrap();
        assert_eq!(mode.as_str(), "default");

        let deny = Decision {
            allow: false,
            message: Some("Use git log".into()),
            ..Default::default()
        };
        assert!(approve(&state, &session.id, "cmd_after", deny).unwrap());
        wait_for_turns(&state, &session.id, 2).await;
        assert_eq!(prompts(dir.path()), ["hi", "Use git log"]);
        // The feedback's turn doesn't switch agy back to plan mode.
        let set: Vec<_> = requests(dir.path())
            .into_iter()
            .filter(|(method, _)| method == "session/set_mode")
            .map(|(_, params)| params["modeId"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(set, ["plan", "default"]);
        assert_eq!(modes_changed(&state, &session.id), ["default"]);
    }

    /// When agy enters plan mode on its own, the transcript says so, but
    /// sandboxed commands go on asking: only the user's pick of plan mode
    /// allows them. That also holds when agy returns to a plan mode it left.
    #[tokio::test]
    async fn an_antigravity_agent_cant_allow_itself_commands_with_plan_mode() {
        for (picked, reported) in [
            ("default", &["plan"][..]),
            ("plan", &["default", "plan"][..]),
        ] {
            let fx = crate::git::tests::fixture();
            let dir = tempfile::tempdir().unwrap();
            let reset_in = json!({"CommandLine": "git reset --hard", "BypassSandbox": false});
            let [r_start, r_done] = tool("cmd_reset", "run_command", reset_in.clone());
            let mut steps: Vec<_> = reported.iter().map(|m| mode_update(m)).collect();
            steps.extend([
                r_start,
                permission_step("cmd_reset", "run_command", reset_in),
                r_done,
                end(10),
            ]);
            let agy = fake(
                dir.path(),
                json!({"session_id": "agy-perm", "prompts": [{"steps": steps}]}),
            );
            let state = state_with_antigravity(&fx, dir.path(), agy);
            let session = start(&state, &fx, picked, None).await;

            wait_for_approval_id(&state, &session.id, "cmd_reset").await;
            // What feedback on a denial and a handoff go by.
            let (mode, _) = turn_settings(&state, &session.id).unwrap();
            assert_eq!(mode.as_str(), "default");
            assert_eq!(modes_changed(&state, &session.id), reported);
            let allow = Decision {
                allow: true,
                ..Default::default()
            };
            assert!(approve(&state, &session.id, "cmd_reset", allow).unwrap());
            wait_for_turns(&state, &session.id, 1).await;
        }
    }

    /// The modes a `session/load` replays are from before the turn, which
    /// sets its own right after: they neither change the turn's mode nor
    /// show in the transcript.
    #[tokio::test]
    async fn an_antigravity_load_ignores_replayed_mode_changes() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let cmd_in = json!({"CommandLine": "git status", "BypassSandbox": false});
        let [c_start, c_done] = tool("cmd_2", "run_command", cmd_in.clone());
        let agy = fake(
            dir.path(),
            json!({
                "session_id": "agy-perm",
                "load": [mode_update("default")["update"]],
                "prompts": [
                    {
                        "match": "again",
                        "steps": [
                            c_start,
                            permission_step("cmd_2", "run_command", cmd_in),
                            c_done,
                            end(10),
                        ],
                    },
                    {"steps": [chunk("ok"), end(10)]},
                ],
            }),
        );
        let state = state_with_antigravity(&fx, dir.path(), agy);
        let session = start(&state, &fx, "plan", None).await;
        wait_for_turns(&state, &session.id, 1).await;

        send(&state, &session.id, "again".into(), "plan".into(), None);
        wait_for_turns(&state, &session.id, 2).await;
        assert!(
            requests(dir.path())
                .iter()
                .any(|(method, _)| method == "session/load")
        );
        assert!(approvals_asked(&state, &session.id).is_empty());
        assert!(modes_changed(&state, &session.id).is_empty());
    }

    /// An agent may report the mode its session starts in before the turn
    /// has set its own. Neither that nor the echo of the turn's mode after
    /// it is a change of the agent's own, in a new session or a loaded one.
    #[tokio::test]
    async fn an_antigravity_sessions_starting_mode_is_no_change() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let cmd_in = json!({"CommandLine": "git status", "BypassSandbox": false});
        let [c_start, c_done] = tool("cmd_{turn}", "run_command", cmd_in.clone());
        let agy = fake(
            dir.path(),
            json!({
                "session_id": "agy-perm",
                "start_mode": "default",
                "echo_mode": true,
                "prompts": [{
                    "mode": "plan",
                    "steps": [
                        c_start,
                        permission_step("cmd_{turn}", "run_command", cmd_in),
                        c_done,
                        end(10),
                    ],
                }],
            }),
        );
        let state = state_with_antigravity(&fx, dir.path(), agy);
        let session = start(&state, &fx, "plan", None).await;
        wait_for_turns(&state, &session.id, 1).await;
        assert!(modes_changed(&state, &session.id).is_empty());

        send(&state, &session.id, "again".into(), "plan".into(), None);
        wait_for_turns(&state, &session.id, 2).await;
        assert!(
            requests(dir.path())
                .iter()
                .any(|(method, _)| method == "session/load")
        );
        assert!(modes_changed(&state, &session.id).is_empty());
        // Both turns ran in plan mode, which allows sandboxed commands.
        assert!(approvals_asked(&state, &session.id).is_empty());
    }

    /// Outside `plan` mode, sandboxed `run_command` requests still prompt.
    #[tokio::test]
    async fn an_antigravity_default_turn_prompts_for_sandboxed_commands() {
        let fx = crate::git::tests::fixture();
        let dir = tempfile::tempdir().unwrap();
        let input = json!({"CommandLine": "git status", "BypassSandbox": false});
        let [start_call, done_call] = tool("cmd_1", "run_command", input.clone());
        let agy = fake(
            dir.path(),
            json!({
                "session_id": "agy-perm",
                "prompts": [{
                    "steps": [
                        start_call,
                        permission_step("cmd_1", "run_command", input),
                        done_call,
                        end(10),
                    ],
                }],
            }),
        );
        let state = state_with_antigravity(&fx, dir.path(), agy);
        let session = start(&state, &fx, "default", None).await;
        wait_for_approval_id(&state, &session.id, "cmd_1").await;
        assert_eq!(approvals_asked(&state, &session.id), ["cmd_1"]);
        assert!(
            approve(
                &state,
                &session.id,
                "cmd_1",
                Decision {
                    allow: true,
                    ..Default::default()
                },
            )
            .unwrap()
        );
        wait_for_turns(&state, &session.id, 1).await;
    }
}
