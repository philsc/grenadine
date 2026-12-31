//! The grenadine binary: the server with the web UI's files embedded.

use std::os::unix::process::CommandExt as _;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use grenadine_server::assets::{self, Asset};
use grenadine_server::{Exit, Restart, UPDATE_FAILED_ENV as FAILED_ENV};

/// How long a restart waits for blocking work, and then for killed child
/// processes, to end.
const RESTART_GRACE: Duration = Duration::from_secs(2);

const ASSETS: &[Asset] = &[
    Asset {
        path: "/",
        content_type: "text/html; charset=utf-8",
        bytes: include_bytes!(env!("GRENADINE_INDEX_HTML")),
    },
    Asset {
        path: "/style.css",
        content_type: "text/css; charset=utf-8",
        bytes: include_bytes!(env!("GRENADINE_STYLE_CSS")),
    },
    Asset {
        path: "/favicon.svg",
        content_type: "image/svg+xml",
        bytes: include_bytes!(env!("GRENADINE_FAVICON_SVG")),
    },
    Asset {
        path: "/highlight_worker.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!(env!("GRENADINE_HIGHLIGHT_WORKER_JS")),
    },
    Asset {
        path: "/grenadine_web.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!(env!("GRENADINE_WEB_JS")),
    },
    Asset {
        path: "/grenadine_web_bg.wasm",
        content_type: "application/wasm",
        bytes: include_bytes!(env!("GRENADINE_WEB_WASM")),
    },
    Asset {
        path: "/xterm.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!(env!("GRENADINE_XTERM_JS")),
    },
    Asset {
        path: "/xterm.css",
        content_type: "text/css; charset=utf-8",
        bytes: include_bytes!(env!("GRENADINE_XTERM_CSS")),
    },
    Asset {
        path: "/addon-fit.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!(env!("GRENADINE_XTERM_FIT_JS")),
    },
];

fn main() -> Result<()> {
    assets::set(ASSETS);
    // SAFETY: the runtime, and with it any other thread, doesn't exist yet.
    let failed = unsafe { grenadine_server::take_update_failure() };
    // Not #[tokio::main]: a restart may only exec once the runtime is gone,
    // since dropping its tasks kills the processes they run.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    match runtime.block_on(grenadine_server::run(failed))? {
        Exit::Stop => Ok(()),
        Exit::Restart(restart) => {
            // Nothing reads tokio's signal handlers anymore.
            reset_signals();
            runtime.shutdown_timeout(RESTART_GRACE);
            reap_children();
            exec(&restart)
        }
    }
}

/// Has SIGINT and SIGTERM end the process.
fn reset_signals() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        // SAFETY: the default action is no handler that could be unsafe.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
    }
}

/// Collects the child processes that have ended: the new version keeps
/// this process's PID, and would keep them as zombies.
fn reap_children() {
    let deadline = Instant::now() + RESTART_GRACE;
    while Instant::now() < deadline {
        // SAFETY: waitpid accepts a null status pointer.
        match unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) } {
            -1 => return,
            0 => std::thread::sleep(Duration::from_millis(20)),
            _ => {}
        }
    }
}

/// Replaces this process with the new version, run with the same
/// arguments except the repositories, which are saved. If that fails, it
/// runs this version again instead, which shows the failure and puts the
/// clone back.
fn exec(restart: &Restart) -> Result<()> {
    let binary = &restart.binary;
    let args = grenadine_server::restart_args(std::env::args_os().skip(1));
    let error = std::process::Command::new(binary).args(&args).exec();
    let error = format!("can't run {}: {error}", binary.display());
    eprintln!("{error}; going on with the version that ran");
    // Rather than its path: an update may have removed the file since.
    let mut again = std::process::Command::new("/proc/self/exe");
    if let Some(name) = std::env::args_os().next() {
        again.arg0(name);
    }
    let again = again
        .args(&args)
        .env(FAILED_ENV, restart.failed(&error))
        .exec();
    Err(again).context(error)
}
