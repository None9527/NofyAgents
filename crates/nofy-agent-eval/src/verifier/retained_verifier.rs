//! Durable parent-owned verifier receipts. Only the independent case lease
//! holder can authorize a verifier dispatch after candidate quiescence.
use super::{PreparedWorkspace, VerifierAgentContext, run_sandbox_verifier};
use crate::{EvalError, Result, diagnosis::VerifierOutcome, spec::SandboxVerifierSpec};
use nofy_agent_host::extension::KernelContext;
use nofy_agent_runtime::system::content_digest;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
};
use tokio_util::sync::CancellationToken;

const RECEIPT_LIMIT: u64 = 1024 * 1024;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Started {
    identity: String,
    deadline_unix_ms: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Completed {
    started: Started,
    outcome: VerifierOutcome,
}

fn unavailable(error: impl std::fmt::Display) -> EvalError {
    EvalError::Unavailable(format!("retained verifier: {error}"))
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unavailable(e)),
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(EvalError::Invalid(
            "verifier receipt is not a regular file".into(),
        ));
    }
    let file = nofy_fs::path::open_no_follow(fs::OpenOptions::new().read(true), path)
        .map_err(unavailable)?;
    nofy_fs::private::verify_private_open_file(&file, path).map_err(unavailable)?;
    let mut bytes = Vec::new();
    file.take(RECEIPT_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(unavailable)?;
    if bytes.len() as u64 > RECEIPT_LIMIT {
        return Err(EvalError::Invalid(
            "retained verifier receipt exceeds bound".into(),
        ));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(unavailable)
}

fn publish(path: &Path, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(value).map_err(unavailable)?;
    if bytes.len() as u64 > RECEIPT_LIMIT {
        return Err(EvalError::Invalid(
            "retained verifier receipt exceeds bound".into(),
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| EvalError::Invalid("verifier receipt path".into()))?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(unavailable)?;
    file.write_all(&bytes).map_err(unavailable)?;
    file.flush().map_err(unavailable)?;
    file.as_file().sync_all().map_err(unavailable)?;
    nofy_fs::durable::persist_new_file(file, path).map_err(unavailable)?;
    nofy_fs::durable::sync_directory(parent).map_err(unavailable)
}

/// A separate start and completion receipt distinguish no dispatch, completed
/// dispatch, and an interrupted/unknown dispatch. Never repeat an unknown
/// verifier attempt under the same case identity.
enum Decision {
    Dispatch(Started),
    Reuse(Completed),
}

fn decide(dir: &Path, identity: String, timeout_ms: u64) -> Result<Decision> {
    let _guard = nofy_fs::private::ensure_private_dir(dir).map_err(unavailable)?;
    // A newly created receipt directory itself must survive a crash before
    // the dispatch marker can serve as an admission fence.
    let parent = dir
        .parent()
        .ok_or_else(|| EvalError::Invalid("verifier receipt parent".into()))?;
    nofy_fs::durable::sync_directory(parent).map_err(unavailable)?;
    let started_path = dir.join("verifier-started.json");
    let done_path = dir.join("verifier-completed.json");
    let started = read::<Started>(&started_path)?;
    let done = read::<Completed>(&done_path)?;
    match (started, done) {
        (Some(started), Some(done)) if started == done.started && started.identity == identity => {
            Ok(Decision::Reuse(done))
        }
        (None, None) => {
            let started = Started {
                identity,
                deadline_unix_ms: crate::case_host::now_ms().saturating_add(timeout_ms),
            };
            publish(&started_path, &started)?;
            Ok(Decision::Dispatch(started))
        }
        (Some(started), None) if started.identity == identity => Err(EvalError::Unavailable(
            "retained verifier dispatch outcome unknown; a new explicit case attempt is required"
                .into(),
        )),
        _ => Err(EvalError::Conflict(
            "retained verifier identity or receipt mismatch".into(),
        )),
    }
}

fn outcome_error(error: EvalError) -> Result<VerifierOutcome> {
    use crate::diagnosis::truncate_utf8_tail;
    use crate::spec::STDERR_TAIL_MAX_BYTES;
    match error {
        EvalError::IsolationUnavailable(message) => Ok(VerifierOutcome {
            isolation_unavailable: true,
            stderr_tail: truncate_utf8_tail(&message, STDERR_TAIL_MAX_BYTES),
            ..VerifierOutcome::default()
        }),
        EvalError::VerifierTamper(message) => Ok(VerifierOutcome {
            tampered_paths: vec!["readonly_paths".into()],
            stderr_tail: truncate_utf8_tail(&message, STDERR_TAIL_MAX_BYTES),
            ..VerifierOutcome::default()
        }),
        // No terminal effect receipt is available. Preserve started/unknown;
        // a later observation may not fabricate a successful replay.
        error => Err(error),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute(
    ctx: &KernelContext,
    scratch: &Path,
    receipt_dir: &Path,
    spec: &SandboxVerifierSpec,
    workspace: Option<&PreparedWorkspace>,
    agent: &VerifierAgentContext,
    root_evidence: &str,
    cancel: CancellationToken,
) -> Result<(VerifierOutcome, String)> {
    if cancel.is_cancelled() {
        return Err(EvalError::Cancelled);
    }
    let workspace_identity = workspace
        .map(|w| {
            w.durable_identity()
                .ok_or_else(|| EvalError::Invalid("verifier workspace is not retained".into()))
        })
        .transpose()?;
    let snapshot = match workspace {
        Some(workspace) => Some(workspace.snapshot_digest().await?),
        None => None,
    };
    let identity = content_digest(&(
        "nofy-retained-verifier/v1",
        spec,
        workspace_identity,
        &snapshot,
        root_evidence,
        agent,
    ))?;
    let receipt_dir = receipt_dir.to_owned();
    let receipt_dir_for_read = receipt_dir.clone();
    let decision = tokio::task::spawn_blocking({
        let identity = identity.clone();
        let timeout = spec.timeout_ms;
        move || decide(&receipt_dir_for_read, identity, timeout)
    })
    .await
    .map_err(unavailable)??;
    match decision {
        Decision::Reuse(completed) => {
            let digest = content_digest(&completed)?;
            Ok((completed.outcome, digest))
        }
        Decision::Dispatch(started) => {
            let remaining = started
                .deadline_unix_ms
                .saturating_sub(crate::case_host::now_ms());
            if remaining < 100 || cancel.is_cancelled() {
                return Err(EvalError::Cancelled);
            }
            let mut bounded = spec.clone();
            bounded.timeout_ms = bounded.timeout_ms.min(remaining);
            let outcome = match run_sandbox_verifier(
                ctx,
                scratch,
                &bounded,
                workspace,
                agent,
                cancel.clone(),
            )
            .await
            {
                Ok(outcome) => outcome,
                Err(error) => outcome_error(error)?,
            };
            if cancel.is_cancelled() {
                return Err(EvalError::Cancelled);
            }
            if let Some(workspace) = workspace
                && Some(workspace.snapshot_digest().await?) != snapshot
            {
                return Err(EvalError::Conflict(
                    "workspace changed during retained verifier".into(),
                ));
            }
            let completed = Completed {
                started,
                outcome: outcome.clone(),
            };
            let digest = content_digest(&completed)?;
            tokio::task::spawn_blocking(move || {
                publish(&receipt_dir.join("verifier-completed.json"), &completed)
            })
            .await
            .map_err(unavailable)??;
            Ok((outcome, digest))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn completed_receipt_replays_and_unknown_never_dispatches_again() {
        let base = tempfile::tempdir().unwrap();
        let dir = base.path().join("receipt");
        let Decision::Dispatch(started) = decide(&dir, "original".into(), 1000).unwrap() else {
            panic!("first case must dispatch")
        };
        assert!(decide(&dir, "original".into(), 1000).is_err());
        let completed = Completed {
            started,
            outcome: VerifierOutcome {
                passed: true,
                exit_code: Some(0),
                ..VerifierOutcome::default()
            },
        };
        publish(&dir.join("verifier-completed.json"), &completed).unwrap();
        let Decision::Reuse(replay) = decide(&dir, "original".into(), 1000).unwrap() else {
            panic!("complete case must reuse receipt")
        };
        assert_eq!(replay.started, completed.started);
        assert_eq!(replay.outcome, completed.outcome);
        assert!(decide(&dir, "different".into(), 1000).is_err());
        fs::rename(
            dir.join("verifier-started.json"),
            dir.join("lost-start.json"),
        )
        .unwrap();
        assert!(decide(&dir, "original".into(), 1000).is_err());
    }
}
