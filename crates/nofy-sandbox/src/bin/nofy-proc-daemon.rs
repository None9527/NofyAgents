//! Resident process daemon & isolated worker bootstrap binary (`nofy-proc-daemon`).
//!
//! Supported modes (checked strictly before starting any threads or Tokio):
//! - `--isolate-worker <fd:N> <program> [args...]`
//! - `--process-tree-bootstrap <fd:N>`
//! - `--process-session-bootstrap <fd:N>`
//! - `--probe`
//! - `--daemon [--daemonize] --socket <path> [--cgroup-journal <dir>] [--watch-dir <dir>] [--idle-timeout-secs <n>]`

use nofy_sandbox::{bootstrap, confine, daemon, isolation};
use std::path::PathBuf;

fn main() {
    // 1. Pre-Tokio single-threaded worker / bootstrap entries (must run before any threads).
    if let Some(code) = isolation::worker_entry() {
        std::process::exit(code);
    }
    if let Some(code) = bootstrap::worker_entry() {
        std::process::exit(code);
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.split_first() {
        Some((cmd, _)) if cmd == "--probe" => {
            let report = serde_json::json!({
                "platform_supported": confine::platform_supported(),
                "cgroup_v2_mounted": confine::cgroup_v2_mounted(),
                "landlock_abi": isolation::landlock_abi(),
                "worker_isolation": confine::worker_isolation_report(),
                "pid": std::process::id(),
            });
            println!("{report}");
        }
        Some((cmd, rest)) if cmd == "--daemon" => {
            let config = match parse_daemon_args(rest) {
                Ok(cfg) => cfg,
                Err(message) => {
                    eprintln!("nofy-proc-daemon: {message}");
                    std::process::exit(2);
                }
            };
            if let Err(err) = daemon::run_daemon(config) {
                eprintln!("nofy-proc-daemon: {err}");
                std::process::exit(1);
            }
        }
        _ => {
            eprintln!(
                "usage:\n  \
                 nofy-proc-daemon --daemon [--daemonize] --socket <path> [--cgroup-journal <dir>] [--watch-dir <dir>] [--idle-timeout-secs <n>]\n  \
                 nofy-proc-daemon --probe\n  \
                 nofy-proc-daemon --isolate-worker <fd:N> <program> [args...]\n  \
                 nofy-proc-daemon --process-tree-bootstrap <fd:N>\n  \
                 nofy-proc-daemon --process-session-bootstrap <fd:N>"
            );
            std::process::exit(2);
        }
    }
}

fn parse_daemon_args(args: &[String]) -> Result<daemon::DaemonConfig, String> {
    let mut socket_path: Option<PathBuf> = None;
    let mut cgroup_journal: Option<PathBuf> = None;
    let mut watch_dir: Option<PathBuf> = None;
    let mut idle_timeout_secs: u64 = 300;
    let mut daemonize = false;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--daemonize" => {
                daemonize = true;
            }
            "--socket" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for --socket".to_string())?;
                socket_path = Some(PathBuf::from(value));
            }
            "--cgroup-journal" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for --cgroup-journal".to_string())?;
                cgroup_journal = Some(PathBuf::from(value));
            }
            "--watch-dir" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for --watch-dir".to_string())?;
                watch_dir = Some(PathBuf::from(value));
            }
            "--idle-timeout-secs" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "missing value for --idle-timeout-secs".to_string())?;
                idle_timeout_secs = value
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --idle-timeout-secs value: {value}"))?;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    let socket_path = socket_path.ok_or_else(|| "--socket <path> is required".to_string())?;
    Ok(daemon::DaemonConfig {
        socket_path,
        cgroup_journal,
        watch_dir,
        idle_timeout_secs,
        daemonize,
    })
}
