//! Storage-independent execution records and durable history read contract.
//! A read port is a view of one authority, not permission to split its writes.
use crate::{Error, RunOutcome, events::EventHistoryReader, program::RunSnapshot};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord<S = RunSnapshot> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission: Option<String>,
    pub run_id: String,
    pub thread_id: String,
    pub snapshot: S,
    pub composition: String,
    pub status: String,
    pub outcome: Option<RunOutcome>,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_failure: Option<crate::model::ModelFailure>,
}
pub type ExecutionRecord = RunRecord<RunSnapshot>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildRunRecord {
    pub root_run_id: String,
    pub parent_run_id: String,
    pub run_id: String,
    pub thread_id: String,
    pub agent_name: String,
    pub composition: String,
    pub status: String,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow_ref: Option<crate::registry::ModuleRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
}

/// Read committed run snapshots, child lineage and event evidence from the
/// same authority. Host callers enforce authorization before using this port.
#[async_trait::async_trait]
pub trait ExecutionHistoryReader: EventHistoryReader {
    async fn execution_record(&self, run_id: &str) -> Result<Option<ExecutionRecord>, Error>;
    async fn children(&self, root_run_id: &str) -> Result<Vec<ChildRunRecord>, Error>;
}
