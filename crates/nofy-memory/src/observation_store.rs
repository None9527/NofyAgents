//! Canonical persistence boundary for captured observations.

use std::path::PathBuf;

use thiserror::Error;

use crate::atomic_file;
use crate::layout::UnifiedMemoryLayout;
use crate::model::{
    MemoryScope, Observation, ObservationId, ObservationKind, ObservationStatus, OperationId,
};
use crate::state::{StateError, UnifiedState};

#[derive(Debug, Error)]
pub enum ObservationStoreError {
    #[error("observation store I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("observation store state failed: {0}")]
    State(#[from] StateError),
    #[error("observation serialization failed: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Debug, Clone)]
pub struct ObservationStore {
    layout: UnifiedMemoryLayout,
}

impl ObservationStore {
    pub fn new(root: PathBuf) -> Self {
        Self {
            layout: UnifiedMemoryLayout::new(root),
        }
    }

    pub fn persist(
        &self,
        observation: &Observation,
        status: ObservationStatus,
    ) -> Result<PathBuf, ObservationStoreError> {
        if observation.kind == ObservationKind::ExperienceProposal {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "model experience requires committed runtime proof and native retention",
            )
            .into());
        }
        let scope = self.layout.scope(&observation.scope);
        let _scope_write = crate::scope_write_lock::ScopeWriteGuard::acquire(scope.root())?;
        let relative = format!("observations/{}.md", observation.id.as_uuid());
        let path = scope.root().join(&relative);
        let body = format!(
            "<!-- nofy-memory: immutable=true -->\n```json\n{}\n```\n",
            serde_json::to_string_pretty(observation)?
        );
        atomic_file::replace(&path, body.as_bytes())?;
        let state = UnifiedState::open(self.layout.meta_database(), scope.state_database())?;
        state.record_observation_file(observation, &relative)?;
        if status != ObservationStatus::Active {
            state.set_observation_status(observation.id, status, None)?;
        }
        Ok(path)
    }

    pub fn quarantine(
        &self,
        scope: &MemoryScope,
        record_id: Option<&str>,
        reason: &str,
        payload: &str,
        now: i64,
    ) -> Result<(), ObservationStoreError> {
        let scope = self.layout.scope(scope);
        let _scope_write = crate::scope_write_lock::ScopeWriteGuard::acquire(scope.root())?;
        let state = UnifiedState::open(self.layout.meta_database(), scope.state_database())?;
        state.quarantine_capture(record_id, reason, payload, now)?;
        Ok(())
    }

    pub fn record_forget_tombstone(
        &self,
        scope: &MemoryScope,
        operation_id: OperationId,
        target_id: &str,
        previous_hash: &str,
        reason: &str,
    ) -> Result<(), ObservationStoreError> {
        let scope_layout = self.layout.scope(scope);
        let _scope_write = crate::scope_write_lock::ScopeWriteGuard::acquire(scope_layout.root())?;
        let salt = uuid::Uuid::new_v4();
        let salted_previous_hash =
            blake3::hash(format!("{salt}:{target_id}:{previous_hash}").as_bytes())
                .to_hex()
                .to_string();
        let now = chrono::Utc::now().timestamp();
        let state = UnifiedState::open(self.layout.meta_database(), scope_layout.state_database())?;
        state.register_forget_operation(operation_id, target_id, previous_hash, now)?;
        state.record_forget_tombstone(
            target_id,
            &salted_previous_hash,
            reason,
            now,
            now.saturating_add(30 * 24 * 60 * 60),
        )?;
        Ok(())
    }

    pub fn delete_forgotten_observation(
        &self,
        scope: &MemoryScope,
        observation_id: ObservationId,
    ) -> Result<(), ObservationStoreError> {
        const MAX_CHAIN_DEPTH: usize = 4096;
        let scope_layout = self.layout.scope(scope);
        let _scope_write = crate::scope_write_lock::ScopeWriteGuard::acquire(scope_layout.root())?;
        let state = UnifiedState::open(self.layout.meta_database(), scope_layout.state_database())?;
        let obs_dir = scope_layout.observations_directory();

        // Walk the full supersedes chain (both on-disk `supersedes` links and
        // `observation_states.resolved_by` pointers) so forgetting a revised
        // topic purges all superseded historical plaintext observations too.
        let mut queue = std::collections::VecDeque::from([observation_id]);
        let mut visited = std::collections::HashSet::from([observation_id]);
        let mut removed_any = false;

        while let Some(current_id) = queue.pop_front() {
            let path = obs_dir.join(format!("{}.md", current_id.as_uuid()));
            if let Ok(content) = std::fs::read_to_string(&path)
                && let Some(json) = content
                    .split_once("```json\n")
                    .and_then(|(_, tail)| tail.rsplit_once("\n```").map(|(json, _)| json))
                && let Ok(obs) = serde_json::from_str::<Observation>(json)
            {
                for ancestor in obs.supersedes {
                    if visited.len() < MAX_CHAIN_DEPTH && visited.insert(ancestor) {
                        queue.push_back(ancestor);
                    }
                }
            }
            for ancestor in state.observations_superseded_by(current_id)? {
                if visited.len() < MAX_CHAIN_DEPTH && visited.insert(ancestor) {
                    queue.push_back(ancestor);
                }
            }
            match std::fs::remove_file(&path) {
                Ok(()) => removed_any = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            state.finalize_forgotten_observation(current_id)?;
        }
        if removed_any {
            atomic_file::sync_parent_directory(&obs_dir)?;
        }
        Ok(())
    }
}
