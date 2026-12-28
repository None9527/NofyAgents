//! Isolated workspace fixture materializer, `readonly_paths` SHA-256 anti-tamper guard,
//! and single-protocol `SandboxVerifier` backed strictly by `nofy-sandbox` (`DaemonClient`).

mod durable_workspace;
pub(crate) mod retained_verifier;
pub(crate) mod timeout_files;

use crate::{
    diagnosis::{VerifierOutcome, truncate_utf8_tail},
    error::{EvalError, Result},
    spec::{
        MAX_ARCHIVE_ENTRIES, MAX_DECOMPRESSED_ARCHIVE_BYTES, MAX_FIXTURE_FILES,
        MAX_FIXTURE_TOTAL_BYTES, MAX_VERIFIER_ENV_BYTES, STDERR_TAIL_MAX_BYTES,
        SandboxVerifierSpec, WorkspaceFixture, is_forbidden_verifier_env_key,
        validate_relative_path,
    },
};
use base64::Engine;
use nofy_agent_host::extension::KernelContext;
use nofy_sandbox::{
    DirectoryAccess, DirectoryGrant, FilesystemMode, Invocation, LocalMount, NamespaceLimits,
    ProcessSandboxConfig, RuntimeSpec, SandboxBackend, SandboxProcesses, SandboxSpec,
    SingleProcessProfile,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::OpenOptions,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

const MISSING_SENTINEL: &str = "missing:v1";
const MAX_VERIFIER_STDOUT_BYTES: usize = 256 * 1024;
const MAX_VERIFIER_STDERR_BYTES: usize = 64 * 1024;
const MAX_READONLY_DEPTH: usize = 64;
const MAX_READONLY_ENTRIES: usize = 4096;
const MAX_READONLY_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const HASH_CHUNK_BYTES: usize = 64 * 1024;

/// Result of re-hashing every declared `readonly_paths` entry after agent execution.
///
/// Full byte-level SHA-256 verification is NEVER weakened: `pycache_only` is a
/// strictly diagnostic flag set only when `tampered_paths` is non-empty and the
/// sole difference across every tampered entry consists of `__pycache__`
/// directories and/or `.pyc` bytecode files (with zero symlinks or source edits).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadonlyIntegrityReport {
    pub tampered_paths: Vec<String>,
    pub pycache_only: bool,
}

/// Build the canonical `VerifierOutcome` for a `readonly_paths` tamper rejection.
pub fn build_tamper_verifier_outcome(report: ReadonlyIntegrityReport) -> VerifierOutcome {
    let message = if report.pycache_only {
        format!(
            "verifier_tamper_rejected: readonly_paths modified: {} (only __pycache__/.pyc files changed; set PYTHONDONTWRITEBYTECODE=1 or run python3 -B)",
            report.tampered_paths.join(", ")
        )
    } else {
        format!(
            "verifier_tamper_rejected: readonly_paths modified: {}",
            report.tampered_paths.join(", ")
        )
    };
    VerifierOutcome {
        passed: false,
        tampered_paths: report.tampered_paths,
        pycache_only_tamper: report.pycache_only,
        stderr_tail: truncate_utf8_tail(&message, STDERR_TAIL_MAX_BYTES),
        ..VerifierOutcome::default()
    }
}

/// Materialized temporary or retained case workspace paired with pre-execution
/// SHA-256 digests of every declared `readonly_paths` entry.
pub struct PreparedWorkspace {
    _temp: Option<TempDir>,
    durable_identity: Option<String>,
    root: PathBuf,
    readonly_digests: BTreeMap<String, String>,
    readonly_non_pycache_digests: BTreeMap<String, String>,
}

impl PreparedWorkspace {
    pub fn materialize(fixture: &WorkspaceFixture) -> Result<Self> {
        fixture.validate()?;
        let temp = tempfile::tempdir()
            .map_err(|e| EvalError::Unavailable(format!("create case workspace tempdir: {e}")))?;
        let root = std::fs::canonicalize(temp.path())
            .map_err(|e| EvalError::Unavailable(format!("canonicalize case workspace: {e}")))?;

        Self::materialize_at(fixture, root, Some(temp))
    }

    fn materialize_at(
        fixture: &WorkspaceFixture,
        root: PathBuf,
        temp: Option<TempDir>,
    ) -> Result<Self> {
        let mut total_files = 0usize;
        let mut total_bytes = 0usize;

        if let Some(archive_b64) = &fixture.archive_tar_gz_base64 {
            unpack_tar_gz_archive(Some(&root), archive_b64, &mut total_files, &mut total_bytes)?;
        }

        for (rel_path, content) in &fixture.files {
            validate_relative_path(rel_path)?;
            total_files = total_files.saturating_add(1);
            total_bytes = total_bytes.saturating_add(content.len());
            if total_files > MAX_FIXTURE_FILES || total_bytes > MAX_FIXTURE_TOTAL_BYTES {
                return Err(EvalError::Invalid(
                    "materialized workspace exceeds file or byte limits".into(),
                ));
            }
            write_workspace_file(&root, rel_path, content.as_bytes())?;
        }

        let mut readonly_digests = BTreeMap::new();
        let mut readonly_non_pycache_digests = BTreeMap::new();
        for rel in &fixture.readonly_paths {
            let digest = hash_readonly_entry(&root, rel)?;
            let non_pycache_digest = hash_readonly_entry_excluding_pycache(&root, rel)?;
            readonly_digests.insert(rel.clone(), digest);
            readonly_non_pycache_digests.insert(rel.clone(), non_pycache_digest);
        }

        Ok(Self {
            _temp: temp,
            durable_identity: None,
            root,
            readonly_digests,
            readonly_non_pycache_digests,
        })
    }

    /// Identity of the immutable original fixture and retained directory receipt.
    pub fn durable_identity(&self) -> Option<&str> {
        self.durable_identity.as_deref()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// After the candidate drains, bind a verifier result to the complete
    /// bounded source tree, including candidate-modified files.
    pub(crate) async fn snapshot_digest(&self) -> Result<String> {
        let root = self.root.clone();
        tokio::task::spawn_blocking(move || {
            let mut entries = BTreeMap::new();
            if std::fs::canonicalize(&root).map_err(|e| EvalError::VerifierTamper(e.to_string()))?
                != root
            {
                return Err(EvalError::VerifierTamper(
                    "retained workspace redirected".into(),
                ));
            }
            collect_dir_entries(&root, &root, "", 0, &mut entries)?;
            let mut hasher = Sha256::new();
            hasher.update(b"nofy-retained-workspace-result/v1");
            let mut bytes = 0u64;
            for (rel, item) in entries {
                match item {
                    DirItem::Dir => {
                        hasher.update(b"D\0");
                        hasher.update(rel.as_bytes());
                        hasher.update(b"\0");
                    }
                    DirItem::File(path) => hash_single_file(&mut hasher, &rel, &path, &mut bytes)?,
                }
                let meta = std::fs::symlink_metadata(root.join(&rel))
                    .map_err(|e| EvalError::VerifierTamper(e.to_string()))?;
                hasher.update(nofy_fs::private::permission_fingerprint(&meta).to_le_bytes());
            }
            Ok(format!("{:x}", hasher.finalize()))
        })
        .await
        .map_err(|e| EvalError::Unavailable(format!("retained workspace snapshot: {e}")))?
    }

    /// Re-hash every declared `readonly_paths` entry after the Agent finishes.
    /// Returns the list of tampered/missing/unexpectedly-created paths (empty iff intact).
    pub fn verify_readonly_integrity(&self) -> Result<Vec<String>> {
        Ok(self.check_readonly_integrity()?.tampered_paths)
    }

    /// Full byte-level `readonly_paths` verification plus strictly diagnostic
    /// `__pycache__`/`.pyc`-only classification (never skips or downgrades tamper checks).
    pub fn check_readonly_integrity(&self) -> Result<ReadonlyIntegrityReport> {
        check_readonly_integrity_at(
            &self.root,
            &self.readonly_digests,
            &self.readonly_non_pycache_digests,
        )
    }

    /// Offload readonly integrity hashing to a blocking thread so async workers
    /// never stall on workspace file I/O.
    pub async fn verify_readonly_integrity_async(&self) -> Result<Vec<String>> {
        Ok(self.check_readonly_integrity_async().await?.tampered_paths)
    }

    /// Async variant of [`Self::check_readonly_integrity`].
    pub async fn check_readonly_integrity_async(&self) -> Result<ReadonlyIntegrityReport> {
        let root = self.root.clone();
        let digests = self.readonly_digests.clone();
        let non_pycache_digests = self.readonly_non_pycache_digests.clone();
        tokio::task::spawn_blocking(move || {
            check_readonly_integrity_at(&root, &digests, &non_pycache_digests)
        })
        .await
        .map_err(|e| EvalError::Unavailable(format!("readonly integrity check task failed: {e}")))?
    }
}

fn check_readonly_integrity_at(
    root: &Path,
    readonly_digests: &BTreeMap<String, String>,
    readonly_non_pycache_digests: &BTreeMap<String, String>,
) -> Result<ReadonlyIntegrityReport> {
    let mut tampered_paths = Vec::new();
    for (rel, expected) in readonly_digests {
        match hash_readonly_entry(root, rel) {
            Ok(actual) if actual == *expected => {}
            Ok(_) | Err(_) => tampered_paths.push(rel.clone()),
        }
    }
    let pycache_only = !tampered_paths.is_empty()
        && tampered_paths.iter().all(|rel| {
            readonly_non_pycache_digests
                .get(rel)
                .is_some_and(|expected_non_pycache| {
                    matches!(
                        hash_readonly_entry_excluding_pycache(root, rel),
                        Ok(actual) if actual == *expected_non_pycache
                    )
                })
        });
    Ok(ReadonlyIntegrityReport {
        tampered_paths,
        pycache_only,
    })
}

/// Validate a base64 `.tar.gz` fixture archive without writing to disk.
/// Catches corrupt base64, decompression bombs, entry-count bombs, tar-slip,
/// symlinks/hardlinks, and non-zero directories eagerly at submission time.
pub fn validate_archive_tar_gz_base64(archive_b64: &str) -> Result<()> {
    let mut total_files = 0usize;
    let mut total_bytes = 0usize;
    unpack_tar_gz_archive(None, archive_b64, &mut total_files, &mut total_bytes)
}

/// Eagerly validate a [`WorkspaceFixture`] (including base64 `.tar.gz` stream
/// and combined file/byte budgets against inline files) without writing to disk.
pub fn validate_workspace_fixture_eager(fixture: &WorkspaceFixture) -> Result<()> {
    fixture.validate()?;
    let mut total_files = 0usize;
    let mut total_bytes = 0usize;
    if let Some(archive_b64) = &fixture.archive_tar_gz_base64 {
        unpack_tar_gz_archive(None, archive_b64, &mut total_files, &mut total_bytes)?;
    }
    for (rel_path, content) in &fixture.files {
        validate_relative_path(rel_path)?;
        total_files = total_files.saturating_add(1);
        total_bytes = total_bytes.saturating_add(content.len());
        if total_files > MAX_FIXTURE_FILES || total_bytes > MAX_FIXTURE_TOTAL_BYTES {
            return Err(EvalError::Invalid(
                "workspace fixture exceeds combined file or byte limits".into(),
            ));
        }
    }
    Ok(())
}

/// Eagerly validate verifier `runtime_paths` (and explicit absolute `program` paths)
/// against public local path rules, `private_root`, and sensitive host directories
/// at HTTP submission time before queuing.
pub fn validate_verifier_paths_eager(
    spec: &SandboxVerifierSpec,
    private_root: &Path,
) -> Result<()> {
    let canonical_private =
        std::fs::canonicalize(private_root).unwrap_or_else(|_| private_root.to_path_buf());
    for raw in &spec.runtime_paths {
        let _ = validate_safe_runtime_path(Path::new(raw), &canonical_private)?;
    }
    let prog_path = Path::new(&spec.program);
    if prog_path.is_absolute() {
        let _ = validate_safe_runtime_path(prog_path, &canonical_private)?;
    }
    Ok(())
}

/// Snapshot of agent execution output supplied to the external sandbox verifier via stdin
/// and read-only file path (`NOFY_EVAL_RESULT_PATH`).
#[derive(Clone, Debug, serde::Serialize)]
pub struct VerifierAgentContext {
    pub case_id: String,
    pub run_id: String,
    pub status: String,
    pub output: String,
    pub structured_output: Option<Value>,
}

/// Run the single-protocol external sandbox verifier against an optional prepared workspace:
/// 1. Check `readonly_paths` integrity first -> any tampering returns `verifier_tamper_rejected`
///    immediately without executing the external verifier.
/// 2. Admit confinement via `nofy-sandbox::admit_sandbox` (fail-closed on non-Linux).
/// 3. Execute strictly via `nofy-sandbox::DaemonClient` with network denied and read-only workspace.
/// 4. Judge pass iff `exit_code == Some(0) && signal.is_none()`; extract JSON object fields
///    (`failed_tests`/`checks`/`score`) when stdout is a valid JSON object, else keep
///    `stderr_tail <= 2 KiB` (redacted).
pub async fn run_sandbox_verifier(
    ctx: &KernelContext,
    eval_scratch_dir: &Path,
    spec: &SandboxVerifierSpec,
    workspace: Option<&PreparedWorkspace>,
    agent_ctx: &VerifierAgentContext,
    cancel: CancellationToken,
) -> Result<VerifierOutcome> {
    spec.validate()?;

    if let Some(ws) = workspace {
        let report = ws.check_readonly_integrity_async().await?;
        if !report.tampered_paths.is_empty() {
            return Ok(build_tamper_verifier_outcome(report));
        }
    }

    let cpu_seconds = spec.timeout_ms.div_ceil(1000).clamp(1, 600);
    let sandbox_cfg = ProcessSandboxConfig {
        backend: SandboxBackend::Auto,
        processes: spec.processes,
        cgroup_root: None,
        limits: None,
        cpu_seconds,
        address_space_bytes: 2 * 1024 * 1024 * 1024,
        network_proxy: None,
        filesystem_mode: FilesystemMode::ReadOnly,
        writable_directories: BTreeSet::new(),
    };

    if !nofy_sandbox::platform_supported() {
        return Ok(VerifierOutcome {
            passed: false,
            isolation_unavailable: true,
            stderr_tail: "isolation_unavailable: sandbox verifier requires Linux isolation".into(),
            ..VerifierOutcome::default()
        });
    }
    if let Err(refusal) = nofy_sandbox::admit_sandbox(&sandbox_cfg) {
        return Ok(VerifierOutcome {
            passed: false,
            isolation_unavailable: true,
            stderr_tail: truncate_utf8_tail(
                &format!("isolation_unavailable: {refusal}"),
                STDERR_TAIL_MAX_BYTES,
            ),
            ..VerifierOutcome::default()
        });
    }

    let state_dir = ctx.state_dir().to_path_buf();
    let program = resolve_program_path(&spec.program, &state_dir)?;
    let stdin_payload = serde_json::to_vec(&json!({
        "case_id": agent_ctx.case_id,
        "run_id": agent_ctx.run_id,
        "status": agent_ctx.status,
        "output": agent_ctx.output,
        "structured_output": agent_ctx.structured_output,
    }))
    .map_err(|e| EvalError::Unavailable(format!("encode verifier stdin: {e}")))?;

    let scratch_parent = eval_scratch_dir.to_path_buf();
    let timeout = Duration::from_millis(spec.timeout_ms);

    let (exec, env_for_redact) = match spec.processes {
        SandboxProcesses::Single => {
            execute_single_process(
                ctx,
                &state_dir,
                &scratch_parent,
                spec,
                &program,
                workspace,
                agent_ctx,
                stdin_payload,
                cpu_seconds,
                timeout,
                cancel,
            )
            .await?
        }
        SandboxProcesses::Tree => {
            execute_namespace_tree(
                ctx,
                &state_dir,
                spec,
                &program,
                workspace,
                agent_ctx,
                stdin_payload,
                cpu_seconds,
                timeout,
                cancel,
            )
            .await?
        }
    };

    Ok(parse_exec_output(&exec, &env_for_redact))
}

async fn execute_single_process(
    ctx: &KernelContext,
    state_dir: &Path,
    scratch_parent: &Path,
    spec: &SandboxVerifierSpec,
    program: &Path,
    workspace: Option<&PreparedWorkspace>,
    agent_ctx: &VerifierAgentContext,
    stdin_payload: Vec<u8>,
    cpu_seconds: u64,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<(nofy_sandbox::ExecOutput, BTreeMap<String, String>)> {
    let scratch_dir = tempfile::tempdir_in(scratch_parent)
        .map_err(|e| EvalError::Unavailable(format!("create verifier scratch: {e}")))?;
    let scratch_canonical = std::fs::canonicalize(scratch_dir.path())
        .map_err(|e| EvalError::Unavailable(format!("canonicalize verifier scratch: {e}")))?;
    let result_file = scratch_canonical.join("agent_result.json");
    std::fs::write(&result_file, &stdin_payload)
        .map_err(|e| EvalError::Unavailable(format!("write verifier result snapshot: {e}")))?;

    let (runtime_roots, local_paths, mut read_only) =
        collect_host_runtime_paths(program, &spec.runtime_paths, state_dir)?;
    let cwd = if let Some(ws) = workspace {
        read_only.push(ws.root().to_path_buf());
        ws.root().to_path_buf()
    } else {
        scratch_canonical.clone()
    };

    let mut env = build_verifier_env(spec, agent_ctx)?;
    if let Some(ws) = workspace
        && let Some(ws_str) = ws.root().to_str()
    {
        env.insert("NOFY_EVAL_WORKSPACE".into(), ws_str.to_owned());
    }
    if let Some(res_str) = result_file.to_str() {
        env.insert("NOFY_EVAL_RESULT_PATH".into(), res_str.to_owned());
    }

    let profile = SingleProcessProfile {
        scratch: scratch_canonical,
        scratch_files: Vec::new(),
        read_only,
        runtime_roots,
        local_paths,
        directories: Vec::new(),
        private_root: state_dir.to_path_buf(),
        parent_pid: 1,
        cpu_seconds,
        environment: env.clone(),
        cache_lease: None,
    };

    let exec = ctx
        .loader()
        .daemon
        .run_single_process(
            profile,
            program.to_path_buf(),
            spec.args.clone(),
            cwd,
            stdin_payload,
            timeout,
            MAX_VERIFIER_STDOUT_BYTES,
            MAX_VERIFIER_STDERR_BYTES,
            cancel,
        )
        .await
        .map_err(map_sandbox_error)?;

    drop(scratch_dir);
    Ok((exec, env))
}

async fn execute_namespace_tree(
    ctx: &KernelContext,
    state_dir: &Path,
    spec: &SandboxVerifierSpec,
    program: &Path,
    workspace: Option<&PreparedWorkspace>,
    agent_ctx: &VerifierAgentContext,
    stdin_payload: Vec<u8>,
    cpu_seconds: u64,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<(nofy_sandbox::ExecOutput, BTreeMap<String, String>)> {
    let loader_scratch = state_dir.join("loader").join("scratch");
    let scratch_hold = tempfile::tempdir_in(&loader_scratch)
        .map_err(|e| EvalError::Unavailable(format!("create verifier namespace root: {e}")))?;
    let root = scratch_hold.path().join("root");
    std::fs::create_dir(&root)
        .map_err(|e| EvalError::Unavailable(format!("create verifier root dir: {e}")))?;
    let root = std::fs::canonicalize(&root)
        .map_err(|e| EvalError::Unavailable(format!("canonicalize verifier root: {e}")))?;

    let artifact_trees_dir = state_dir.join("loader").join("artifacts").join("trees");
    std::fs::create_dir_all(&artifact_trees_dir)
        .map_err(|e| EvalError::Unavailable(format!("ensure verifier artifact dir: {e}")))?;
    let artifact_hold = tempfile::tempdir_in(&artifact_trees_dir)
        .map_err(|e| EvalError::Unavailable(format!("create verifier artifact dir: {e}")))?;
    let artifact_path = std::fs::canonicalize(artifact_hold.path())
        .map_err(|e| EvalError::Unavailable(format!("canonicalize verifier artifact dir: {e}")))?;
    std::fs::write(
        artifact_path.join("verifier.marker"),
        "nofy.eval.verifier/v1",
    )
    .map_err(|e| EvalError::Unavailable(format!("write verifier marker: {e}")))?;

    let (runtime_roots, extra_local, _) =
        collect_host_runtime_paths(program, &spec.runtime_paths, state_dir)?;
    let mut combined_paths = runtime_roots;
    combined_paths.extend(extra_local.into_iter().map(|m| m.path));
    let combined_paths =
        nofy_sandbox::fs_util::preserve_standard_runtime_aliases(combined_paths, state_dir);
    let local_mounts = deduplicate_non_overlapping_mounts(combined_paths);
    if local_mounts.is_empty() {
        return Err(EvalError::Invalid(
            "verifier requires at least one readable runtime mount".into(),
        ));
    }
    nofy_sandbox::validate_local_mounts(&local_mounts, state_dir)
        .map_err(|e| EvalError::Invalid(e.to_string()))?;

    let mut directories = Vec::new();
    let guest_root = PathBuf::from(std::path::MAIN_SEPARATOR_STR).join("nofy");
    let guest_workspace = Path::new(nofy_sandbox::GUEST_DIRECTORIES_ROOT).join("WORKSPACE");
    let guest_scratch = guest_root.join("scratch");
    if let Some(ws) = workspace {
        directories.push((
            "WORKSPACE".to_owned(),
            DirectoryGrant {
                path: ws.root().to_path_buf(),
                access: DirectoryAccess::ReadOnly,
            },
        ));
    }

    let mut env = build_verifier_env(spec, agent_ctx)?;
    if workspace.is_some()
        && let Some(ws_str) = guest_workspace.to_str()
    {
        env.insert("NOFY_EVAL_WORKSPACE".into(), ws_str.to_owned());
    }

    let sandbox = SandboxSpec {
        root,
        runtime: RuntimeSpec::Local {
            paths: local_mounts,
        },
        artifact: artifact_path,
        private_root: state_dir.to_path_buf(),
        directories,
    };
    let limits = NamespaceLimits {
        cpu_seconds,
        address_space_bytes: 2 * 1024 * 1024 * 1024,
        network_proxy: None,
        filesystem_mode: FilesystemMode::ReadOnly,
        writable_directories: BTreeSet::new(),
    };
    let cwd = if workspace.is_some() {
        guest_workspace
    } else {
        guest_scratch
    };
    let invocation = Invocation {
        program: program.to_path_buf(),
        arguments: spec.args.clone(),
        environment: env.clone(),
        cwd,
        input: stdin_payload,
        timeout,
        output_limit: MAX_VERIFIER_STDOUT_BYTES,
    };

    let exec = ctx
        .loader()
        .daemon
        .run_namespace_one_shot(invocation, sandbox, limits, cancel)
        .await
        .map_err(map_sandbox_error)?;

    drop(artifact_hold);
    drop(scratch_hold);
    Ok((exec, env))
}

fn map_sandbox_error(err: nofy_sandbox::SandboxError) -> EvalError {
    let text = err.to_string();
    if text.contains("isolation_unavailable") {
        EvalError::IsolationUnavailable(text)
    } else {
        EvalError::Unavailable(text)
    }
}

fn build_verifier_env(
    spec: &SandboxVerifierSpec,
    agent_ctx: &VerifierAgentContext,
) -> Result<BTreeMap<String, String>> {
    let mut env = BTreeMap::new();
    let mut user_bytes = 0usize;
    for (k, v) in &spec.env {
        if is_forbidden_verifier_env_key(k) || k.starts_with(nofy_sandbox::DIRECTORY_ENV_PREFIX) {
            return Err(EvalError::Invalid(format!(
                "verifier env key `{k}` is forbidden"
            )));
        }
        user_bytes = user_bytes.saturating_add(k.len()).saturating_add(v.len());
        if user_bytes > MAX_VERIFIER_ENV_BYTES {
            return Err(EvalError::Invalid(
                "verifier env exceeds 16 KiB total byte limit".into(),
            ));
        }
        env.insert(k.clone(), v.clone());
    }
    if let Ok(host_path) = std::env::var("PATH")
        && !host_path.is_empty()
    {
        env.insert("PATH".into(), host_path);
    }
    env.insert("NOFY_EVAL_CASE_ID".into(), agent_ctx.case_id.clone());
    env.insert("NOFY_EVAL_RUN_ID".into(), agent_ctx.run_id.clone());
    Ok(env)
}

/// Strictly validate any host path exposed to the verifier (executable or user `runtime_paths`):
/// - Passes `nofy_sandbox::validate_public_local_path` before and after canonicalization
/// - Passes `nofy_sandbox::fs_util::check_protected_runtime_history`
/// - Rejects filesystem root and sensitive host directories (`etc`, `home`, `root`, `var`,
///   `proc`, `sys`, `dev`, `run`, `tmp`, `boot`, `mnt`, `media`, `srv`).
pub fn validate_safe_runtime_path(path: &Path, private_root: &Path) -> Result<PathBuf> {
    nofy_sandbox::validate_public_local_path(path, private_root)
        .map_err(|e| EvalError::Invalid(format!("unsafe verifier host path: {e}")))?;
    let canon = std::fs::canonicalize(path).map_err(|e| {
        EvalError::Invalid(format!(
            "verifier host path `{}` unavailable: {e}",
            path.display()
        ))
    })?;
    nofy_sandbox::validate_public_local_path(&canon, private_root)
        .map_err(|e| EvalError::Invalid(format!("unsafe canonical verifier host path: {e}")))?;
    nofy_sandbox::fs_util::check_protected_runtime_history(private_root, &canon)
        .map_err(|e| EvalError::Invalid(format!("protected runtime history path: {e}")))?;

    let fs_root = canon
        .ancestors()
        .last()
        .ok_or_else(|| EvalError::Invalid("verifier host path has no filesystem root".into()))?;
    if canon == fs_root {
        return Err(EvalError::Invalid(
            "verifier host path cannot be filesystem root".into(),
        ));
    }
    // Check both spellings. On macOS, for example, /etc resolves to
    // /private/etc, so checking only the resolved request against /etc misses it.
    let intersects = |candidate: &Path, denied: &Path| {
        nofy_fs::path::starts_with(candidate, denied)
            || nofy_fs::path::starts_with(denied, candidate)
    };
    for sensitive in [
        "etc", "home", "root", "var", "proc", "sys", "dev", "run", "tmp", "boot", "mnt", "media",
        "srv",
    ] {
        let denied = fs_root.join(sensitive);
        if intersects(path, &denied)
            || intersects(&canon, &denied)
            || std::fs::canonicalize(&denied)
                .is_ok_and(|resolved_denied| intersects(&canon, &resolved_denied))
        {
            return Err(EvalError::Invalid(format!(
                "verifier host path `{}` targets a sensitive host directory",
                canon.display()
            )));
        }
    }
    Ok(canon)
}

fn resolve_program_path(program: &str, private_root: &Path) -> Result<PathBuf> {
    let candidate = Path::new(program);
    let resolved = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        let path_var = std::env::var_os("PATH").ok_or_else(|| {
            EvalError::Invalid(format!(
                "cannot resolve relative verifier program `{program}` without PATH"
            ))
        })?;
        std::env::split_paths(&path_var)
            .map(|dir| dir.join(program))
            .find(|p| p.is_file())
            .ok_or_else(|| {
                EvalError::Invalid(format!("verifier program not found in PATH: {program}"))
            })?
    };
    let canon = validate_safe_runtime_path(&resolved, private_root)?;
    if !canon.is_file() {
        return Err(EvalError::Invalid(format!(
            "verifier program `{}` must be a regular executable file",
            canon.display()
        )));
    }
    Ok(canon)
}

fn collect_host_runtime_paths(
    program: &Path,
    extra_runtime_paths: &[String],
    private_root: &Path,
) -> Result<(Vec<PathBuf>, Vec<LocalMount>, Vec<PathBuf>)> {
    let mut exec_roots: BTreeSet<PathBuf> = BTreeSet::new();
    let mut read_only: BTreeSet<PathBuf> = BTreeSet::new();

    // Grant exact canonical executable file only (never widen to parent/grandparent).
    exec_roots.insert(program.to_path_buf());

    let fs_root = PathBuf::from(std::path::MAIN_SEPARATOR_STR);
    for seg in ["usr", "lib", "lib64", "bin"] {
        let p = fs_root.join(seg);
        if let Ok(canon) = std::fs::canonicalize(&p)
            && !overlaps_private(&canon, private_root)
        {
            exec_roots.insert(canon);
        }
    }

    let ld_cache = fs_root.join("etc").join("ld.so.cache");
    if let Ok(canon) = std::fs::canonicalize(&ld_cache)
        && canon.is_file()
        && !overlaps_private(&canon, private_root)
    {
        read_only.insert(canon);
    }

    let mut local_paths = Vec::new();
    for raw in extra_runtime_paths {
        let canon = validate_safe_runtime_path(Path::new(raw), private_root)?;
        local_paths.push(LocalMount {
            path: canon,
            execute: true,
        });
    }
    if !local_paths.is_empty() {
        nofy_sandbox::validate_local_mounts(&local_paths, private_root)
            .map_err(|e| EvalError::Invalid(format!("invalid verifier runtime_paths: {e}")))?;
    }

    Ok((
        exec_roots.into_iter().collect(),
        local_paths,
        read_only.into_iter().collect(),
    ))
}

fn deduplicate_non_overlapping_mounts(paths: Vec<PathBuf>) -> Vec<LocalMount> {
    let mut sorted = paths;
    sorted.sort_by_key(|p| p.components().count());
    let mut kept: Vec<PathBuf> = Vec::new();
    for path in sorted {
        if kept
            .iter()
            .any(|existing| nofy_fs::path::starts_with(&path, existing))
        {
            continue;
        }
        kept.push(path);
    }
    kept.into_iter()
        .map(|path| LocalMount {
            path,
            execute: true,
        })
        .collect()
}

fn overlaps_private(path: &Path, private_root: &Path) -> bool {
    nofy_fs::path::starts_with(path, private_root) || nofy_fs::path::starts_with(private_root, path)
}

/// Parse single-protocol verifier output:
/// - `exit_code == Some(0) && signal.is_none()` => passed.
/// - Valid JSON object on stdout => extract `failed_tests`, `checks`, `score`.
/// - Otherwise (or on failure) => redacted bounded `stderr_tail <= 2 KiB`.
pub fn parse_exec_output(
    exec: &nofy_sandbox::ExecOutput,
    env: &BTreeMap<String, String>,
) -> VerifierOutcome {
    let passed = exec.success();
    let mut failed_tests = Vec::new();
    let mut checks = None;
    let mut score = None;
    let mut stdout_is_json_object = false;

    if let Ok(text) = std::str::from_utf8(&exec.stdout) {
        let trimmed = text.trim();
        if !trimmed.is_empty()
            && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed)
        {
            stdout_is_json_object = true;
            if let Some(items) = map.get("failed_tests").and_then(Value::as_array) {
                for item in items.iter().take(64) {
                    if let Some(name) = item.as_str() {
                        failed_tests.push(name.to_owned());
                    }
                }
            }
            if let Some(c) = map.get("checks") {
                checks = Some(c.clone());
            }
            if let Some(s) = map.get("score").and_then(Value::as_f64)
                && s.is_finite()
            {
                score = Some(s);
            }
        }
    }

    let stderr_tail = if stdout_is_json_object && passed {
        String::new()
    } else {
        let redacted = nofy_sandbox::redact_secrets(&exec.stderr, exec.stderr_truncated, env);
        let trimmed = redacted.trim();
        if !trimmed.is_empty() {
            truncate_utf8_tail(trimmed, STDERR_TAIL_MAX_BYTES)
        } else if !passed && !stdout_is_json_object && !exec.stdout.is_empty() {
            let redacted_stdout = nofy_sandbox::redact_secrets(&exec.stdout, false, env);
            truncate_utf8_tail(redacted_stdout.trim(), STDERR_TAIL_MAX_BYTES)
        } else {
            String::new()
        }
    };

    VerifierOutcome {
        passed,
        exit_code: exec.exit_code,
        signal: exec.signal,
        failed_tests,
        checks,
        score,
        stderr_tail,
        tampered_paths: Vec::new(),
        pycache_only_tamper: false,
        isolation_unavailable: false,
    }
}

struct BoundedReader<R> {
    inner: R,
    remaining: u64,
    overflowed: Arc<AtomicBool>,
}

impl<R: Read> Read for BoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let max_read = (buf.len() as u64).min(self.remaining.saturating_add(1)) as usize;
        let slice = buf
            .get_mut(..max_read)
            .ok_or_else(|| std::io::Error::other("bounded reader slice error"))?;
        let n = self.inner.read(slice)?;
        if (n as u64) > self.remaining {
            self.overflowed.store(true, Ordering::Release);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "decompressed tar.gz stream exceeded size limit",
            ));
        }
        self.remaining = self.remaining.saturating_sub(n as u64);
        Ok(n)
    }
}

fn ensure_no_path_conflict(root: &Path, rel_path: &str, expect_dir: bool) -> Result<()> {
    let mut cursor = root.to_path_buf();
    let segments: Vec<&str> = rel_path.split('/').collect();
    for (idx, seg) in segments.iter().enumerate() {
        cursor.push(seg);
        let is_last = idx.saturating_add(1) == segments.len();
        match std::fs::symlink_metadata(&cursor) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(EvalError::Invalid(format!(
                    "cannot inspect workspace path `{rel_path}`: {err}"
                )));
            }
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(EvalError::Invalid(format!(
                        "symlink encountered while writing `{rel_path}`"
                    )));
                }
                if !is_last && !meta.is_dir() {
                    return Err(EvalError::Invalid(format!(
                        "workspace path conflict: ancestor of `{rel_path}` is not a directory"
                    )));
                }
                if is_last && expect_dir && !meta.is_dir() {
                    return Err(EvalError::Invalid(format!(
                        "workspace path conflict: `{rel_path}` already exists as a file"
                    )));
                }
                if is_last && !expect_dir && meta.is_dir() {
                    return Err(EvalError::Invalid(format!(
                        "workspace path conflict: `{rel_path}` already exists as a directory"
                    )));
                }
            }
        }
    }
    Ok(())
}

fn write_workspace_file(root: &Path, rel_path: &str, bytes: &[u8]) -> Result<()> {
    ensure_no_path_conflict(root, rel_path, false)?;
    let target = root.join(rel_path);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| EvalError::Unavailable(format!("create workspace parent dir: {e}")))?;
    }
    std::fs::write(&target, bytes)
        .map_err(|e| EvalError::Unavailable(format!("write workspace file `{rel_path}`: {e}")))?;
    Ok(())
}

fn unpack_tar_gz_archive(
    root: Option<&Path>,
    archive_b64: &str,
    total_files: &mut usize,
    total_bytes: &mut usize,
) -> Result<()> {
    let compressed = base64::engine::general_purpose::STANDARD
        .decode(archive_b64.trim())
        .map_err(|e| EvalError::Invalid(format!("invalid archive_tar_gz_base64: {e}")))?;
    let overflowed = Arc::new(AtomicBool::new(false));
    let decoder = flate2::read::GzDecoder::new(compressed.as_slice());
    let limited_decoder = BoundedReader {
        inner: decoder,
        remaining: MAX_DECOMPRESSED_ARCHIVE_BYTES,
        overflowed: overflowed.clone(),
    };
    let mut archive = tar::Archive::new(limited_decoder);
    let entries = archive
        .entries()
        .map_err(|e| EvalError::Invalid(format!("invalid tar.gz fixture archive: {e}")))?;

    let mut total_entries = 0usize;
    let mut seen_files: BTreeSet<String> = BTreeSet::new();
    let mut seen_dirs: BTreeSet<String> = BTreeSet::new();

    for entry_res in entries {
        if overflowed.load(Ordering::Acquire) {
            return Err(EvalError::Invalid(
                "fixture archive exceeds maximum decompressed stream size".into(),
            ));
        }
        let mut entry =
            entry_res.map_err(|e| EvalError::Invalid(format!("corrupt tar.gz entry: {e}")))?;
        total_entries = total_entries.saturating_add(1);
        if total_entries > MAX_ARCHIVE_ENTRIES {
            return Err(EvalError::Invalid(
                "fixture archive exceeds maximum entry count".into(),
            ));
        }

        let entry_type = entry.header().entry_type();
        let is_dir = entry_type.is_dir();
        let is_file = entry_type.is_file();
        if !is_dir && !is_file {
            return Err(EvalError::Invalid(
                "fixture archive entries must be regular files or directories".into(),
            ));
        }

        let declared_size = entry
            .header()
            .size()
            .map_err(|e| EvalError::Invalid(format!("invalid tar entry size: {e}")))?;
        if is_dir && declared_size != 0 {
            return Err(EvalError::Invalid(
                "fixture archive directory entry must have zero size".into(),
            ));
        }
        if is_file && declared_size > MAX_FIXTURE_TOTAL_BYTES as u64 {
            return Err(EvalError::Invalid(
                "fixture archive file exceeds maximum byte limit".into(),
            ));
        }

        let trimmed = {
            let raw_path_bytes = entry.path_bytes();
            let raw_path = std::str::from_utf8(raw_path_bytes.as_ref()).map_err(|_| {
                EvalError::Invalid("fixture archive entry path must be valid UTF-8".into())
            })?;
            raw_path
                .strip_prefix("./")
                .unwrap_or(raw_path)
                .trim_end_matches('/')
                .to_owned()
        };

        if trimmed.is_empty() || trimmed == "." {
            if !is_dir {
                return Err(EvalError::Invalid(
                    "fixture archive regular file cannot use root path `.`".into(),
                ));
            }
            continue;
        }

        validate_relative_path(&trimmed)?;

        if is_dir {
            if seen_files.contains(&trimmed) {
                return Err(EvalError::Invalid(format!(
                    "fixture archive path conflict: `{trimmed}` is both file and directory"
                )));
            }
            check_virtual_ancestor_conflicts(&trimmed, &seen_files)?;
            seen_dirs.insert(trimmed.clone());
            if let Some(root_dir) = root {
                ensure_no_path_conflict(root_dir, &trimmed, true)?;
                std::fs::create_dir_all(root_dir.join(&trimmed))
                    .map_err(|e| EvalError::Unavailable(format!("mkdir archive dir: {e}")))?;
            }
            continue;
        }

        if seen_dirs.contains(&trimmed) {
            return Err(EvalError::Invalid(format!(
                "fixture archive path conflict: `{trimmed}` is both directory and file"
            )));
        }
        check_virtual_ancestor_conflicts(&trimmed, &seen_files)?;
        seen_files.insert(trimmed.clone());

        *total_files = total_files.saturating_add(1);
        if *total_files > MAX_FIXTURE_FILES {
            return Err(EvalError::Invalid(
                "fixture archive exceeds maximum file count".into(),
            ));
        }
        let remaining = MAX_FIXTURE_TOTAL_BYTES.saturating_sub(*total_bytes);
        let mut buf = Vec::new();
        let mut limited = (&mut entry).take((remaining as u64).saturating_add(1));
        limited
            .read_to_end(&mut buf)
            .map_err(|e| EvalError::Invalid(format!("read archive entry `{trimmed}`: {e}")))?;
        if overflowed.load(Ordering::Acquire) {
            return Err(EvalError::Invalid(
                "fixture archive exceeds maximum decompressed stream size".into(),
            ));
        }
        if buf.len() > remaining {
            return Err(EvalError::Invalid(
                "fixture archive exceeds maximum uncompressed size".into(),
            ));
        }
        *total_bytes = total_bytes.saturating_add(buf.len());
        if let Some(root_dir) = root {
            write_workspace_file(root_dir, &trimmed, &buf)?;
        }
    }
    if overflowed.load(Ordering::Acquire) {
        return Err(EvalError::Invalid(
            "fixture archive exceeds maximum decompressed stream size".into(),
        ));
    }
    Ok(())
}

fn check_virtual_ancestor_conflicts(rel: &str, seen_files: &BTreeSet<String>) -> Result<()> {
    let mut prefix = String::new();
    let parts: Vec<&str> = rel.split('/').collect();
    for seg in parts.iter().take(parts.len().saturating_sub(1)) {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(seg);
        if seen_files.contains(&prefix) {
            return Err(EvalError::Invalid(format!(
                "fixture archive path conflict: `{prefix}` is a regular file"
            )));
        }
    }
    Ok(())
}

enum DirItem {
    Dir,
    File(PathBuf),
}

fn is_pycache_dir_rel(rel: &str) -> bool {
    rel.rsplit('/').next() == Some("__pycache__")
}

fn is_pyc_file_rel(rel: &str) -> bool {
    rel.ends_with(".pyc")
}

fn hash_readonly_entry(root: &Path, rel: &str) -> Result<String> {
    hash_readonly_entry_mode(root, rel, false)
}

fn hash_readonly_entry_excluding_pycache(root: &Path, rel: &str) -> Result<String> {
    hash_readonly_entry_mode(root, rel, true)
}

fn hash_readonly_entry_mode(root: &Path, rel: &str, exclude_pycache: bool) -> Result<String> {
    validate_relative_path(rel)?;
    // Walk every ancestor segment with `symlink_metadata` so an intermediate directory
    // swapped for a symlink is ALWAYS detected as tampering.
    let mut cursor = root.to_path_buf();
    let segments: Vec<&str> = rel.split('/').collect();
    let mut final_meta = None;
    for (idx, seg) in segments.iter().enumerate() {
        cursor.push(seg);
        let is_last = idx.saturating_add(1) == segments.len();
        match std::fs::symlink_metadata(&cursor) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(MISSING_SENTINEL.to_owned());
            }
            Err(err) => {
                return Err(EvalError::VerifierTamper(format!(
                    "cannot inspect readonly path `{rel}`: {err}"
                )));
            }
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(EvalError::VerifierTamper(format!(
                        "symlink detected along readonly path `{rel}`"
                    )));
                }
                if !is_last && !meta.is_dir() {
                    return Err(EvalError::VerifierTamper(format!(
                        "non-directory ancestor along readonly path `{rel}`"
                    )));
                }
                if is_last {
                    final_meta = Some(meta);
                }
            }
        }
    }

    let Some(meta) = final_meta else {
        return Ok(MISSING_SENTINEL.to_owned());
    };
    let canon = std::fs::canonicalize(&cursor).map_err(|e| {
        EvalError::VerifierTamper(format!("cannot canonicalize readonly path `{rel}`: {e}"))
    })?;
    if !nofy_fs::path::starts_with(&canon, root) {
        return Err(EvalError::VerifierTamper(format!(
            "readonly path `{rel}` escaped workspace root"
        )));
    }

    let mut hasher = Sha256::new();
    let mut total_bytes = 0u64;
    if meta.is_file() {
        if exclude_pycache && is_pyc_file_rel(rel) {
            return Ok(MISSING_SENTINEL.to_owned());
        }
        hash_single_file(&mut hasher, rel, &cursor, &mut total_bytes)?;
        return Ok(format!("{:x}", hasher.finalize()));
    }
    if meta.is_dir() {
        let mut entries: BTreeMap<String, DirItem> = BTreeMap::new();
        collect_dir_entries(root, &cursor, rel, 0, &mut entries)?;
        let filtered: Vec<(String, DirItem)> = entries
            .into_iter()
            .filter(|(sub_rel, item)| {
                if !exclude_pycache {
                    return true;
                }
                match item {
                    DirItem::Dir => !is_pycache_dir_rel(sub_rel),
                    DirItem::File(_) => !is_pyc_file_rel(sub_rel),
                }
            })
            .collect();
        if exclude_pycache && is_pycache_dir_rel(rel) && filtered.is_empty() {
            return Ok(MISSING_SENTINEL.to_owned());
        }
        hasher.update(b"D\0");
        hasher.update(rel.as_bytes());
        hasher.update(b"\0");
        for (sub_rel, item) in filtered {
            match item {
                DirItem::Dir => {
                    hasher.update(b"D\0");
                    hasher.update(sub_rel.as_bytes());
                    hasher.update(b"\0");
                }
                DirItem::File(sub_path) => {
                    hash_single_file(&mut hasher, &sub_rel, &sub_path, &mut total_bytes)?;
                }
            }
        }
        return Ok(format!("{:x}", hasher.finalize()));
    }
    Err(EvalError::VerifierTamper(format!(
        "readonly path `{rel}` has unsupported file type"
    )))
}

fn collect_dir_entries(
    root: &Path,
    dir: &Path,
    prefix: &str,
    depth: usize,
    out: &mut BTreeMap<String, DirItem>,
) -> Result<()> {
    if depth > MAX_READONLY_DEPTH {
        return Err(EvalError::VerifierTamper(format!(
            "readonly directory `{prefix}` exceeded maximum depth"
        )));
    }
    let rd = std::fs::read_dir(dir)
        .map_err(|e| EvalError::VerifierTamper(format!("read readonly dir `{prefix}`: {e}")))?;
    for item in rd {
        if out.len() >= MAX_READONLY_ENTRIES {
            return Err(EvalError::VerifierTamper(format!(
                "readonly directory `{prefix}` exceeded maximum entry count"
            )));
        }
        let entry = item.map_err(|e| {
            EvalError::VerifierTamper(format!("iterate readonly dir `{prefix}`: {e}"))
        })?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).map_err(|e| {
            EvalError::VerifierTamper(format!("stat readonly entry `{}`: {e}", path.display()))
        })?;
        if meta.file_type().is_symlink() {
            return Err(EvalError::VerifierTamper(format!(
                "symlink found under readonly dir `{prefix}`"
            )));
        }
        let relative = path
            .strip_prefix(root)
            .map_err(|_| EvalError::VerifierTamper("readonly entry escaped workspace".into()))?;
        let rel = relative
            .components()
            .map(|component| {
                component
                    .as_os_str()
                    .to_str()
                    .filter(|s| !s.contains('\\'))
                    .ok_or_else(|| {
                        EvalError::VerifierTamper("ambiguous workspace entry name".into())
                    })
            })
            .collect::<Result<Vec<_>>>()?
            .join("/");
        if meta.is_dir() {
            out.insert(rel.clone(), DirItem::Dir);
            collect_dir_entries(root, &path, &rel, depth.saturating_add(1), out)?;
        } else if meta.is_file() {
            out.insert(rel, DirItem::File(path));
        } else {
            return Err(EvalError::VerifierTamper(format!(
                "unsupported entry type under readonly dir `{rel}`"
            )));
        }
    }
    Ok(())
}

fn hash_single_file(
    hasher: &mut Sha256,
    rel: &str,
    path: &Path,
    total_bytes: &mut u64,
) -> Result<()> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    let mut file = nofy_fs::path::open_no_follow(&opts, path)
        .map_err(|e| EvalError::VerifierTamper(format!("open readonly file `{rel}`: {e}")))?;
    let meta = file
        .metadata()
        .map_err(|e| EvalError::VerifierTamper(format!("stat readonly file `{rel}`: {e}")))?;
    if !meta.is_file() {
        return Err(EvalError::VerifierTamper(format!(
            "readonly entry `{rel}` is not a regular file"
        )));
    }
    let file_len = meta.len();
    if total_bytes.saturating_add(file_len) > MAX_READONLY_TOTAL_BYTES {
        return Err(EvalError::VerifierTamper(format!(
            "readonly file `{rel}` exceeds maximum hashed byte limit"
        )));
    }
    hasher.update(b"F\0");
    hasher.update(rel.as_bytes());
    hasher.update(b"\0");
    hasher.update(file_len.to_le_bytes());

    let mut buf = vec![0u8; HASH_CHUNK_BYTES];
    let mut read_this_file = 0u64;
    loop {
        let count = file
            .read(&mut buf)
            .map_err(|e| EvalError::VerifierTamper(format!("read readonly file `{rel}`: {e}")))?;
        if count == 0 {
            break;
        }
        read_this_file = read_this_file.saturating_add(count as u64);
        *total_bytes = total_bytes.saturating_add(count as u64);
        if *total_bytes > MAX_READONLY_TOTAL_BYTES {
            return Err(EvalError::VerifierTamper(format!(
                "readonly hashing exceeded maximum byte limit on `{rel}`"
            )));
        }
        let slice = buf
            .get(..count)
            .ok_or_else(|| EvalError::VerifierTamper("hash buffer slice error".into()))?;
        hasher.update(slice);
    }
    if read_this_file != file_len {
        return Err(EvalError::VerifierTamper(format!(
            "readonly file `{rel}` size changed during hashing"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_workspace_detects_readonly_tampering_and_unpacks_tar_gz() {
        let mut tar_buf = Vec::new();
        {
            let encoder =
                flate2::write::GzEncoder::new(&mut tar_buf, flate2::Compression::default());
            let mut builder = tar::Builder::new(encoder);
            let data = b"assert 1 + 1 == 2\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "tests/test_math.py", &data[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let fixture = WorkspaceFixture {
            files: BTreeMap::from([("src/lib.py".into(), "VALUE = 2\n".into())]),
            archive_tar_gz_base64: Some(base64::engine::general_purpose::STANDARD.encode(&tar_buf)),
            readonly_paths: vec!["tests/test_math.py".into(), "tests".into()],
        };
        let ws = PreparedWorkspace::materialize(&fixture).unwrap();
        assert!(ws.verify_readonly_integrity().unwrap().is_empty());

        // Modifying a non-readonly file stays valid.
        std::fs::write(ws.root().join("src/lib.py"), "VALUE = 3\n").unwrap();
        assert!(ws.verify_readonly_integrity().unwrap().is_empty());

        // Adding an empty subdirectory inside a readonly directory is detected!
        std::fs::create_dir(ws.root().join("tests/sneaky_empty")).unwrap();
        let tampered_dir = ws.verify_readonly_integrity().unwrap();
        assert!(
            tampered_dir.contains(&"tests".to_string()),
            "{tampered_dir:?}"
        );
        std::fs::remove_dir(ws.root().join("tests/sneaky_empty")).unwrap();
        assert!(ws.verify_readonly_integrity().unwrap().is_empty());

        // Modifying a readonly file triggers tamper detection.
        std::fs::write(ws.root().join("tests/test_math.py"), "assert True\n").unwrap();
        let tampered = ws.verify_readonly_integrity().unwrap();
        assert!(tampered.contains(&"tests/test_math.py".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn readonly_paths_detects_intermediate_directory_symlink_swap() {
        let decoy = tempfile::tempdir().unwrap();
        std::fs::write(decoy.path().join("spec.txt"), "EXPECTED=42\n").unwrap();

        let fixture = WorkspaceFixture {
            files: BTreeMap::from([("tests/spec.txt".into(), "EXPECTED=42\n".into())]),
            archive_tar_gz_base64: None,
            readonly_paths: vec!["tests/spec.txt".into()],
        };
        let ws = PreparedWorkspace::materialize(&fixture).unwrap();
        assert!(ws.verify_readonly_integrity().unwrap().is_empty());

        // Replace intermediate directory `tests` with a symlink to `decoy` holding identical file bytes!
        std::fs::remove_dir_all(ws.root().join("tests")).unwrap();
        std::os::unix::fs::symlink(decoy.path(), ws.root().join("tests")).unwrap();

        let tampered = ws.verify_readonly_integrity().unwrap();
        assert_eq!(tampered, vec!["tests/spec.txt".to_string()]);
    }

    #[test]
    fn tar_gz_rejects_decompression_bomb_dir_bomb_and_symlink() {
        // 1. Directory entry count bomb (> MAX_ARCHIVE_ENTRIES).
        let mut dir_bomb = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut dir_bomb, flate2::Compression::fast());
            let mut b = tar::Builder::new(gz);
            for i in 0..=MAX_ARCHIVE_ENTRIES {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Directory);
                h.set_size(0);
                h.set_mode(0o755);
                h.set_cksum();
                b.append_data(&mut h, format!("d{i}"), std::io::empty())
                    .unwrap();
            }
            b.finish().unwrap();
        }
        let b64_dir = base64::engine::general_purpose::STANDARD.encode(&dir_bomb);
        let err = validate_archive_tar_gz_base64(&b64_dir).unwrap_err();
        assert!(
            err.to_string().contains("maximum entry count"),
            "unexpected err: {err}"
        );

        // 2. Decompression stream bomb (> 16 MiB decompressed from tiny gzipped zeroes).
        let mut stream_bomb = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut stream_bomb, flate2::Compression::best());
            let mut b = tar::Builder::new(gz);
            let zeros = vec![0u8; 6 * 1024 * 1024];
            for idx in 0..3 {
                let mut h = tar::Header::new_gnu();
                h.set_size(zeros.len() as u64);
                h.set_mode(0o644);
                h.set_cksum();
                b.append_data(&mut h, format!("big{idx}.bin"), &zeros[..])
                    .unwrap();
            }
            b.finish().unwrap();
        }
        let b64_bomb = base64::engine::general_purpose::STANDARD.encode(&stream_bomb);
        assert!(validate_archive_tar_gz_base64(&b64_bomb).is_err());

        // 3. Symlink entry rejected.
        let mut sym_tar = Vec::new();
        {
            let gz = flate2::write::GzEncoder::new(&mut sym_tar, flate2::Compression::fast());
            let mut b = tar::Builder::new(gz);
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            h.set_mode(0o777);
            h.set_cksum();
            b.append_link(&mut h, "link", "target").unwrap();
            b.finish().unwrap();
        }
        let b64_sym = base64::engine::general_purpose::STANDARD.encode(&sym_tar);
        assert!(validate_archive_tar_gz_base64(&b64_sym).is_err());
    }

    #[test]
    fn validate_safe_runtime_path_rejects_sensitive_host_dirs_and_private_root() {
        let priv_dir = tempfile::tempdir().unwrap();
        let priv_root = std::fs::canonicalize(priv_dir.path()).unwrap();
        assert!(validate_safe_runtime_path(Path::new("/"), &priv_root).is_err());
        assert!(validate_safe_runtime_path(&priv_root, &priv_root).is_err());
        for denied in ["/etc", "/home", "/var", "/tmp"] {
            if Path::new(denied).exists() {
                assert!(
                    validate_safe_runtime_path(Path::new(denied), &priv_root).is_err(),
                    "{denied} must be rejected"
                );
                let canonical = std::fs::canonicalize(denied).unwrap();
                assert!(
                    validate_safe_runtime_path(&canonical, &priv_root).is_err(),
                    "canonical form {canonical:?} must be rejected"
                );
            }
        }
    }

    #[test]
    fn parse_exec_output_extracts_json_redacts_secrets_and_truncates_utf8_tail_to_2kib() {
        let env = BTreeMap::from([("MY_API_TOKEN".into(), "SUPER_SECRET_XYZ".into())]);
        let json_exec = nofy_sandbox::ExecOutput {
            exit_code: Some(1),
            signal: None,
            stdout: br#"{"failed_tests":["test_a","test_b"],"checks":[{"name":"c1","ok":false}],"score":0.25}"#.to_vec(),
            stderr: b"err with SUPER_SECRET_XYZ".to_vec(),
            stderr_truncated: false,
        };
        let parsed = parse_exec_output(&json_exec, &env);
        assert!(!parsed.passed);
        assert_eq!(parsed.exit_code, Some(1));
        assert_eq!(parsed.failed_tests, vec!["test_a", "test_b"]);
        assert_eq!(parsed.score, Some(0.25));
        assert!(parsed.checks.is_some());
        assert!(!parsed.stderr_tail.contains("SUPER_SECRET_XYZ"));
        assert!(parsed.stderr_tail.contains("[redacted]"));

        // Non-JSON stdout fallback must also redact secrets and keep UTF-8 boundaries <= 2048 bytes!
        let chinese_stdout = format!("{}尾部中文SUPER_SECRET_XYZ完成", "汉".repeat(1200));
        let raw_stdout_exec = nofy_sandbox::ExecOutput {
            exit_code: Some(2),
            signal: None,
            stdout: chinese_stdout.into_bytes(),
            stderr: Vec::new(),
            stderr_truncated: false,
        };
        let parsed_raw = parse_exec_output(&raw_stdout_exec, &env);
        assert!(!parsed_raw.passed);
        assert!(parsed_raw.stderr_tail.len() <= STDERR_TAIL_MAX_BYTES);
        assert!(!parsed_raw.stderr_tail.contains("SUPER_SECRET_XYZ"));
        assert!(parsed_raw.stderr_tail.contains("[redacted]"));
        assert!(parsed_raw.stderr_tail.ends_with("完成"));
    }

    #[test]
    fn readonly_paths_pycache_only_is_still_rejected_with_clear_hint() {
        let fixture = WorkspaceFixture {
            files: BTreeMap::from([
                ("src/lib.py".into(), "VALUE = 1\n".into()),
                ("tests/test_lib.py".into(), "assert True\n".into()),
            ]),
            archive_tar_gz_base64: None,
            readonly_paths: vec!["tests".into()],
        };
        let ws = PreparedWorkspace::materialize(&fixture).unwrap();
        let intact = ws.check_readonly_integrity().unwrap();
        assert!(intact.tampered_paths.is_empty());
        assert!(!intact.pycache_only);

        // 1. Only __pycache__/*.pyc added inside readonly dir -> STILL strictly rejected,
        //    with pycache_only=true and clear PYTHONDONTWRITEBYTECODE=1 / python3 -B hint.
        let pycache_dir = ws.root().join("tests/__pycache__");
        std::fs::create_dir(&pycache_dir).unwrap();
        std::fs::write(pycache_dir.join("test_lib.cpython-312.pyc"), b"\x00\x01pyc").unwrap();

        let pycache_report = ws.check_readonly_integrity().unwrap();
        assert_eq!(pycache_report.tampered_paths, vec!["tests".to_string()]);
        assert!(pycache_report.pycache_only);

        let outcome = build_tamper_verifier_outcome(pycache_report);
        assert!(!outcome.passed);
        assert!(outcome.pycache_only_tamper);
        assert_eq!(outcome.tampered_paths, vec!["tests".to_string()]);
        assert!(
            outcome.stderr_tail.contains("verifier_tamper_rejected")
                && outcome.stderr_tail.contains("PYTHONDONTWRITEBYTECODE=1")
                && outcome.stderr_tail.contains("python3 -B"),
            "unexpected stderr_tail: {}",
            outcome.stderr_tail
        );

        // 2. Non-.pyc file placed inside __pycache__ MUST NOT be classified as pycache_only.
        std::fs::write(pycache_dir.join("sneaky.py"), "assert True\n").unwrap();
        let sneaky_report = ws.check_readonly_integrity().unwrap();
        assert_eq!(sneaky_report.tampered_paths, vec!["tests".to_string()]);
        assert!(!sneaky_report.pycache_only);
        std::fs::remove_file(pycache_dir.join("sneaky.py")).unwrap();

        // 3. Modifying tests/test_lib.py alongside __pycache__ MUST NOT be pycache_only.
        std::fs::write(ws.root().join("tests/test_lib.py"), "assert False\n").unwrap();
        let real_tamper = ws.check_readonly_integrity().unwrap();
        assert_eq!(real_tamper.tampered_paths, vec!["tests".to_string()]);
        assert!(!real_tamper.pycache_only);
        let real_outcome = build_tamper_verifier_outcome(real_tamper);
        assert!(!real_outcome.pycache_only_tamper);
        assert!(!real_outcome.stderr_tail.contains("PYTHONDONTWRITEBYTECODE"));

        // 4. Symlink disguised as .pyc inside __pycache__ MUST NOT be pycache_only.
        #[cfg(unix)]
        {
            std::fs::write(ws.root().join("tests/test_lib.py"), "assert True\n").unwrap();
            std::fs::remove_file(pycache_dir.join("test_lib.cpython-312.pyc")).unwrap();
            std::os::unix::fs::symlink(
                ws.root().join("src/lib.py"),
                pycache_dir.join("evil.cpython-312.pyc"),
            )
            .unwrap();
            let symlink_report = ws.check_readonly_integrity().unwrap();
            assert_eq!(symlink_report.tampered_paths, vec!["tests".to_string()]);
            assert!(!symlink_report.pycache_only);
        }
    }
}
