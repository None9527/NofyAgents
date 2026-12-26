//! Experience receipt authority in the existing canonical scope database.
use super::*;

#[derive(Clone, Debug)]
pub(crate) struct ExperienceIntent {
    pub proposal_id: String,
    pub proof_hash: String,
    pub observation_id: String,
    pub created_at: i64,
    pub phase: String,
    pub receipt: Option<String>,
}
fn invalid(msg: &str) -> StateError {
    StateError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, msg))
}

impl UnifiedState {
    pub(crate) fn experience_intent(
        &self,
        proposal: &str,
    ) -> Result<Option<ExperienceIntent>, StateError> {
        Ok(self.scope.query_row(
            "SELECT proposal_id,proof_hash,observation_id,created_at,phase,receipt FROM task_experience_receipts_v1 WHERE proposal_id=?1",
            [proposal],|r|Ok(ExperienceIntent{proposal_id:r.get(0)?,proof_hash:r.get(1)?,observation_id:r.get(2)?,created_at:r.get(3)?,phase:r.get(4)?,receipt:r.get(5)?})
        ).optional()?)
    }
    pub(crate) fn completed_experience_by_observation(
        &self,
        id: &str,
    ) -> Result<Option<ExperienceIntent>, StateError> {
        Ok(self.scope.query_row(
            "SELECT proposal_id,proof_hash,observation_id,created_at,phase,receipt FROM task_experience_receipts_v1 WHERE observation_id=?1 AND phase='completed'",
            [id],|r|Ok(ExperienceIntent{proposal_id:r.get(0)?,proof_hash:r.get(1)?,observation_id:r.get(2)?,created_at:r.get(3)?,phase:r.get(4)?,receipt:r.get(5)?})
        ).optional()?)
    }
    pub(crate) fn claim_experience(
        &self,
        proposal: &str,
        proof: &str,
        operation_hash: &str,
        new_id: ObservationId,
        now: i64,
    ) -> Result<ExperienceIntent, StateError> {
        self.scope.execute("INSERT OR IGNORE INTO task_experience_receipts_v1
            (proposal_id,proof_hash,observation_id,first_operation_hash,created_at,phase) VALUES (?1,?2,?3,?4,?5,'pending')",
            params![proposal,proof,new_id.as_uuid().to_string(),operation_hash,now])?;
        self.experience_intent(proposal)?
            .ok_or_else(|| invalid("experience claim disappeared"))
    }
    /// This single scope transaction exposes the new observation, retires only
    /// its previously validated model-proposal predecessor, and commits receipt.
    /// Canonical immutable observation bytes were written/fsynced beforehand.
    pub(crate) fn commit_experience(
        &self,
        intent: &ExperienceIntent,
        observation: &Observation,
        relative: &str,
        receipt: &str,
    ) -> Result<(), StateError> {
        use crate::model::ObservationKind;
        observation.validate().map_err(|e| {
            StateError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, e))
        })?;
        let id = observation.id.as_uuid().to_string();
        if observation.kind != ObservationKind::ExperienceProposal || id != intent.observation_id {
            return Err(invalid("experience observation identity changed"));
        }
        let tx = self.scope.unchecked_transaction()?;
        let frame:(String,String,String)=tx.query_row("SELECT proof_hash,observation_id,phase FROM task_experience_receipts_v1 WHERE proposal_id=?1",[&intent.proposal_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        if frame != (intent.proof_hash.clone(), id.clone(), "pending".into()) {
            return Err(invalid(
                "experience receipt is not the original pending intent",
            ));
        }
        let now = observation.created_at.timestamp();
        tx.execute("INSERT INTO files(id,path,kind,content_hash,immutable,created_at,updated_at) VALUES(?1,?2,'observation',?3,1,?4,?4)",
            params![id,relative,observation.content_hash.as_str(),now])?;
        tx.execute("INSERT INTO observation_states(observation_id,file_id,status,resolved_by,updated_at) VALUES(?1,?1,'active',NULL,?2)",params![id,now])?;
        for previous in &observation.supersedes {
            let previous = previous.as_uuid().to_string();
            // The predecessor must be a committed experience receipt, not
            // an explicit user fact or ordinary observation.
            let count = tx.execute("UPDATE observation_states SET status='superseded',resolved_by=?2,updated_at=?3
                WHERE observation_id=?1 AND status='active' AND EXISTS(SELECT 1 FROM task_experience_receipts_v1 WHERE observation_id=?1 AND phase='completed')",
                params![previous,id,now])?;
            if count != 1 {
                return Err(invalid(
                    "experience predecessor is not an active retained proposal",
                ));
            }
        }
        let updated = tx.execute("UPDATE task_experience_receipts_v1 SET phase='completed',receipt=?2 WHERE proposal_id=?1 AND phase='pending'",
            params![intent.proposal_id,receipt])?;
        if updated != 1 {
            return Err(invalid("experience receipt was not committed"));
        }
        tx.commit()?;
        Ok(())
    }
}
