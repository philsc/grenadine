//! grenadine: a local web server for reviewing GitHub PRs version by version.
//!
//! The binary in main.rs embeds the web UI's files and calls [`run`]. They
//! live apart so that this crate compiles while the UI's WebAssembly does.

mod acp;
mod agent;
mod antigravity;
mod api;
pub mod assets;
mod attachments;
mod auto_review;
mod claude;
mod claude_update;
mod cleanup;
mod codex;
mod db;
mod devin;
mod dictation;
mod git;
mod github;
mod handoff;
mod inbox_search;
mod inboxes;
mod mcp;
mod needs_input;
mod pr_plan;
mod push_prs;
mod ratelimit;
mod reflow;
mod rpc;
mod slash_commands;
mod stack;
mod summary;
mod sync;
mod system;
mod terminal;
mod unstaged;
mod update;

#[cfg(test)]
mod test_util {
    /// Writes `contents` to `path` as an executable, from a child
    /// process: a write fd open in the test process leaks into the
    /// children other test threads fork, and exec'ing the file while
    /// it's held open for writing fails with "Text file busy".
    pub(crate) fn write_executable(path: &std::path::Path, contents: &str) {
        use std::io::Write as _;
        let mut writer = std::process::Command::new("sh")
            .args(["-c", "cat > \"$0\" && chmod 755 \"$0\""])
            .arg(path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        writer
            .stdin
            .take()
            .unwrap()
            .write_all(contents.as_bytes())
            .unwrap();
        assert!(writer.wait().unwrap().success());
    }
}

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::Parser;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{Mutex, Notify, broadcast};

/// How long shutdown may take before the process exits anyway.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Parser)]
#[command(about = "Review the versions of your GitHub PRs")]
struct Args {
    /// A local clone of a GitHub repository whose PRs to show, as PATH or
    /// PATH:REMOTE. REMOTE, `origin` by default, must point at the GitHub
    /// repository; it only identifies the repository, fetches go over
    /// HTTPS. Repeat for several repositories.
    #[arg(long = "repo", required = true, value_name = "PATH[:REMOTE]")]
    repos: Vec<String>,

    /// The IP address to serve the UI on, e.g. 0.0.0.0 or :: for all
    /// interfaces.
    #[arg(long, default_value_t = IpAddr::V4(Ipv4Addr::LOCALHOST))]
    bind: IpAddr,

    /// The port to serve the UI on.
    #[arg(long, default_value_t = 8765)]
    port: u16,

    /// The SQLite database. Defaults to $XDG_DATA_HOME/grenadine/grenadine.db.
    #[arg(long)]
    db: Option<PathBuf>,

    /// Seconds between polls of GitHub.
    #[arg(long, default_value_t = 60)]
    poll_interval: u64,

    /// Seconds between searches of the inboxes that don't sync in
    /// background.
    #[arg(long, default_value_t = 600)]
    off_inbox_interval: u64,

    /// A regex matching the trunk branches. Stacks end at a trunk: a PR
    /// into a trunk has no parent PR, and a PR from a trunk has no PRs on
    /// top of it. The regex isn't anchored implicitly and supports
    /// lookaround, e.g. `^(?!dev/)` for everything but `dev/` branches.
    #[arg(long, default_value = stack::DEFAULT_TRUNK, value_parser = fancy_regex::Regex::new)]
    trunk: fancy_regex::Regex,

    /// The GitHub API to talk to; tests point it at a fake.
    #[arg(long, hide = true, default_value = github::API)]
    github_api: String,

    /// Seconds between the looks on GitHub for a finished review's
    /// review, which GitHub can take a moment to show. Tests shorten them.
    #[arg(long, hide = true, value_delimiter = ',', default_value = "0,5,20")]
    review_post_checks: Vec<u64>,

    /// Seconds before each time the session of a review that isn't on
    /// GitHub is asked again to post it. Tests shorten them.
    #[arg(long, hide = true, value_delimiter = ',', default_value = "60,300")]
    review_post_retries: Vec<u64>,

    /// The Claude Code executable that agent sessions run.
    #[arg(long, default_value = "claude")]
    claude: PathBuf,

    /// Hours between runs of `claude update`, the first at startup. Claude
    /// Code doesn't update itself under `claude -p`. 0 turns it off.
    #[arg(long, default_value_t = 6)]
    claude_update_hours: u64,

    /// The Devin executable that agent sessions run.
    #[arg(long, default_value = "devin")]
    devin: PathBuf,

    /// The model a Devin session's summary and its cleanup scan run on.
    #[arg(
        long,
        alias = "devin-summary-model",
        default_value = "claude-haiku-5-5-medium"
    )]
    devin_job_model: String,

    /// The model the checks of Devin sessions' cleanup items run on, and
    /// the handoffs written from Devin sessions' transcripts.
    #[arg(long, default_value = "claude-sonnet-5-5-medium")]
    devin_prune_model: String,

    /// The Antigravity executable that agent sessions run. It has to be
    /// one that speaks ACP (`agy acp`), which the 1.5 releases do.
    #[arg(long, default_value = "agy")]
    antigravity: PathBuf,

    /// The model an Antigravity session's summary and its cleanup scan run
    /// on.
    #[arg(long, default_value = "gemini-4-hydrogen-low")]
    antigravity_job_model: String,

    /// The model the checks of Antigravity sessions' cleanup items run on,
    /// and the handoffs written from Antigravity sessions' transcripts.
    #[arg(long, default_value = "gemini-4-carbon-medium")]
    antigravity_prune_model: String,

    /// The Codex executable that agent sessions run, through its
    /// `codex app-server`.
    #[arg(long, default_value = "codex")]
    codex: PathBuf,

    /// The model a Codex session's summary and its cleanup scan run on, and
    /// its reasoning effort.
    #[arg(long, default_value = "gpt-6-luna/low")]
    codex_job_model: String,

    /// The model the checks of Codex sessions' cleanup items run on, and the
    /// handoffs written from Codex sessions' transcripts, and its reasoning
    /// effort.
    #[arg(long, default_value = "gpt-6.2-sol/medium")]
    codex_prune_model: String,

    /// The shell that terminals in agent sessions run, as a login shell.
    /// Defaults to the user's login shell.
    #[arg(long)]
    shell: Option<PathBuf>,

    /// Where agent sessions' git worktrees go. Defaults to a `worktrees`
    /// directory next to the database.
    #[arg(long)]
    worktrees: Option<PathBuf>,

    /// A ggml Whisper model, e.g. ggml-small.en-q5_1.bin, for dictating
    /// into text boxes. Defaults to the models that
    /// //grenadine/server:with_dictation keeps in a `whisper` directory next
    /// to the database, if they're there; without them, dictation is off.
    #[arg(long, conflicts_with = "no_dictation")]
    whisper_model: Option<PathBuf>,

    /// A smaller, faster ggml Whisper model, e.g. ggml-base.en-q5_1.bin,
    /// for the preview of the phrase being spoken. Defaults to
    /// --whisper-model, which then transcribes one thing at a time:
    /// previews pause while a finished phrase is transcribed.
    #[arg(long, requires = "whisper_model")]
    whisper_preview_model: Option<PathBuf>,

    /// Transcribes dictation with a fake that needs no model; for tests.
    #[arg(long, hide = true, conflicts_with_all = ["whisper_model", "no_dictation"])]
    fake_dictation: bool,

    /// Turns dictation off, even with the models kept next to the database.
    #[arg(long)]
    no_dictation: bool,
}

fn default_db() -> Result<PathBuf> {
    let data = match std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        Some(d) => PathBuf::from(d),
        None => {
            PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?).join(".local/share")
        }
    };
    Ok(data.join("grenadine/grenadine.db"))
}

/// The Whisper models for dictation, finals and previews: the ones given,
/// else the ones kept in `kept`. None when dictation is `off` or there are
/// none.
fn whisper_models(
    model: Option<PathBuf>,
    preview_model: Option<PathBuf>,
    off: bool,
    kept: &Path,
) -> Option<(PathBuf, Option<PathBuf>)> {
    if off {
        return None;
    }
    match model {
        Some(model) => Some((model, preview_model)),
        None => dictation::kept_models(kept),
    }
}

/// The URL that local processes reach the server at.
fn local_url(addr: SocketAddr) -> String {
    let ip = match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    format!("http://{}", SocketAddr::new(ip, addr.port()))
}

fn open_repos(specs: &[String], token: &str) -> Result<BTreeMap<String, Arc<sync::ClonedRepo>>> {
    let mut repos = BTreeMap::new();
    for spec in specs {
        // Only split off a remote when what follows the last colon looks
        // like one, so paths with colons still work.
        let (path, remote) = match spec.rsplit_once(':') {
            Some((p, r)) if !r.is_empty() && !r.contains('/') => (p, r),
            _ => (spec.as_str(), "origin"),
        };
        let repo = git::Repo::open(path.as_ref(), remote)?.with_token(token);
        tracing::info!("{} is {}", repo.path.display(), repo.slug);
        if repos.contains_key(&repo.slug) {
            bail!("{} is configured twice", repo.slug);
        }
        repos.insert(
            repo.slug.clone(),
            Arc::new(sync::ClonedRepo {
                repo,
                git_lock: Mutex::new(()),
            }),
        );
    }
    Ok(repos)
}

/// Listens for SIGINT and SIGTERM; both listeners are created up front so
/// that repeated signals are still caught by `wait`.
struct Signals {
    int: Signal,
    term: Signal,
}

impl Signals {
    fn new() -> Result<Signals> {
        Ok(Signals {
            int: signal(SignalKind::interrupt())?,
            term: signal(SignalKind::terminate())?,
        })
    }

    async fn wait(&mut self) {
        tokio::select! {
            _ = self.int.recv() => {}
            _ = self.term.recv() => {}
        }
    }
}

pub use update::{FAILED_ENV as UPDATE_FAILED_ENV, Failed as UpdateFailed, Restart};

/// Takes what a failed restart left in the environment, see
/// [`update::take_failed`].
///
/// # Safety
///
/// No other thread may be running.
pub unsafe fn take_update_failure() -> Option<UpdateFailed> {
    // SAFETY: passed on to the caller.
    unsafe { update::take_failed() }
}

/// What to do once the server has shut down.
pub enum Exit {
    Stop,
    /// Exec the new version with this process's arguments.
    Restart(Restart),
}

/// Runs the server with the command line's arguments. [`assets::set`] must
/// have been called before. `failed` is what [`take_update_failure`] took.
pub async fn run(failed: Option<UpdateFailed>) -> Result<Exit> {
    // Claude Code runs the server's binary as the cleanup jobs' hook.
    if std::env::args().nth(1).as_deref() == Some(cleanup::BASH_HOOK_ARG) {
        std::process::exit(cleanup::bash_hook());
    }
    if std::env::args().nth(1).as_deref() == Some(update::INSTALL_ARG) {
        std::process::exit(update::install());
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();
    // Use the process-wide crypto provider bundled with rustls (ring).
    let _ = rustls::crypto::ring::default_provider().install_default();

    let token = github::gh_token()?;
    let repos = open_repos(&args.repos, &token)?;
    let db_path = match args.db {
        Some(p) => p,
        None => default_db()?,
    };
    // Bazel runs in another directory.
    let db_path = std::path::absolute(db_path)?;
    let mut update_dir = db_path.clone().into_os_string();
    update_dir.push("-update");
    let update = update::Updater::new(
        update::Build::detect(&token, update_dir.into(), failed.as_ref()),
        failed,
    );
    let db = db::Db::open(&db_path)?;
    tracing::info!("database: {}", db_path.display());
    let github = github::GitHub::new(&token, &args.github_api)?;
    let addr = SocketAddr::new(args.bind, args.port);
    let worktrees = match args.worktrees {
        Some(p) => p,
        None => db_path.with_file_name("worktrees"),
    };
    let slices = agent::systemd_available();
    if !slices {
        tracing::warn!(
            "no systemd user manager: deleting a session only stops the processes still in its worktree"
        );
    } else if let Err(e) = agent::lower_agents_cpu_weight() {
        tracing::warn!("can't lower the sessions' CPU weight: {e:#}");
    } else if let Some(why) = agent::cpu_weight_caveat() {
        tracing::warn!("{why}");
    }
    // Before serving, since a session being created has a worktree but no
    // row yet. The output bases of what it removes go next.
    if let Err(e) = agent::remove_orphaned_worktrees(&db, &repos, &worktrees) {
        tracing::warn!("can't remove orphaned worktrees: {e:#}");
    }
    // A thread rather than spawn_blocking, which shutting down would wait for.
    std::thread::spawn({
        let worktrees = worktrees.clone();
        move || agent::remove_orphaned_output_bases(&worktrees)
    });
    let claude = args.claude.clone();
    let mut agents = agent::Agents::new(
        &db,
        args.claude,
        devin::DevinConfig {
            exe: args.devin,
            job_model: args.devin_job_model,
            prune_model: args.devin_prune_model,
        },
        antigravity::AntigravityConfig {
            exe: args.antigravity,
            job_model: args.antigravity_job_model,
            prune_model: args.antigravity_prune_model,
        },
        codex::CodexConfig {
            exe: args.codex,
            job_model: args.codex_job_model,
            prune_model: args.codex_prune_model,
        },
        worktrees,
        local_url(addr),
        slices,
        true,
        true,
    )?;
    if let Some(shell) = args.shell {
        agents.terminals = terminal::Terminals::new(shell);
    }
    for (what, dir) in [
        ("images", agents.images()),
        ("attachments", agents.attachments()),
    ] {
        if let Err(e) = agent::remove_orphaned_session_dirs(&db, dir) {
            tracing::warn!("can't remove orphaned {what}: {e:#}");
        }
    }

    if let Err(e) = auto_review::start_watching(&db, repos.keys(), agent::now()) {
        tracing::warn!("can't set up reviewing PRs: {e:#}");
    }

    let dictation = if args.fake_dictation {
        dictation::Dictation::with(Arc::new(dictation::FakeTranscriber::default()))
    } else {
        let kept = db_path.with_file_name("whisper");
        match whisper_models(
            args.whisper_model,
            args.whisper_preview_model,
            args.no_dictation,
            &kept,
        ) {
            Some((finals, previews)) => {
                match &previews {
                    Some(p) => tracing::info!(
                        "dictation: {}, previews with {}",
                        finals.display(),
                        p.display()
                    ),
                    None => tracing::info!("dictation: {}", finals.display()),
                }
                dictation::Dictation::from_models(finals, previews)?
            }
            None => {
                if args.no_dictation {
                    tracing::info!("dictation is off: --no-dictation");
                } else {
                    tracing::info!(
                        "dictation is off: no --whisper-model, and no model kept in {}",
                        kept.display()
                    );
                }
                dictation::Dictation::off()
            }
        }
    };

    let mut signals = Signals::new()?;
    let shutdown = tokio_util::sync::CancellationToken::new();
    let state = Arc::new(sync::State {
        db,
        github,
        agents,
        repos,
        trunk: args.trunk,
        events: broadcast::channel(256).0,
        sync_status: std::sync::Mutex::default(),
        poke: Notify::new(),
        on_demand: std::sync::Mutex::new(BTreeSet::new()),
        watched: std::sync::Mutex::new(BTreeMap::new()),
        off_inbox_interval: Duration::from_secs(args.off_inbox_interval),
        posted_checks: args
            .review_post_checks
            .iter()
            .map(|&s| Duration::from_secs(s))
            .collect(),
        post_retries: args
            .review_post_retries
            .iter()
            .map(|&s| Duration::from_secs(s))
            .collect(),
        inbox_searches: std::sync::Mutex::new(sync::InboxSearches::default()),
        following_up: std::sync::Mutex::new(BTreeSet::new()),
        review_locks: std::sync::Mutex::default(),
        merges: std::sync::Mutex::default(),
        starting_merges: std::sync::Mutex::default(),
        db_dir: db_path.parent().unwrap_or(db_path.as_path()).to_owned(),
        started_at: agent::now(),
        system: system::Sampler::default(),
        viewer: std::sync::Mutex::new(None),
        fresh: std::sync::Mutex::new(BTreeMap::new()),
        update,
        shutdown: shutdown.clone(),
        dictation,
    });
    // No request from before the restart is waiting anymore.
    if let Err(e) = agent::expire_orphaned_approvals(&state) {
        tracing::warn!("can't expire the permission requests left open: {e:#}");
    }
    // Nor does any hint from before it still reach its turn.
    if let Err(e) = agent::drop_orphaned_hints(&state) {
        tracing::warn!("can't drop the hints left undelivered: {e:#}");
    }
    // Nor is any handoff from before it still being written.
    if let Err(e) = handoff::fail_orphaned(&state) {
        tracing::warn!("can't fail the handoffs left being written: {e:#}");
    }
    let sync_task = tokio::spawn(sync::run(
        state.clone(),
        Duration::from_secs(args.poll_interval.max(1)),
    ));
    // Shutting down doesn't wait for it; dropping it kills its claude.
    tokio::spawn(cleanup::prune_loop(state.clone()));
    tokio::spawn(attachments::sweep_loop(state.agents.uploads().to_owned()));
    // Counts the sessions' unstaged changes off the request path.
    tokio::spawn(unstaged::run(state.clone()));
    // Shutting down doesn't wait for it; dropping it kills its claude.
    if args.claude_update_hours > 0 {
        tokio::spawn(claude_update::run(
            claude,
            Duration::from_secs(args.claude_update_hours.saturating_mul(3600)),
            shutdown.clone(),
        ));
    }
    // Listing the backends' models can take a while, so it starts now
    // rather than with the first page or prompt.
    tokio::spawn({
        let state = state.clone();
        async move {
            state.agents.backends().await;
        }
    });

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("can't listen on {addr}"))?;
    tracing::info!("serving on http://{addr}/");
    let serve_shutdown = shutdown.clone();
    let updating = state.clone();
    let mut server_task = tokio::spawn(async move {
        axum::serve(listener, api::router(state))
            .with_graceful_shutdown(serve_shutdown.cancelled_owned())
            .await
    });

    let mut exit = Exit::Stop;
    tokio::select! {
        _ = signals.wait() => {}
        restart = updating.update.restart_requested() => exit = Exit::Restart(restart),
        r = &mut server_task => return r.context("server task panicked")?.context("can't serve").map(|()| Exit::Stop),
    }
    tracing::info!("shutting down");
    shutdown.cancel();
    tokio::select! {
        r = async {
            let served = server_task.await.context("server task panicked");
            let synced = sync_task.await.context("sync task panicked");
            // An update that was building or waiting puts the clone back.
            updating.update.finished().await;
            // One that was ready to restart too, if a signal came first.
            if matches!(exit, Exit::Stop) {
                update::abandon(&updating).await;
            }
            served??;
            synced
        } => match r {
            // The new version gets to serve whatever became of the tasks,
            // which may have panicked long ago.
            Err(e) if matches!(exit, Exit::Restart(_)) => {
                tracing::error!("restarting anyway: {e:#}");
            }
            r => r?,
        },
        // Dropping the runtime would wait forever on spawn_blocking git
        // work, so timeouts and repeated signals exit the process directly.
        _ = tokio::time::sleep(SHUTDOWN_TIMEOUT) => {
            tracing::warn!("shutdown timed out");
            // main doesn't wait for that work before a restart.
            if matches!(exit, Exit::Restart(_)) {
                return Ok(exit);
            }
            std::process::exit(1);
        }
        _ = signals.wait() => {
            tracing::warn!("forced shutdown");
            std::process::exit(1);
        }
    }
    Ok(exit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictates_with_the_kept_models_by_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(whisper_models(None, None, false, dir.path()), None);
        let model = dir.path().join(dictation::KEPT_MODEL);
        std::fs::write(&model, "").unwrap();
        assert_eq!(
            whisper_models(None, None, false, dir.path()),
            Some((model, None))
        );
    }

    #[test]
    fn dictates_with_the_given_models_over_the_kept_ones() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(dictation::KEPT_MODEL), "").unwrap();
        let given = PathBuf::from("/models/a.bin");
        let preview = PathBuf::from("/models/b.bin");
        assert_eq!(
            whisper_models(
                Some(given.clone()),
                Some(preview.clone()),
                false,
                dir.path()
            ),
            Some((given, Some(preview)))
        );
    }

    #[test]
    fn dictates_with_no_models_when_off() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(dictation::KEPT_MODEL), "").unwrap();
        assert_eq!(whisper_models(None, None, true, dir.path()), None);
    }

    #[test]
    fn takes_no_dictation_with_a_model() {
        let parsed = Args::try_parse_from([
            "grenadine",
            "--repo=/r",
            "--no-dictation",
            "--whisper-model=/m.bin",
        ]);
        assert!(parsed.is_err());
    }
}
