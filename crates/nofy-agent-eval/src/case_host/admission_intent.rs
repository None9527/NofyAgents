//! Parent-owned admission fence. Persist after child binding but before the
//! first managed run can be submitted. An entirely lost child authority must
//! not be mistaken for an unstarted attempt on parent recovery.
use super::CaseEvidenceLocation;
use crate::{CaseExecutionResult, EvalError, Result, verifier::PreparedWorkspace};
use nofy_agent_runtime::system::content_digest;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseAdmissionIntent {
    pub evidence: CaseEvidenceLocation,
    pub effective_release: String,
    pub deadline_unix_ms: u64,
    pub workspace: Option<(PathBuf, String)>,
}
impl CaseAdmissionIntent {
    pub fn bound(
        evidence: CaseEvidenceLocation,
        effective_release: String,
        deadline_unix_ms: u64,
        workspace: Option<&PreparedWorkspace>,
    ) -> Result<Self> {
        let workspace = workspace
            .map(|w| -> Result<_> {
                Ok((
                    w.root().to_path_buf(),
                    w.durable_identity()
                        .ok_or_else(|| EvalError::Invalid("case workspace not durable".into()))?
                        .to_owned(),
                ))
            })
            .transpose()?;
        Ok(Self {
            evidence,
            effective_release,
            deadline_unix_ms,
            workspace,
        })
    }
}
fn unavailable(e: impl std::fmt::Display) -> EvalError {
    EvalError::Unavailable(format!("case admission intent: {e}"))
}

pub(super) fn directory(parent_state: &Path) -> PathBuf {
    parent_state.join("eval").join("case-admission-intents")
}

pub(super) fn receipt_path(dir: &Path, evidence: &CaseEvidenceLocation) -> Result<PathBuf> {
    authority_receipt_path(dir, &evidence.authority)
}

fn authority_receipt_path(dir: &Path, a: &str) -> Result<PathBuf> {
    if a.len() != 64
        || !a
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(EvalError::Invalid(
            "case admission authority digest invalid".into(),
        ));
    }
    Ok(dir.join(format!("{a}.json")))
}
fn read(path: &Path) -> Result<Option<CaseAdmissionIntent>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
        Ok(_) => {
            return Err(EvalError::Invalid(
                "case admission intent not regular".into(),
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unavailable(e)),
    }
    let file = nofy_fs::path::open_no_follow(fs::OpenOptions::new().read(true), path)
        .map_err(unavailable)?;
    nofy_fs::private::verify_private_open_file(&file, path).map_err(unavailable)?;
    let mut data = Vec::new();
    file.take(64 * 1024 + 1)
        .read_to_end(&mut data)
        .map_err(unavailable)?;
    if data.len() > 64 * 1024 {
        return Err(EvalError::Invalid("case admission intent too large".into()));
    }
    serde_json::from_slice(&data).map(Some).map_err(unavailable)
}
pub(crate) fn lookup(
    parent_state: &Path,
    evidence: &CaseEvidenceLocation,
) -> Result<Option<CaseAdmissionIntent>> {
    let dir = directory(parent_state);
    match fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unavailable(e)),
        Ok(_) => {}
    }
    let _guard = nofy_fs::private::verify_private_dir(&dir).map_err(unavailable)?;
    let intent = read(&receipt_path(&dir, evidence)?)?;
    if intent.as_ref().is_some_and(|i| i.evidence != *evidence) {
        return Err(EvalError::Conflict(
            "case admission intent identity changed".into(),
        ));
    }
    Ok(intent)
}
pub(crate) fn persist(parent_state: &Path, intent: &CaseAdmissionIntent) -> Result<()> {
    let dir = directory(parent_state);
    let _guard = nofy_fs::private::ensure_private_dir(&dir).map_err(unavailable)?;
    let parent = dir
        .parent()
        .ok_or_else(|| EvalError::Invalid("case admission intent parent missing".into()))?;
    nofy_fs::durable::sync_directory(parent).map_err(unavailable)?;
    let path = receipt_path(&dir, &intent.evidence)?;
    if let Some(existing) = read(&path)? {
        if existing != *intent {
            return Err(EvalError::Conflict(
                "case admission intent binding changed".into(),
            ));
        }
        return Ok(());
    }
    let mut file = tempfile::NamedTempFile::new_in(&dir).map_err(unavailable)?;
    serde_json::to_writer(&mut file, intent).map_err(unavailable)?;
    file.flush().map_err(unavailable)?;
    file.as_file().sync_all().map_err(unavailable)?;
    nofy_fs::durable::persist_new_file(file, &path).map_err(unavailable)?;
    nofy_fs::durable::sync_directory(&dir).map_err(unavailable)
}

/// Persist the exact managed request before attempting submission. If the
/// marker survives but the managed record does not, the effect is unknown,
/// not an invitation to dispatch again.
pub(crate) fn fence_dispatch(
    parent_state: &Path,
    evidence: &CaseEvidenceLocation,
    request_digest: &str,
    already_admitted: bool,
) -> Result<()> {
    let dir = directory(parent_state);
    let _guard = nofy_fs::private::verify_private_dir(&dir).map_err(unavailable)?;
    let path = receipt_path(&dir, evidence)?.with_extension("dispatch");
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            if !meta.is_file() || meta.file_type().is_symlink() {
                return Err(EvalError::Invalid(
                    "case dispatch marker not regular".into(),
                ));
            }
            let file = nofy_fs::path::open_no_follow(fs::OpenOptions::new().read(true), &path)
                .map_err(unavailable)?;
            nofy_fs::private::verify_private_open_file(&file, &path).map_err(unavailable)?;
            let mut bytes = Vec::new();
            file.take(65).read_to_end(&mut bytes).map_err(unavailable)?;
            if bytes != request_digest.as_bytes() {
                return Err(EvalError::Conflict(
                    "case dispatch request identity changed".into(),
                ));
            }
            if !already_admitted {
                return Err(EvalError::Conflict(
                    "retained case dispatch has unknown or missing managed receipt".into(),
                ));
            }
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(unavailable(e)),
    }
    let mut file = tempfile::NamedTempFile::new_in(&dir).map_err(unavailable)?;
    file.write_all(request_digest.as_bytes())
        .map_err(unavailable)?;
    file.flush().map_err(unavailable)?;
    file.as_file().sync_all().map_err(unavailable)?;
    nofy_fs::durable::persist_new_file(file, &path).map_err(unavailable)?;
    nofy_fs::durable::sync_directory(&dir).map_err(unavailable)
}

// A standalone score is a historical receipt, not a live job query.
// Store it with the parent-owned admission fence while the provider's
// exclusive authority guard still protects the case. A crash after score
// publication cannot lead to another model or verifier dispatch on replay.
const MAX_SCORE_RECEIPT_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StandaloneScoreReceipt {
    version: u32,
    digest: String,
    result: CaseExecutionResult,
}

fn score_binding(
    intent: &CaseAdmissionIntent,
    case_id: &str,
    result: &CaseExecutionResult,
) -> Result<()> {
    let runtime_bound = result
        .case_runtime_observation
        .as_ref()
        .is_some_and(|runtime| {
            runtime.authority == intent.evidence.authority
                && runtime.run_id == result.run_id
                && Some(runtime.scored_root_evidence_digest.as_str())
                    == result.case_evidence_digest.as_deref()
        });
    if result.case_evidence.as_ref() != Some(&intent.evidence)
        || result.case_id != case_id
        || result.run_id != intent.evidence.run_id()
        || result.case_effective_release.as_deref() != Some(intent.effective_release.as_str())
        || result.case_workspace_identity.as_deref()
            != intent
                .workspace
                .as_ref()
                .map(|(_, identity)| identity.as_str())
        || !runtime_bound
    {
        return Err(EvalError::Conflict(
            "standalone score identity changed".into(),
        ));
    }
    Ok(())
}

/// Serialize the complete standalone scoring boundary in the parent before
/// opening a child worker. A concurrent caller cannot miss a score and
/// recover a native job after another caller has already frozen it.
pub(crate) fn lock_independent_score(
    parent_state: &Path,
    evidence: &CaseEvidenceLocation,
) -> Result<fs::File> {
    let dir = directory(parent_state);
    let _guard = nofy_fs::private::ensure_private_dir(&dir).map_err(unavailable)?;
    let path = receipt_path(&dir, evidence)?.with_extension("score-lock");
    let file = nofy_fs::private::open_private_lock_file(&path).map_err(unavailable)?;
    nofy_fs::private::verify_private_open_file(&file, &path).map_err(unavailable)?;
    fs2::FileExt::try_lock_exclusive(&file).map_err(|error| {
        if nofy_fs::durable::lock_contended(&error) {
            EvalError::Conflict("standalone scoring authority busy".into())
        } else {
            unavailable(error)
        }
    })?;
    Ok(file)
}

/// Administrative access is stricter than scoring: a pre-existing score
/// boundary must have its original lock file. Never create a new authority
/// or lock to "repair" missing retained state.
pub(super) fn lock_existing_independent_score(
    parent_state: &Path,
    evidence: &CaseEvidenceLocation,
) -> Result<fs::File> {
    let dir = directory(parent_state);
    let _guard = nofy_fs::private::verify_private_dir(&dir).map_err(unavailable)?;
    let path = receipt_path(&dir, evidence)?.with_extension("score-lock");
    let file = nofy_fs::path::open_no_follow(fs::OpenOptions::new().read(true).write(true), &path)
        .map_err(unavailable)?;
    nofy_fs::private::verify_private_open_file(&file, &path).map_err(unavailable)?;
    fs2::FileExt::try_lock_exclusive(&file).map_err(|error| {
        if nofy_fs::durable::lock_contended(&error) {
            EvalError::Conflict("standalone scoring authority busy".into())
        } else {
            unavailable(error)
        }
    })?;
    Ok(file)
}

pub(crate) fn lookup_independent_score(
    parent_state: &Path,
    evidence: &CaseEvidenceLocation,
    case_id: &str,
) -> Result<Option<CaseExecutionResult>> {
    let dir = directory(parent_state);
    match fs::symlink_metadata(&dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unavailable(e)),
        Ok(_) => {}
    }
    let _guard = nofy_fs::private::verify_private_dir(&dir).map_err(unavailable)?;
    let path = receipt_path(&dir, evidence)?.with_extension("score");
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unavailable(e)),
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
        Ok(_) => return Err(EvalError::Invalid("standalone score not regular".into())),
    }
    let file = nofy_fs::path::open_no_follow_nonblocking(fs::OpenOptions::new().read(true), &path)
        .map_err(unavailable)?;
    nofy_fs::private::verify_private_open_file(&file, &path).map_err(unavailable)?;
    let mut bytes = Vec::new();
    file.take(MAX_SCORE_RECEIPT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(unavailable)?;
    if bytes.len() as u64 > MAX_SCORE_RECEIPT_BYTES {
        return Err(EvalError::Invalid("standalone score exceeds bound".into()));
    }
    let receipt: StandaloneScoreReceipt = serde_json::from_slice(&bytes)
        .map_err(|_| EvalError::Conflict("standalone score malformed".into()))?;
    let intent = lookup(parent_state, evidence)?
        .ok_or_else(|| EvalError::Conflict("standalone score missing admission binding".into()))?;
    if receipt.version != 1 || content_digest(&receipt.result)? != receipt.digest {
        return Err(EvalError::Conflict(
            "standalone score digest changed".into(),
        ));
    }
    score_binding(&intent, case_id, &receipt.result)?;
    Ok(Some(receipt.result))
}

/// Operator-only read of one existing opaque authority. The original score
/// is immutable, so reading the atomically published file requires no writer
/// lock, provider, Host, schema creation, or process-session recovery.
/// A concurrent first publication can be observed as NotFound; retrying
/// this operation never dispatches a case.
pub fn export_frozen_case_score(
    parent_state: &Path,
    authority: &str,
    case_id: &str,
) -> Result<CaseExecutionResult> {
    crate::spec::bounded_identifier(case_id, "case_id")?;
    let _parent = nofy_fs::private::verify_private_dir(parent_state).map_err(unavailable)?;
    let dir = directory(parent_state);
    let _dir = nofy_fs::private::verify_private_dir(&dir).map_err(unavailable)?;
    let intent = read(&authority_receipt_path(&dir, authority)?)?
        .ok_or_else(|| EvalError::NotFound("independent case admission not found".into()))?;
    if intent.evidence.authority != authority {
        return Err(EvalError::Conflict(
            "independent case admission authority changed".into(),
        ));
    }
    lookup_independent_score(parent_state, &intent.evidence, case_id)?
        .ok_or_else(|| EvalError::NotFound("independent case score not yet frozen".into()))
}

pub(crate) fn persist_independent_score(
    parent_state: &Path,
    evidence: &CaseEvidenceLocation,
    result: &CaseExecutionResult,
) -> Result<()> {
    let intent = lookup(parent_state, evidence)?
        .ok_or_else(|| EvalError::Conflict("standalone score missing admission binding".into()))?;
    score_binding(&intent, &result.case_id, result)?;
    if let Some(existing) = lookup_independent_score(parent_state, evidence, &result.case_id)? {
        if existing == *result {
            return Ok(());
        }
        return Err(EvalError::Conflict(
            "standalone score already frozen".into(),
        ));
    }
    let dir = directory(parent_state);
    let _guard = nofy_fs::private::verify_private_dir(&dir).map_err(unavailable)?;
    let path = receipt_path(&dir, evidence)?.with_extension("score");
    let receipt = StandaloneScoreReceipt {
        version: 1,
        digest: content_digest(result)?,
        result: result.clone(),
    };
    let bytes = serde_json::to_vec(&receipt).map_err(unavailable)?;
    if bytes.len() as u64 > MAX_SCORE_RECEIPT_BYTES {
        return Err(EvalError::Invalid("standalone score exceeds bound".into()));
    }
    let mut file = tempfile::NamedTempFile::new_in(&dir).map_err(unavailable)?;
    file.write_all(&bytes).map_err(unavailable)?;
    file.as_file().sync_all().map_err(unavailable)?;
    nofy_fs::durable::persist_new_file(file, &path).map_err(unavailable)?;
    nofy_fs::durable::sync_directory(&dir).map_err(unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn standalone_score_lock_fences_concurrent_open() {
        let dir = tempfile::tempdir().unwrap();
        nofy_fs::private::ensure_private_dir(&dir.path().join("eval")).unwrap();
        let evidence = CaseEvidenceLocation {
            profile: "a".repeat(64),
            authority: "b".repeat(64),
            release: "c".repeat(64),
        };
        let guard = lock_independent_score(dir.path(), &evidence).unwrap();
        assert!(matches!(
            lock_independent_score(dir.path(), &evidence),
            Err(EvalError::Conflict(_))
        ));
        drop(guard);
        lock_independent_score(dir.path(), &evidence).unwrap();
    }

    #[test]
    fn dispatch_marker_never_repeats_missing_managed_receipt() {
        let d = tempfile::tempdir().unwrap();
        let eval = d.path().join("eval");
        nofy_fs::private::ensure_private_dir(&eval).unwrap();
        let evidence = CaseEvidenceLocation {
            profile: "a".repeat(64),
            authority: "b".repeat(64),
            release: "c".repeat(64),
        };
        let intent =
            CaseAdmissionIntent::bound(evidence.clone(), "d".repeat(64), 123, None).unwrap();
        assert!(lookup(d.path(), &evidence).unwrap().is_none());
        persist(d.path(), &intent).unwrap();
        assert_eq!(lookup(d.path(), &evidence).unwrap(), Some(intent));
        fence_dispatch(d.path(), &evidence, &"e".repeat(64), false).unwrap();
        assert!(fence_dispatch(d.path(), &evidence, &"e".repeat(64), false).is_err());
        assert!(fence_dispatch(d.path(), &evidence, &"f".repeat(64), true).is_err());
        fence_dispatch(d.path(), &evidence, &"e".repeat(64), true).unwrap();
    }
}
