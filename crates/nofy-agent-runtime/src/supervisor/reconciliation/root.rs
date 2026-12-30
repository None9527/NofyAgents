//! Root evidence uses the same immutable receipt journal and native primitive
//! boundary as descendant evidence. It never dispatches the external effect.
use super::*;
#[cfg(all(test, feature = "sqlite"))]
mod tests;

pub use crate::runtime_contract::{RootRecoveryTarget, RootToolReconciliation};

impl<A: RuntimeAuthority> RunSupervisor<A> {
    pub(in crate::supervisor) async fn accept_root_tool_reconciliation_leased(
        &self,
        compiled: &ExecutionPlan,
        context: &RunContext,
        receipt: RootToolReconciliation,
        lease: &Lease,
    ) -> Result<(), Error> {
        self.store
            .accept_tool_evidence(
                lease,
                identity(compiled, context),
                ToolEvidence::Root(receipt),
            )
            .await
    }
}

#[cfg(feature = "sqlite")]
impl SqliteStore {
    /// Advisory root call only. The action rechecks owner, snapshot and complete
    /// operation under the root lease; resumable controllers reject evidence.
    pub async fn root_recovery_target(
        &self,
        root: &str,
    ) -> Result<Option<RootRecoveryTarget>, Error> {
        crate::system::bounded_name(root)?;
        let root = root.to_owned();
        self.read_transaction(move |tx| {
            // One field per SELECT column, in column order.
            struct RootRow {
                thread_id: String,
                revision: u64,
                call: Option<String>,
                front: Option<String>,
                owner: Option<String>,
                epoch: u64,
                composition: bool,
                version: u32,
                history_head: bool,
                catalog_head: Option<String>,
                key: String,
                physical_composition: String,
            }
            let row = tx.query_row(
                "SELECT json_extract(r.payload,'$.thread_id'),p.revision,json_extract(p.payload,'$.state.in_flight'),json_extract(p.payload,'$.state.pending_tools[0]'),json_extract(p.payload,'$.state.execution_run_id'),COALESCE(json_extract(p.payload,'$.state.model_sequence'),0),json_extract(p.payload,'$.composition')=json_extract(r.payload,'$.composition'),json_extract(p.payload,'$.version'),COALESCE(json_type(p.payload,'$.history_head')='object',0),json_extract(p.payload,'$.history_catalog_head'),p.key,json_extract(p.payload,'$.composition')
                FROM agent_runtime_runs r JOIN agent_runtime_threads t ON t.key=r.thread_key AND t.active_run=r.id JOIN agent_runtime_checkpoints p ON p.key=r.thread_key WHERE r.id=?1",[&root],
                |r| Ok(RootRow {
                    thread_id: r.get(0)?,
                    revision: r.get(1)?,
                    call: r.get(2)?,
                    front: r.get(3)?,
                    owner: r.get(4)?,
                    epoch: r.get(5)?,
                    composition: r.get(6)?,
                    version: r.get(7)?,
                    history_head: r.get(8)?,
                    catalog_head: r.get(9)?,
                    key:r.get(10)?,
                    physical_composition:r.get(11)?,
                })).optional().map_err(db_error)?;
            let Some(RootRow { thread_id, revision, call, front, owner, epoch, composition, version,history_head,catalog_head,key,physical_composition }) = row else {return Ok(None)};
            if owner.as_deref() != Some(&root) || !composition || !matches!((version,history_head,catalog_head.is_some()),(1,false,false)|(2,true,false)|(3,false,true)) {return Err(Error::Checkpoint("root recovery checkpoint identity changed".into()));}
            if let Some(raw) = catalog_head {
                let head = serde_json::from_str(&raw).map_err(db_error)?;
                crate::durable::history_catalog::require_marked(tx)?;
                crate::durable::history_catalog::verify_root(tx,&key,revision,&physical_composition,&head)?;
            }
            let Some(call) = call else {return Ok(None)};
            let call:ToolCall = serde_json::from_str(&call).map_err(db_error)?;
            let front:Option<ToolCall> = front.map(|s|serde_json::from_str(&s).map_err(db_error)).transpose()?;
            if front.as_ref() != Some(&call) {return Err(Error::Checkpoint("root recovery intent is not its pending operation".into()));}
            let target = RootRecoveryTarget {run_id:root,thread_id,checkpoint_revision:revision,model_sequence:epoch,call};
            if serde_json::to_vec(&target).map_err(db_error)?.len() > 8 * 1024 * 1024 {return Err(Error::Checkpoint("root recovery target exceeds response limit".into()));}
            Ok(Some(target))
        }).await
    }
}
