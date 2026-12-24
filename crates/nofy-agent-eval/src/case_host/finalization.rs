//! A separate one-shot operator disposition. The frozen score remains
//! historical evidence and is never rewritten. A sealed run does not prove
//! that external effects, reservations or physical processes have settled.
use super::{CaseEvidenceLocation, CaseHostProvider, CaseJobObservationState, admission_intent};
use crate::{EvalError, Result};
use nofy_agent_host::retained_admin::RetainedRunBinding;
use nofy_agent_runtime::{
    runtime_contract::{Abandonment, JobStatus, ManagedAction, RunCommand},
    system::content_digest,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinalizeStandaloneCase {
    pub evidence: CaseEvidenceLocation,
    pub case_id: String,
    pub expected_score_digest: String,
    pub reason: String,
    pub acknowledge_unresolved: bool,
}

/// Trusted provider request only, never passed into a model context.
#[derive(Clone)]
pub struct RetainedCaseAbandonment {
    pub admission: admission_intent::CaseAdmissionIntent,
    pub binding: RetainedRunBinding,
    pub action: ManagedAction,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FinalizationIntent {
    version: u32,
    admission: admission_intent::CaseAdmissionIntent,
    case_id: String,
    score_digest: String,
    binding: RetainedRunBinding,
    action: ManagedAction,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaseFinalizationReceipt {
    pub version: u32,
    pub evidence: CaseEvidenceLocation,
    pub case_id: String,
    pub score_digest: String,
    pub intent_digest: String,
    pub abandonment: Abandonment,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FinalizedStandaloneCase {
    pub receipt: CaseFinalizationReceipt,
    pub replayed: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Frozen<T> {
    digest: String,
    payload: T,
}
const MAX_BYTES: u64 = 64 * 1024;
fn unavailable(error: impl std::fmt::Display) -> EvalError {
    EvalError::Unavailable(format!("retained case finalization: {error}"))
}
fn conflict() -> EvalError {
    EvalError::Conflict("retained finalization identity or original evidence changed".into())
}

fn read<T: Serialize + DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(unavailable(e)),
        Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => {}
        Ok(_) => return Err(conflict()),
    }
    let file = nofy_fs::path::open_no_follow_nonblocking(fs::OpenOptions::new().read(true), path)
        .map_err(unavailable)?;
    nofy_fs::private::verify_private_open_file(&file, path).map_err(unavailable)?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(unavailable)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(conflict());
    }
    let frozen: Frozen<T> = serde_json::from_slice(&bytes).map_err(|_| conflict())?;
    if content_digest(&frozen.payload)? != frozen.digest {
        return Err(conflict());
    }
    Ok(Some(frozen.payload))
}
fn persist<T: Serialize + DeserializeOwned>(path: &Path, value: &T) -> Result<()> {
    let digest = content_digest(value)?;
    if let Some(existing) = read::<T>(path)? {
        if content_digest(&existing)? != digest {
            return Err(conflict());
        }
        return Ok(());
    }
    let bytes = serde_json::to_vec(&Frozen {
        digest,
        payload: value,
    })
    .map_err(unavailable)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(conflict());
    }
    let dir = path.parent().ok_or_else(conflict)?;
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(unavailable)?;
    file.write_all(&bytes).map_err(unavailable)?;
    file.as_file().sync_all().map_err(unavailable)?;
    nofy_fs::durable::persist_new_file(file, path).map_err(unavailable)?;
    nofy_fs::durable::sync_directory(dir).map_err(unavailable)
}

fn make_intent(parent: &Path, request: &FinalizeStandaloneCase) -> Result<FinalizationIntent> {
    if !request.acknowledge_unresolved
        || request.reason.trim().is_empty()
        || request.reason.len() > 4096
    {
        return Err(EvalError::Invalid(
            "explicit acknowledge_unresolved and reason are required".into(),
        ));
    }
    let score =
        admission_intent::lookup_independent_score(parent, &request.evidence, &request.case_id)?
            .ok_or_else(conflict)?;
    let score_digest = content_digest(&score)?;
    if score_digest != request.expected_score_digest {
        return Err(conflict());
    }
    let admission = admission_intent::lookup(parent, &request.evidence)?.ok_or_else(conflict)?;
    let observed = score
        .case_runtime_observation
        .as_ref()
        .ok_or_else(conflict)?;
    let status = observed
        .job_status
        .filter(|s| matches!(s, JobStatus::Waiting | JobStatus::Failed))
        .ok_or_else(conflict)?;
    let record_digest = observed
        .observed_execution_record_digest
        .clone()
        .ok_or_else(conflict)?;
    if observed.state != CaseJobObservationState::Bound
        || observed.scored_execution_record_digest.as_deref() != Some(record_digest.as_str())
    {
        return Err(conflict());
    }
    let binding = RetainedRunBinding {
        run_id: request.evidence.run_id(),
        thread_id: request.evidence.thread_id(),
        effective_release: admission.effective_release.clone(),
        job_sequence: observed.job_sequence.ok_or_else(conflict)?,
        submission_digest: observed
            .job_submission_digest
            .clone()
            .ok_or_else(conflict)?,
        execution_record_digest: record_digest,
        status,
    };
    let action = ManagedAction {
        command_id: format!(
            "case-finalize-{}",
            content_digest(&(
                "nofy-case-finalize/v1",
                &admission,
                &request.case_id,
                &score_digest,
                &binding,
                &request.reason
            ))?
        ),
        run_id: binding.run_id.clone(),
        command: RunCommand::Abandon {
            reason: request.reason.clone(),
            acknowledge_unresolved: true,
        },
    };
    Ok(FinalizationIntent {
        version: 1,
        admission,
        case_id: request.case_id.clone(),
        score_digest,
        binding,
        action,
    })
}
fn receipt_matches(receipt: &CaseFinalizationReceipt, intent: &FinalizationIntent) -> Result<()> {
    let RunCommand::Abandon {
        reason,
        acknowledge_unresolved: true,
    } = &intent.action.command
    else {
        return Err(conflict());
    };
    if receipt.version != 1
        || receipt.evidence != intent.admission.evidence
        || receipt.case_id != intent.case_id
        || receipt.score_digest != intent.score_digest
        || receipt.intent_digest != content_digest(intent)?
        || receipt.abandonment.schema_version != 1
        || receipt.abandonment.command_id != intent.action.command_id
        || receipt.abandonment.run_id != intent.binding.run_id
        || receipt.abandonment.thread_id != intent.binding.thread_id
        || receipt.abandonment.submission_digest != intent.binding.submission_digest
        || receipt.abandonment.reason != *reason
    {
        return Err(conflict());
    }
    Ok(())
}

/// What the immutable parent receipts show, not a live native job read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseFinalizationObservation {
    NoIntentObserved,
    IntentObserved,
    ReceiptObserved,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetainedCaseStatus {
    pub evidence: CaseEvidenceLocation,
    pub case_id: String,
    pub original_score_digest: String,
    pub quality_passed: bool,
    pub native_at_score: Option<super::CaseRuntimeObservation>,
    /// Null means the strict historical case classifier found no block.
    /// It does not attest external settlement or current execution state.
    pub strict_boundary_at_score: Option<crate::CaseBoundaryReason>,
    pub finalization_observation: CaseFinalizationObservation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finalization_receipt: Option<CaseFinalizationReceipt>,
}

/// Read immutable parent receipts without creating or starting anything.
/// A receipt observed here proves the original native action was recorded
/// at finalization, not current settlement or absence of external effects.
pub fn inspect_retained_case(
    parent: &Path,
    authority: &str,
    case_id: &str,
) -> Result<RetainedCaseStatus> {
    let score = admission_intent::export_frozen_case_score(parent, authority, case_id)?;
    let evidence = score.case_evidence.clone().ok_or_else(conflict)?;
    let score_digest = content_digest(&score)?;
    let dir = admission_intent::directory(parent);
    let _dir = nofy_fs::private::verify_private_dir(&dir).map_err(unavailable)?;
    let base = admission_intent::receipt_path(&dir, &evidence)?;
    // Read receipt first: an intent may concurrently be published after
    // this read, but an observed receipt must have a pre-existing intent.
    let receipt = read::<CaseFinalizationReceipt>(&base.with_extension("finalize-receipt"))?;
    let intent = read::<FinalizationIntent>(&base.with_extension("finalize-intent"))?;
    let (observation, command_id) = match (&intent, &receipt) {
        (None, None) => (CaseFinalizationObservation::NoIntentObserved, None),
        (None, Some(_)) => return Err(conflict()),
        (Some(intent), _) => {
            let RunCommand::Abandon {
                reason,
                acknowledge_unresolved: true,
            } = &intent.action.command
            else {
                return Err(conflict());
            };
            let rebuilt = make_intent(
                parent,
                &FinalizeStandaloneCase {
                    evidence: evidence.clone(),
                    case_id: case_id.into(),
                    expected_score_digest: score_digest.clone(),
                    reason: reason.clone(),
                    acknowledge_unresolved: true,
                },
            )?;
            if content_digest(intent)? != content_digest(&rebuilt)? {
                return Err(conflict());
            }
            let observation = if let Some(receipt) = &receipt {
                receipt_matches(receipt, intent)?;
                CaseFinalizationObservation::ReceiptObserved
            } else {
                CaseFinalizationObservation::IntentObserved
            };
            (observation, Some(intent.action.command_id.clone()))
        }
    };
    Ok(RetainedCaseStatus {
        evidence,
        case_id: case_id.into(),
        original_score_digest: score_digest,
        quality_passed: score.passed,
        strict_boundary_at_score: crate::CaseContinuationBlock::assess(
            Some(crate::CaseContinuationPolicy::RequireObservedClosure),
            "independent",
            &score,
        )
        .map(|block| block.reason),
        native_at_score: score.case_runtime_observation,
        finalization_observation: observation,
        command_id,
        finalization_receipt: receipt,
    })
}

/// Operator API. Parent score and authority guards encompass frozen intent,
/// native command receipt and finalization receipt. Retrying the same exact
/// request reuses the command ID, including after an uncertain process exit.
/// A different reason, input or score cannot replace the original intent.
pub async fn finalize_standalone_case(
    parent: &Path,
    provider: &dyn CaseHostProvider,
    request: FinalizeStandaloneCase,
) -> Result<FinalizedStandaloneCase> {
    provider.validate_profile(&request.evidence.profile)?;
    let parent = parent.to_owned();
    let (lock, intent, receipt_path, replay) = tokio::task::spawn_blocking(move || {
        let _parent = nofy_fs::private::verify_private_dir(&parent).map_err(unavailable)?;
        // Do not seed a missing authority for administration.
        let dir = admission_intent::directory(&parent);
        let _dir = nofy_fs::private::verify_private_dir(&dir).map_err(unavailable)?;
        let lock = admission_intent::lock_existing_independent_score(&parent, &request.evidence)?;
        let intent = make_intent(&parent, &request)?;
        let base = admission_intent::receipt_path(&dir, &request.evidence)?;
        let intent_path = base.with_extension("finalize-intent");
        let receipt_path = base.with_extension("finalize-receipt");
        if let Some(receipt) = read::<CaseFinalizationReceipt>(&receipt_path)? {
            let original = read::<FinalizationIntent>(&intent_path)?.ok_or_else(conflict)?;
            if content_digest(&original)? != content_digest(&intent)? {
                return Err(conflict());
            }
            receipt_matches(&receipt, &intent)?;
            return Ok((lock, intent, receipt_path, Some(receipt)));
        }
        persist(&intent_path, &intent)?;
        Ok((lock, intent, receipt_path, None))
    })
    .await
    .map_err(unavailable)??;
    if let Some(receipt) = replay {
        return Ok(FinalizedStandaloneCase {
            receipt,
            replayed: true,
        });
    }
    let native = provider
        .abandon_retained(RetainedCaseAbandonment {
            admission: intent.admission.clone(),
            binding: intent.binding.clone(),
            action: intent.action.clone(),
        })
        .await?;
    let receipt = CaseFinalizationReceipt {
        version: 1,
        evidence: intent.admission.evidence.clone(),
        case_id: intent.case_id.clone(),
        score_digest: intent.score_digest.clone(),
        intent_digest: content_digest(&intent)?,
        abandonment: native,
    };
    receipt_matches(&receipt, &intent)?;
    let receipt = tokio::task::spawn_blocking(move || {
        let _lock = lock;
        persist(&receipt_path, &receipt)?;
        Ok::<_, EvalError>(receipt)
    })
    .await
    .map_err(unavailable)??;
    Ok(FinalizedStandaloneCase {
        receipt,
        replayed: false,
    })
}
