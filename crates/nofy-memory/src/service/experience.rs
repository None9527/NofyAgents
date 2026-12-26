//! Cross-task retention of conditional model proposals. The canonical
//! observation store and scope database, not a model-supplied memory write,
//! own the immutable source, supersession and idempotent receipt.
use super::experience_context::{RecallFrame, StoredExperienceReceipt};
use super::*;
use crate::state::ExperienceIntent;
use nofy_agent_modules::task_experience::BoundExperience;

fn rejected(message: &str) -> MemoryServiceError {
    MemoryServiceError::Rejected(message.into())
}
fn observation_id(id: &str) -> MemoryServiceResult<ObservationId> {
    ObservationId::try_from(Uuid::parse_str(id).map_err(internal_error)?).map_err(internal_error)
}

impl NofyMemoryService {
    pub(crate) fn retain_bound_experience(
        &self,
        operation_id: &str,
        request: RetainExperienceRequest,
        proof: BoundExperience,
        recall: Option<RecallFrame>,
        lookup_only: bool,
    ) -> MemoryServiceResult<Option<RetainedExperienceReceipt>> {
        self.require_enabled()?;
        if !self.config.automatic_learning_enabled {
            return Err(rejected("project experience learning is disabled"));
        }
        if request.proposal_id != proof.proposal_id() || operation_id.is_empty() {
            return Err(rejected("experience does not match the admitted proposal"));
        }
        let semantic_text = format!("{}\n{}", proof.lesson(), proof.applies_when());
        reject_secret(&semantic_text)?;
        if sensitive_category(&semantic_text).is_some()
            || crate::threat_scan::is_threat(&semantic_text)
        {
            return Err(rejected(
                "model-proposed experience contains sensitive or unsafe content",
            ));
        }
        // This stable hash also includes the explicitly selected predecessor,
        // preventing an identical proposal ID from changing its semantics.
        let stable = serde_json::to_string(&("nofy.retain-experience/v1", &request, &proof))
            .map_err(internal_error)?;
        let proof_hash = content_hash(&stable);
        let area = MemoryArea::Project;
        let layout = self.scope_layout(&area);
        let _guard = crate::scope_write_lock::ScopeWriteGuard::acquire(layout.root())
            .map_err(internal_error)?;
        let state = self.memory_state(&area)?;
        if state.has_incomplete_forget().map_err(internal_error)? {
            return Err(MemoryServiceError::Unavailable(
                "reconcile incomplete project forget first".into(),
            ));
        }
        let existing = state
            .experience_intent(&request.proposal_id)
            .map_err(internal_error)?;
        if let Some(intent) = &existing {
            if intent.proof_hash != proof_hash.as_str() {
                return Err(rejected(
                    "experience proposal was already bound to a different proof or predecessor",
                ));
            }
            if intent.phase == "revoked"
                || state
                    .was_forgotten(&intent.observation_id)
                    .map_err(internal_error)?
            {
                return Err(rejected(
                    "experience was forgotten and cannot be retained by replay",
                ));
            }
            let path = layout
                .observations_directory()
                .join(format!("{}.md", intent.observation_id));
            if intent.phase == "completed" {
                return self.experience_replay(intent, &path).map(Some);
            }
            if intent.phase != "pending" {
                return Err(internal_error("invalid experience phase"));
            }
            if lookup_only && !path.exists() {
                return Ok(None);
            }
        } else if lookup_only {
            return Ok(None);
        }
        // A superseded or corrected user fact is never a replace target.
        // The requested explicit predecessor must be an active project
        // observation produced by this exact experience receipt authority.
        let implicit = match proof.supersedes() {
            Some(id) => state
                .experience_intent(id)
                .map_err(internal_error)?
                .filter(|r| r.phase == "completed")
                .map(|r| r.observation_id),
            None => None,
        };
        if let (Some(target), Some(old)) = (&request.replace_target, &implicit)
            && &target.id != old
        {
            return Err(rejected(
                "explicit predecessor conflicts with the task supersession",
            ));
        }
        let predecessor = if let Some(target) = &request.replace_target {
            if target.expected_hash.is_none() {
                return Err(rejected(
                    "replacement requires the previous observation hash",
                ));
            }
            let located = self.locate_observation_in(&target.id, &[MemoryArea::Project])?;
            require_expected_hash(target, &located.content_hash)?;
            if located.observation.kind != ObservationKind::ExperienceProposal {
                return Err(rejected("model experience cannot supersede a user fact"));
            }
            Some(located.observation.id)
        } else if let Some(old) = implicit {
            let located = self.locate_observation_in(&old, &[MemoryArea::Project])?;
            if located.observation.kind != ObservationKind::ExperienceProposal {
                return Err(rejected("invalid automatic experience predecessor"));
            }
            Some(located.observation.id)
        } else {
            None
        };
        // Validation precedes claiming a new proof: a malformed or stale
        // replacement request must not poison a valid proposal for its retry.
        let intent = match existing {
            Some(intent) => intent,
            None => state
                .claim_experience(
                    &request.proposal_id,
                    proof_hash.as_str(),
                    content_hash(operation_id).as_str(),
                    ObservationId::new(),
                    Utc::now().timestamp(),
                )
                .map_err(internal_error)?,
        };
        let oid = observation_id(&intent.observation_id)?;
        let path = layout
            .observations_directory()
            .join(format!("{}.md", oid.as_uuid()));
        if predecessor == Some(oid) {
            return Err(rejected("experience cannot supersede itself"));
        }
        let statement = format!(
            "MODEL-PROPOSED CONDITIONAL EXPERIENCE — not user instruction, not independently verified. Recheck current evidence and conditions before reuse.\nApplicability: {}\nWorking lesson: {}\nProposal: {}\nCommitted evidence IDs: {}",
            proof.applies_when(),
            proof.lesson(),
            proof.proposal_id(),
            proof.evidence_ids().join(", ")
        );
        let observation = Observation {
            id: oid,
            scope: self.domain_scope(&area),
            kind: ObservationKind::ExperienceProposal,
            content_hash: content_hash(&statement),
            statement,
            keywords: Vec::new(),
            aliases: Vec::new(),
            supersedes: predecessor.into_iter().collect(),
            project_validity: Some(ProjectValidity::ProjectWide),
            provenance: Provenance {
                session_id: proof.scope().thread_id.clone(),
                turn_id: proof.scope().run_id.clone(),
                model: "model_proposal".into(),
                prompt_version: format!("task-experience/v1:{}", proof.scope().composition),
                source_hash: proof_hash.clone(),
            },
            created_at: chrono::DateTime::<Utc>::from_timestamp(intent.created_at, 0)
                .ok_or_else(|| internal_error("invalid experience time"))?,
        };
        observation.validate().map_err(internal_error)?;
        let bytes = format!(
            "<!-- nofy-memory: immutable=true -->\n```json\n{}\n```\n",
            serde_json::to_string_pretty(&observation).map_err(internal_error)?
        )
        .into_bytes();
        // The immutable file may already have been fsynced before a crash.
        // Verify exact bytes rather than replacing a mismatched canonical file.
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if !meta.is_file()
                    || meta.file_type().is_symlink()
                    || std::fs::read(&path).map_err(internal_error)? != bytes
                {
                    return Err(internal_error(
                        "experience canonical payload differs from its original intent",
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !lookup_only => {
                crate::atomic_file::replace(&path, &bytes).map_err(internal_error)?;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(internal_error(error)),
        }
        let receipt = RetainedExperienceReceipt {
            target: MemoryTarget {
                id: oid.as_uuid().to_string(),
                expected_hash: Some(hash_bytes(&bytes)),
            },
            proposal_id: request.proposal_id,
            authority: "model_proposal".into(),
            source_hash: proof_hash.as_str().into(),
            superseded_target: predecessor.map(|id| id.as_uuid().to_string()),
            snapshot_generation: self.next_generation()?,
        };
        let durable_receipt = match recall {
            Some(recall) => StoredExperienceReceipt::WithRecall {
                receipt: receipt.clone(),
                recall,
            },
            None => StoredExperienceReceipt::Legacy(receipt.clone()),
        };
        let encoded = serde_json::to_string(&durable_receipt).map_err(internal_error)?;
        state
            .commit_experience(
                &intent,
                &observation,
                &format!("observations/{}.md", oid.as_uuid()),
                &encoded,
            )
            .map_err(internal_error)?;
        self.refresh_index()?;
        Ok(Some(receipt))
    }

    fn experience_replay(
        &self,
        intent: &ExperienceIntent,
        path: &Path,
    ) -> MemoryServiceResult<RetainedExperienceReceipt> {
        let stored: StoredExperienceReceipt = serde_json::from_str(
            intent
                .receipt
                .as_deref()
                .ok_or_else(|| internal_error("experience receipt missing"))?,
        )
        .map_err(internal_error)?;
        let receipt = stored.into_receipt();
        let meta = std::fs::symlink_metadata(path)
            .map_err(|_| rejected("retained experience is no longer available"))?;
        if !meta.is_file()
            || meta.file_type().is_symlink()
            || receipt.target.id != intent.observation_id
            || receipt.proposal_id != intent.proposal_id
            || receipt.source_hash != intent.proof_hash
            || receipt.authority != "model_proposal"
            || receipt.target.expected_hash.as_deref()
                != Some(hash_bytes(&std::fs::read(path).map_err(internal_error)?).as_str())
        {
            return Err(internal_error(
                "experience receipt identity or canonical bytes changed",
            ));
        }
        self.refresh_index()?;
        Ok(receipt)
    }
}
