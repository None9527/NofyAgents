use super::{
    session::{
        LiveSession, SessionCmd, SessionData, find_session, handle_session_list,
        handle_session_remove, handle_session_write,
    },
    *,
};
use crate::types::RingBuffer;
use tokio::sync::{Notify, mpsc};

#[cfg(target_os = "linux")]
#[test]
fn worker_executable_keeps_the_running_inode_after_unlink() {
    use std::{fs, os::unix::fs::MetadataExt};

    const WITNESS: &str = "NOFY_TEST_WORKER_INODE_WITNESS";
    if let Some(witness) = std::env::var_os(WITNESS) {
        let (worker, _keep_alive) = pin_own_executable().unwrap();
        let meta = fs::metadata(worker).unwrap();
        fs::write(witness, format!("{}:{}", meta.dev(), meta.ino())).unwrap();
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let installed = dir.path().join("daemon");
    fs::copy(std::env::current_exe().unwrap(), &installed).unwrap();
    let image = fs::File::open(&installed).unwrap();
    let pinned = nofy_fs::path::pinned_executable_path(&image).unwrap();
    let original = image.metadata().unwrap();
    fs::remove_file(installed).unwrap();

    let witness = dir.path().join("worker-inode");
    let result = std::process::Command::new(pinned)
        .args([
            "--exact",
            "daemon::tests::worker_executable_keeps_the_running_inode_after_unlink",
            "--nocapture",
        ])
        .env(WITNESS, &witness)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        fs::read_to_string(witness).unwrap(),
        format!("{}:{}", original.dev(), original.ino())
    );
}

#[test]
fn resolve_lease_ttl_rejects_zero_and_out_of_range() {
    assert!(resolve_lease_ttl(0).is_err());
    assert!(resolve_lease_ttl(999).is_err());
    assert!(resolve_lease_ttl(120_001).is_err());
    assert_eq!(
        resolve_lease_ttl(1_000).unwrap(),
        Duration::from_millis(1_000)
    );
    assert_eq!(
        resolve_lease_ttl(60_000).unwrap(),
        Duration::from_millis(60_000)
    );
    assert_eq!(
        resolve_lease_ttl(120_000).unwrap(),
        Duration::from_millis(120_000)
    );
}

#[cfg(unix)]
#[test]
fn bind_daemon_socket_rejects_symlinks_and_non_socket_files() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let sock_dir = dir.path().join("sock");
    std::fs::create_dir(&sock_dir).unwrap();
    std::fs::set_permissions(&sock_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    // 1. Dangling symlink at socket path must fail closed.
    let dangling = sock_dir.join("dangling.sock");
    std::os::unix::fs::symlink(dir.path().join("nonexistent"), &dangling).unwrap();
    let err = bind_daemon_socket(&dangling).unwrap_err();
    assert!(
        err.to_string().contains("symlink"),
        "expected symlink refusal, got: {err}"
    );

    // 2. Symlink to a real file must fail closed without touching target.
    let target = dir.path().join("protected.txt");
    std::fs::write(&target, b"keep-me").unwrap();
    let sym_file = sock_dir.join("sym.sock");
    std::os::unix::fs::symlink(&target, &sym_file).unwrap();
    let err = bind_daemon_socket(&sym_file).unwrap_err();
    assert!(
        err.to_string().contains("symlink"),
        "expected symlink refusal, got: {err}"
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"keep-me");

    // 3. Regular file at socket path must fail closed without clobbering it.
    let regular = sock_dir.join("regular.sock");
    std::fs::write(&regular, b"do-not-delete").unwrap();
    let err = bind_daemon_socket(&regular).unwrap_err();
    assert!(
        err.to_string().contains("non-socket"),
        "expected non-socket refusal, got: {err}"
    );
    assert_eq!(std::fs::read(&regular).unwrap(), b"do-not-delete");

    // 4. Clean bind succeeds with 0600 permissions, and second bind sees verified live listener.
    let fresh = sock_dir.join("fresh.sock");
    let BoundDaemonSocket {
        listener,
        path: bound_path,
        ..
    } = bind_daemon_socket(&fresh)
        .unwrap()
        .expect("fresh socket bound");
    let meta = std::fs::symlink_metadata(&bound_path).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    assert!(bind_daemon_socket(&fresh).unwrap().is_none());
    drop(listener);
}

#[cfg(unix)]
#[test]
fn idle_stop_fences_accepted_but_unpolled_connections() {
    let state = Arc::new(DaemonState {
        own_exe: PathBuf::from("/bin/true"),
        _own_exe_file: None,
        #[cfg(target_os = "linux")]
        cgroup_store: None,
        sessions: Mutex::new(BTreeMap::new()),
        session_slots: Arc::new(Semaphore::new(MAX_SESSIONS)),
        active_one_shots: AtomicUsize::new(0),
        active_conns: AtomicUsize::new(0),
        admission: Mutex::new(()),
        last_activity_ms: AtomicU64::new(now_ms()),
        stop: CancellationToken::new(),
        tasks: TaskTracker::new(),
    });
    assert!(state.admit_connection().unwrap());
    let own = ConnGuard(state.clone());
    assert!(state.admit_connection().unwrap());
    let other = ConnGuard(state.clone());
    assert!(!state.try_stop_idle(1, None).unwrap());
    assert!(!state.stop.is_cancelled());
    drop(other);
    assert!(state.try_stop_idle(1, None).unwrap());
    assert!(!state.admit_connection().unwrap());
    drop(own);
    assert_eq!(state.active_conns.load(Ordering::Acquire), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn idle_stop_preserves_unresolved_process_journal() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("journal");
    let _private = nofy_fs::private::ensure_private_dir(&journal).unwrap();
    let root = journal.canonicalize().unwrap();
    let store = crate::cgroup::linux::CgroupStore::open(&root).unwrap();
    // A private test fixture representing an unresolved entry. No real
    // cgroup or process is created; idle observation must not recover it.
    let unresolved = root.join("job-test-pending");
    std::fs::create_dir(&unresolved).unwrap();
    let state = DaemonState {
        own_exe: PathBuf::from("/bin/true"),
        _own_exe_file: None,
        cgroup_store: Some(store),
        sessions: Mutex::new(BTreeMap::new()),
        session_slots: Arc::new(Semaphore::new(MAX_SESSIONS)),
        active_one_shots: AtomicUsize::new(0),
        active_conns: AtomicUsize::new(0),
        admission: Mutex::new(()),
        last_activity_ms: AtomicU64::new(now_ms()),
        stop: CancellationToken::new(),
        tasks: TaskTracker::new(),
    };
    assert!(!state.try_stop_idle(0, None).unwrap());
    assert!(!state.stop.is_cancelled());
    assert!(unresolved.is_dir());
}

#[tokio::test]
async fn pending_or_failed_input_duplicate_is_not_a_successful_ack() {
    let state = Arc::new(DaemonState {
        own_exe: PathBuf::from("/bin/true"),
        _own_exe_file: None,
        #[cfg(target_os = "linux")]
        cgroup_store: None,
        sessions: Mutex::new(BTreeMap::new()),
        session_slots: Arc::new(Semaphore::new(MAX_SESSIONS)),
        active_one_shots: AtomicUsize::new(0),
        active_conns: AtomicUsize::new(0),
        #[cfg(unix)]
        admission: Mutex::new(()),
        last_activity_ms: AtomicU64::new(now_ms()),
        stop: CancellationToken::new(),
        tasks: TaskTracker::new(),
    });
    let (cmd_tx, mut cmd_rx) = mpsc::channel(1);
    let live = Arc::new(LiveSession {
        survive_host_restart: true,
        state: Mutex::new(SessionData {
            session_id: "pending".into(),
            launch_digest: "d".into(),
            terminal: false,
            survive_host_restart: true,
            revision: 0,
            state: "running".into(),
            exit_code: None,
            error: None,
            stdout: RingBuffer::default(),
            stderr: RingBuffer::default(),
            last_input_seq: 0,
            input_receipts: BTreeMap::new(),
            finished_at_ms: None,
        }),
        commands: cmd_tx,
        input_order: tokio::sync::Mutex::new(()),
        changed: Arc::new(Notify::new()),
        stop: CancellationToken::new(),
    });
    state
        .sessions
        .lock()
        .unwrap()
        .insert("pending".into(), live);
    let owner = state.clone();
    let task = tokio::spawn(async move {
        handle_session_write(&owner, "pending", 1, b"data".to_vec(), false).await
    });
    let command = cmd_rx.recv().await.unwrap();
    let SessionCmd::Write { reply, .. } = command else {
        panic!("expected write")
    };
    // The real writer has not processed the input yet. Do not manufacture a
    // successful ACK from its sequence reservation.
    let pending = handle_session_write(&state, "pending", 1, b"data".to_vec(), false).await;
    assert!(
        pending.is_err(),
        "pending input was falsely acknowledged: {pending:?}"
    );
    reply
        .send(Err(SandboxError::Unavailable(
            "injected input delivery failure".into(),
        )))
        .unwrap();
    assert!(task.await.unwrap().is_err());
    let failed = handle_session_write(&state, "pending", 1, b"data".to_vec(), false).await;
    assert!(
        failed.is_err(),
        "failed input was falsely acknowledged: {failed:?}"
    );
    assert!(cmd_rx.try_recv().is_err(), "duplicate was sent twice");
}

#[test]
fn poisoned_session_mutexes_return_unavailable_errors() {
    let state = Arc::new(DaemonState {
        own_exe: PathBuf::from("/bin/true"),
        _own_exe_file: None,
        #[cfg(target_os = "linux")]
        cgroup_store: None,
        sessions: Mutex::new(BTreeMap::new()),
        session_slots: Arc::new(Semaphore::new(MAX_SESSIONS)),
        active_one_shots: AtomicUsize::new(0),
        active_conns: AtomicUsize::new(0),
        #[cfg(unix)]
        admission: Mutex::new(()),
        last_activity_ms: AtomicU64::new(now_ms()),
        stop: CancellationToken::new(),
        tasks: TaskTracker::new(),
    });

    let (cmd_tx, _cmd_rx) = mpsc::channel(1);
    let live = Arc::new(LiveSession {
        survive_host_restart: false,
        state: Mutex::new(SessionData {
            session_id: "s1".into(),
            launch_digest: "d1".into(),
            terminal: false,
            survive_host_restart: false,
            revision: 0,
            state: "running".into(),
            exit_code: None,
            error: None,
            stdout: RingBuffer::default(),
            stderr: RingBuffer::default(),
            last_input_seq: 0,
            input_receipts: BTreeMap::new(),
            finished_at_ms: None,
        }),
        commands: cmd_tx,
        input_order: tokio::sync::Mutex::new(()),
        changed: Arc::new(Notify::new()),
        stop: CancellationToken::new(),
    });
    state
        .sessions
        .lock()
        .unwrap()
        .insert("s1".into(), live.clone());

    let live_poison = live.clone();
    let _ = std::thread::spawn(move || {
        let _guard = live_poison.state.lock().unwrap();
        panic!("intentional session state poison");
    })
    .join();

    assert!(matches!(
        state.has_non_terminal_sessions(),
        Err(SandboxError::Unavailable(_))
    ));
    assert!(matches!(
        state.prune_terminal_sessions(),
        Err(SandboxError::Unavailable(_))
    ));
    assert!(matches!(
        handle_session_list(&state),
        Err(SandboxError::Unavailable(_))
    ));
    assert!(matches!(
        handle_session_remove(&state, "s1"),
        Err(SandboxError::Unavailable(_))
    ));

    let state_poison = state.clone();
    let _ = std::thread::spawn(move || {
        let _guard = state_poison.sessions.lock().unwrap();
        panic!("intentional registry poison");
    })
    .join();

    assert!(matches!(
        state.cancel_all_sessions(true),
        Err(SandboxError::Unavailable(_))
    ));
    assert!(matches!(
        find_session(&state, "s1"),
        Err(SandboxError::Unavailable(_))
    ));
}
