//! Real integration tests for `nofy-proc-daemon` cross-Host-restart PTY survival,
//! `0700`/`0600` Unix socket security, `input_seq` deduplication, ephemeral session
//! cleanup, and one-shot cancellation.
#![cfg(target_os = "linux")]
#![allow(clippy::disallowed_methods)]

use nofy_sandbox::{
    DaemonClient, IdleShutdownOutcome, Invocation, NamespaceLimits, ProcessTreeManager,
    RuntimeSpec, SandboxSpec, SingleProcessProfile,
};
use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const DAEMON_BIN: &str = env!("CARGO_BIN_EXE_nofy-proc-daemon");

fn make_private_dir(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

fn prepare_sandbox_spec(state_dir: &Path, name: &str) -> (SandboxSpec, PathBuf) {
    let private_root = std::fs::canonicalize(state_dir).unwrap();
    let scratch_root = private_root.join("loader/scratch").join(name);
    let artifact_root = private_root.join("loader/artifacts/trees").join(name);
    let lifecycle_dir = private_root.join("loader/lifecycle");
    make_private_dir(&scratch_root);
    make_private_dir(&artifact_root);
    make_private_dir(&lifecycle_dir);
    let lease_file = lifecycle_dir.join("lease.lock");
    if !lease_file.exists() {
        std::fs::File::create(&lease_file).unwrap();
    }

    let mut local_paths = Vec::new();
    for path in ["/usr", "/lib", "/lib64"] {
        let p = Path::new(path);
        if p.exists() {
            local_paths.push(nofy_sandbox::LocalMount {
                path: p.to_path_buf(),
                execute: true,
            });
        }
    }
    if Path::new("/etc/ld.so.cache").exists() {
        local_paths.push(nofy_sandbox::LocalMount {
            path: PathBuf::from("/etc/ld.so.cache"),
            execute: false,
        });
    }

    (
        SandboxSpec {
            root: scratch_root,
            runtime: RuntimeSpec::Local { paths: local_paths },
            artifact: artifact_root.clone(),
            private_root,
            directories: vec![],
        },
        artifact_root,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn surviving_pty_continues_output_across_client_destroy_and_reattach_with_input_dedup() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    make_private_dir(&state_dir);

    let client_v1 = DaemonClient::open_for_state_dir(&state_dir).unwrap();
    client_v1.install_helper(Path::new(DAEMON_BIN)).unwrap();

    // Probe must succeed on Linux with Landlock ABI3; skip honestly if unavailable.
    let probe_scratch = state_dir.join("loader/scratch");
    make_private_dir(&probe_scratch);
    let probe = match client_v1.probe_sync(
        &probe_scratch,
        &std::fs::canonicalize(&state_dir).unwrap(),
        None,
    ) {
        Ok(report) => report,
        Err(err) if err.to_string().contains("isolation_unavailable") => return,
        Err(err) => panic!("daemon probe failed: {err}"),
    };
    assert_eq!(probe["enforced"], true, "{probe}");

    // Verify 0700 socket dir and 0600 socket permissions.
    let dir_mode = std::fs::symlink_metadata(client_v1.socket_dir())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let sock_mode = std::fs::symlink_metadata(client_v1.socket_path())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700, "socket directory must be 0700");
    assert_eq!(sock_mode, 0o600, "daemon socket must be 0600");

    let (daemon_pid_v1, proto) = client_v1.ping().await.unwrap();
    assert_eq!(proto, nofy_sandbox::protocol::PROTOCOL_VERSION);

    // Interactive Python script in a real PTY that emits periodic ticks while Host is
    // down and echoes interactive lines until told "QUIT".
    let (survive_spec, survive_artifact) = prepare_sandbox_spec(&state_dir, "survive");
    let script_path = survive_artifact.join("pty_worker.py");
    std::fs::write(
        &script_path,
        r#"import os, select, sys, time
sys.stdout.write("READY\n")
sys.stdout.flush()
tick = 0
last = time.monotonic()
buf = ""
while True:
    r, _, _ = select.select([0], [], [], 0.05)
    now = time.monotonic()
    if now - last >= 0.08 and tick < 12:
        tick += 1
        sys.stdout.write(f"TICK:{tick}\n")
        sys.stdout.flush()
        last = now
    if r:
        chunk = os.read(0, 1024).decode("utf-8", "replace")
        if not chunk:
            break
        buf += chunk
        while "\n" in buf or "\r" in buf:
            sep = "\n" if "\n" in buf else "\r"
            line, buf = buf.split(sep, 1)
            line = line.strip()
            if not line:
                continue
            if line == "QUIT":
                sys.stdout.write("BYE\n")
                sys.stdout.flush()
                sys.exit(0)
            sys.stdout.write(f"ECHO:{line}\n")
            sys.stdout.flush()
"#,
    )
    .unwrap();

    let session_id = "surviving-pty-001".to_string();
    let started = client_v1
        .session_start(
            session_id.clone(),
            PathBuf::from("/usr/bin/python3"),
            vec!["-u".into(), "/nofy/artifact/pty_worker.py".into()],
            BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
            PathBuf::from("/nofy/scratch"),
            Some(survive_spec),
            NamespaceLimits::default(),
            Duration::from_secs(60),
            65536,
            true,
            24,
            80,
            true, // survive_host_restart = true!
        )
        .await
        .unwrap();
    assert_eq!(started.state, "running");
    assert!(started.survive_host_restart);

    // Also start a non-surviving ephemeral PTY to confirm cleanup_ephemeral kills it
    // without touching the surviving PTY.
    let (ephemeral_spec, _) = prepare_sandbox_spec(&state_dir, "ephemeral");
    let ephemeral = client_v1
        .session_start(
            "ephemeral-pty-002".into(),
            PathBuf::from("/usr/bin/python3"),
            vec![
                "-u".into(),
                "-c".into(),
                "import time; time.sleep(30)".into(),
            ],
            BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
            PathBuf::from("/nofy/scratch"),
            Some(ephemeral_spec),
            NamespaceLimits::default(),
            Duration::from_secs(60),
            65536,
            true,
            24,
            80,
            false, // survive_host_restart = false
        )
        .await
        .unwrap();
    assert_eq!(ephemeral.state, "running");

    // Wait for initial "READY" output before simulating Host crash/restart.
    let mut cursor = 0u64;
    let mut before_text = String::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !before_text.contains("READY") {
            let snap = client_v1
                .session_attach(&session_id, cursor, 0, 4096, 200)
                .await
                .unwrap();
            cursor = snap.stdout.next_cursor;
            before_text.push_str(&String::from_utf8_lossy(&snap.stdout.data));
            if snap.eof && !before_text.contains("READY") {
                panic!(
                    "PTY exited early before READY: state={} exit={:?} err={:?} out={:?}",
                    snap.state, snap.exit_code, snap.error, before_text
                );
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for READY; output so far: {before_text:?}"));

    // Clean up non-surviving sessions, then DESTROY client_v1 completely (simulating
    // Host shutdown / crash & restart).
    client_v1.cleanup_ephemeral().await.unwrap();
    drop(client_v1);

    // Let the PTY keep emitting ticks while NO Host / DaemonClient exists!
    tokio::time::sleep(Duration::from_millis(450)).await;

    // Recreate a brand-new DaemonClient on the same state_dir (simulating restarted Host).
    let client_v2 = DaemonClient::open_for_state_dir(&state_dir).unwrap();
    client_v2.install_helper(Path::new(DAEMON_BIN)).unwrap();

    // Must connect to the EXACT SAME resident nofy-proc-daemon PID!
    let (daemon_pid_v2, _) = client_v2.ping().await.unwrap();
    assert_eq!(daemon_pid_v1, daemon_pid_v2);

    // Ephemeral session is gone; surviving session is STILL running (not abandoned!).
    let list = client_v2.session_list().await.unwrap();
    assert!(
        !list.iter().any(|s| s.session_id == "ephemeral-pty-002"),
        "ephemeral session should have been cleaned up: {list:?}"
    );
    let summary = list
        .iter()
        .find(|s| s.session_id == session_id)
        .expect("surviving session must remain registered");
    assert_eq!(summary.state, "running");
    assert!(summary.survive_host_restart);
    assert!(!summary.eof);

    // Reattach from `cursor` and verify downtime ticks were buffered while Host was gone.
    let reattached = client_v2
        .session_attach(&session_id, cursor, 0, 65536, 500)
        .await
        .unwrap();
    assert_eq!(reattached.state, "running");
    let downtime_text = String::from_utf8_lossy(&reattached.stdout.data).into_owned();
    assert!(
        downtime_text.contains("TICK:"),
        "expected buffered downtime output after restart, got: {downtime_text:?}"
    );
    cursor = reattached.stdout.next_cursor;

    // Resize surviving PTY after restart.
    client_v2
        .session_resize(&session_id, 40, 120)
        .await
        .unwrap();

    // Send interactive command with monotonic `input_seq = 1`.
    let ack1 = client_v2
        .session_write(&session_id, 1, b"HELLO_AFTER_RESTART\n".to_vec(), false)
        .await
        .unwrap();
    assert!(!ack1.deduplicated);
    assert_eq!(ack1.input_seq, 1);

    // Replay the exact same `(input_seq = 1, bytes)` -> MUST be deduplicated without a second write!
    let ack1_dup = client_v2
        .session_write(&session_id, 1, b"HELLO_AFTER_RESTART\n".to_vec(), false)
        .await
        .unwrap();
    assert!(ack1_dup.deduplicated);

    assert_eq!(
        client_v2.shutdown_idle_if_running().await.unwrap(),
        IdleShutdownOutcome::Busy
    );
    // Reusing `input_seq = 1` with DIFFERENT bytes -> MUST return Conflict!
    let conflict = client_v2
        .session_write(&session_id, 1, b"DIFFERENT\n".to_vec(), false)
        .await
        .unwrap_err();
    assert!(
        matches!(conflict, nofy_sandbox::SandboxError::Conflict(_)),
        "expected Conflict on mismatched input_seq reuse, got: {conflict}"
    );

    // Read echo of HELLO_AFTER_RESTART and confirm it appears only ONCE.
    let mut after_text = String::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !after_text.contains("ECHO:HELLO_AFTER_RESTART") {
            let snap = client_v2
                .session_attach(&session_id, cursor, 0, 65536, 200)
                .await
                .unwrap();
            cursor = snap.stdout.next_cursor;
            after_text.push_str(&String::from_utf8_lossy(&snap.stdout.data));
        }
    })
    .await
    .unwrap();
    assert_eq!(
        after_text.matches("ECHO:HELLO_AFTER_RESTART").count(),
        1,
        "deduplicated input_seq must never write twice: {after_text:?}"
    );

    // Simulate a Host disconnect after submitting the exact input frame,
    // before reading its acknowledgement. The real writer must commit once.
    use nofy_sandbox::protocol::{DaemonRequest, write_frame};
    let mut stream = tokio::net::UnixStream::connect(client_v2.socket_path())
        .await
        .unwrap();
    write_frame(
        &mut stream,
        &DaemonRequest::SessionWrite {
            session_id: session_id.clone(),
            input_seq: 2,
            bytes: b"ACK_LOST\n".to_vec(),
            eof: false,
        },
    )
    .await
    .unwrap();
    drop(stream);
    let receipt = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let receipts = client_v2
                .session_input_receipts(&session_id, vec![2])
                .await
                .unwrap();
            if let Some(receipt) = receipts.get(&2)
                && receipt.state == nofy_sandbox::InputDeliveryState::Committed
            {
                break receipt.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let duplicate = client_v2
        .session_write(&session_id, 2, b"ACK_LOST\n".to_vec(), false)
        .await
        .unwrap();
    assert!(duplicate.deduplicated);
    assert_eq!(
        duplicate.confirmed_digest.as_deref(),
        Some(receipt.digest.as_str())
    );
    let mut output = String::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !output.contains("ECHO:ACK_LOST") {
            let snap = client_v2
                .session_attach(&session_id, cursor, 0, 65536, 200)
                .await
                .unwrap();
            cursor = snap.stdout.next_cursor;
            output.push_str(&String::from_utf8_lossy(&snap.stdout.data));
        }
    })
    .await
    .unwrap();
    assert_eq!(output.matches("ECHO:ACK_LOST").count(), 1);

    // Clean interactive exit via `input_seq = 3`.
    let ack2 = client_v2
        .session_write(&session_id, 3, b"QUIT\n".to_vec(), false)
        .await
        .unwrap();
    assert!(!ack2.deduplicated);

    let mut final_snap = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snap = client_v2
                .session_attach(&session_id, cursor, 0, 65536, 200)
                .await
                .unwrap();
            cursor = snap.stdout.next_cursor;
            if snap.eof {
                final_snap = Some(snap);
                break;
            }
        }
    })
    .await
    .unwrap();
    let final_snap = final_snap.unwrap();
    assert_eq!(final_snap.state, "exited");
    assert_eq!(final_snap.exit_code, Some(0));

    client_v2.shutdown_daemon(true).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_shot_single_process_cancels_and_reaps_cleanly_via_daemon() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    make_private_dir(&state_dir);
    let private_root = std::fs::canonicalize(&state_dir).unwrap();
    let scratch = private_root.join("loader/scratch/oneshot");
    make_private_dir(&scratch);

    let client = DaemonClient::open_for_state_dir(&state_dir).unwrap();
    client.install_helper(Path::new(DAEMON_BIN)).unwrap();

    let probe_scratch = private_root.join("loader/scratch");
    if let Err(err) = client.probe_sync(&probe_scratch, &private_root, None) {
        if err.to_string().contains("isolation_unavailable") {
            return;
        }
        panic!("probe failed: {err}");
    }

    let mut runtime_roots = Vec::new();
    for path in ["/usr", "/lib", "/lib64"] {
        if Path::new(path).exists() {
            runtime_roots.push(std::fs::canonicalize(path).unwrap());
        }
    }
    let mut read_only = Vec::new();
    if Path::new("/etc/ld.so.cache").exists() {
        read_only.push(std::fs::canonicalize("/etc/ld.so.cache").unwrap());
    }

    let pid_file = scratch.join("child.pid");
    std::fs::File::create(&pid_file).unwrap();
    let profile = SingleProcessProfile {
        scratch: scratch.clone(),
        scratch_files: vec![pid_file.clone()],
        read_only,
        runtime_roots,
        local_paths: vec![],
        directories: vec![],
        private_root,
        parent_pid: 1, // overwritten by daemon with daemon PID
        cpu_seconds: 10,
        environment: BTreeMap::from([("PATH".into(), "/usr/bin:/bin".into())]),
        cache_lease: None,
    };

    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let client_run = client.clone();
    let scratch_cwd = scratch.clone();
    let handle = tokio::spawn(async move {
        client_run
            .run_single_process(
                profile,
                PathBuf::from("/usr/bin/python3"),
                vec![
                    "-I".into(),
                    "-c".into(),
                    "import os,time\nopen('child.pid','w').write(str(os.getpid()))\ntime.sleep(30)"
                        .into(),
                ],
                scratch_cwd,
                vec![],
                Duration::from_secs(20),
                4096,
                4096,
                cancel,
            )
            .await
    });

    // Wait for child to write its PID, then cancel via DaemonClient.
    let child_pid: u32 = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();

    assert_eq!(
        client.shutdown_idle_if_running().await.unwrap(),
        IdleShutdownOutcome::Busy
    );
    assert!(
        !handle.is_finished(),
        "idle admission must not cancel a running operation"
    );
    cancel_trigger.cancel();
    let err = handle.await.unwrap().unwrap_err();
    assert!(err.to_string().contains("cancelled"), "{err}");

    // Verify child process is physically dead.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let alive = std::fs::read_to_string(format!("/proc/{child_pid}/stat")).is_ok_and(|s| {
                s.rsplit_once(") ")
                    .is_some_and(|(_, t)| !t.starts_with('Z'))
            });
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();

    // A briefly draining command connection may still be counted. Once
    // idle, the daemon admits only its own stop request, without spawning.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match client.shutdown_idle_if_running().await.unwrap() {
                IdleShutdownOutcome::Requested => break,
                IdleShutdownOutcome::Busy => tokio::time::sleep(Duration::from_millis(20)).await,
                IdleShutdownOutcome::NotListening => panic!("daemon disappeared before idle stop"),
            }
        }
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while client.socket_path().exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        client.shutdown_idle_if_running().await.unwrap(),
        IdleShutdownOutcome::NotListening
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_double_fork_leaves_no_zombie_and_enforces_lock_and_socket_hardening() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let client = DaemonClient::open_for_state_dir(&state_dir).unwrap();
    client.install_helper(Path::new(DAEMON_BIN)).unwrap();

    let (daemon_pid, _) = client.ping().await.unwrap();
    assert_ne!(daemon_pid, std::process::id());

    // Verify double-fork immediately reparented the daemon away from our process.
    let stat = std::fs::read_to_string(format!("/proc/{daemon_pid}/stat")).unwrap();
    let after_comm = stat.rsplit_once(") ").unwrap().1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    let ppid: u32 = fields[1].parse().unwrap();
    assert_ne!(
        ppid,
        std::process::id(),
        "daemon must be reparented via double-fork (stat={stat})"
    );

    // Verify `daemon.lock` is 0600.
    let lock_path = client.socket_path().parent().unwrap().join("daemon.lock");
    let lock_meta = std::fs::symlink_metadata(&lock_path).unwrap();
    assert!(!lock_meta.file_type().is_symlink());
    assert_eq!(lock_meta.permissions().mode() & 0o777, 0o600);

    // Verify an idle/stalled client connection that never sends a frame does not
    // block daemon shutdown (first-frame timeout + stop cancellation).
    let _stalled_conn = std::os::unix::net::UnixStream::connect(client.socket_path()).unwrap();

    client.shutdown_daemon(true).await.unwrap();

    // Wait for daemon PID to exit completely; it MUST NOT stay as a `Z` zombie!
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match std::fs::read_to_string(format!("/proc/{daemon_pid}/stat")) {
                Err(_) => break,
                Ok(s) => {
                    let state_ch = s
                        .rsplit_once(") ")
                        .and_then(|(_, t)| t.chars().next())
                        .unwrap_or('?');
                    if state_ch == 'Z' {
                        // Give PID 1 / subreaper a brief window to reap; failing
                        // after timeout catches a leaked zombie parented to us.
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        let stat = std::fs::read_to_string(format!("/proc/{daemon_pid}/stat")).unwrap_or_default();
        panic!("daemon PID {daemon_pid} remained alive or zombie after shutdown: {stat}");
    });

    // Verify a symlink planted at `daemon.lock` is rejected fail-closed via O_NOFOLLOW.
    let dir2 = tempfile::tempdir().unwrap();
    let state_dir2 = dir2.path().join("state");
    std::fs::create_dir_all(&state_dir2).unwrap();
    std::fs::set_permissions(&state_dir2, std::fs::Permissions::from_mode(0o700)).unwrap();
    let client2 = DaemonClient::open_for_state_dir(&state_dir2).unwrap();
    client2.install_helper(Path::new(DAEMON_BIN)).unwrap();
    let lock2 = client2.socket_path().parent().unwrap().join("daemon.lock");
    let decoy = dir2.path().join("decoy.txt");
    std::fs::write(&decoy, b"untouched").unwrap();
    std::os::unix::fs::symlink(&decoy, &lock2).unwrap();
    assert!(
        client2.ping().await.is_err(),
        "symlink at daemon.lock must be rejected fail-closed"
    );
    assert_eq!(std::fs::read(&decoy).unwrap(), b"untouched");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn namespace_command_capacity_waits_for_actual_owner_instead_of_rejecting() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    make_private_dir(&state_dir);
    let client = DaemonClient::open_for_state_dir(&state_dir).unwrap();
    client.install_helper(Path::new(DAEMON_BIN)).unwrap();
    let probe_scratch = state_dir.join("loader/scratch");
    make_private_dir(&probe_scratch);
    let probe = match client.probe_sync(
        &probe_scratch,
        &std::fs::canonicalize(&state_dir).unwrap(),
        None,
    ) {
        Ok(report) => report,
        Err(err) if err.to_string().contains("isolation_unavailable") => return,
        Err(err) => panic!("daemon probe failed: {err}"),
    };
    assert_eq!(probe["enforced"], true, "{probe}");
    let manager = ProcessTreeManager::from_daemon(client.clone(), None);
    let launch = |name: &str| {
        let (sandbox, _) = prepare_sandbox_spec(&state_dir, name);
        let manager = manager.clone();
        let invocation = Invocation {
            program: "/usr/bin/python3".into(),
            arguments: vec![
                "-I".into(),
                "-c".into(),
                "import json,time; a=time.monotonic_ns(); time.sleep(4); print(json.dumps([a,time.monotonic_ns()]),flush=True)".into(),
            ],
            environment: BTreeMap::new(),
            cwd: "/nofy/scratch".into(),
            input: vec![],
            timeout: Duration::from_secs(20),
            output_limit: 4096,
        };
        tokio::spawn(async move {
            manager
                .supervise_namespace(
                    invocation,
                    sandbox,
                    NamespaceLimits::default(),
                    CancellationToken::new(),
                    (),
                )
                .await
        })
    };
    let first = launch("queue-first");
    let second = launch("queue-second");
    tokio::time::timeout(Duration::from_secs(5), async {
        while manager.active() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let mut third = launch("queue-third");
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut third)
            .await
            .is_err(),
        "third command must await a physical owner slot, not return a busy error"
    );
    assert_eq!(manager.active(), 2);
    let decode = |out: nofy_sandbox::ExecOutput| {
        assert_eq!(out.exit_code, Some(0), "{out:?}");
        let interval: (u64, u64) = serde_json::from_slice(&out.stdout).unwrap();
        assert!(interval.1 - interval.0 >= 4_000_000_000, "{interval:?}");
        interval
    };
    let (a, b, c) = tokio::join!(first, second, third);
    let a = decode(a.unwrap().unwrap());
    let b = decode(b.unwrap().unwrap());
    let c = decode(c.unwrap().unwrap());
    assert!(c.0 >= a.1.min(b.1), "{a:?} {b:?} {c:?}");
    assert!(
        a.0.max(b.0) < a.1.min(b.1),
        "first two commands did not overlap: {a:?} {b:?}"
    );
    manager.drain().await.unwrap();
    assert_eq!(manager.active(), 0);
    client.shutdown_daemon(true).await.unwrap();
}
