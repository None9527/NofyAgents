//! Bounded advisory recovery views. Project metadata inside SQLite rather than
//! materializing every child's full configuration and transcript in memory.
#[cfg(feature = "sqlite")]
use super::*;
#[cfg(all(test, feature = "sqlite"))]
mod tests;

pub use crate::runtime_contract::{ChildRecoveryPage, ChildRecoveryTarget};

#[cfg(feature = "sqlite")]
impl SqliteStore {
    /// A view can change before an operator responds. Acceptance still verifies
    /// the full call, epoch and original child/root proof under the root lease.
    pub async fn child_recovery_targets(
        &self,
        root: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<ChildRecoveryPage, Error> {
        if root.trim().is_empty()
            || root.len() > 4096
            || after.is_some_and(|s| s.len() > 4096)
            || !(1..=256).contains(&limit)
        {
            return Err(Error::Composition(
                "invalid child recovery page identity or limit".into(),
            ));
        }
        let root = root.to_owned();
        let after = after
            .map(|id| crate::supervisor::child_key(&root, id))
            .unwrap_or_default();
        self.read_transaction(move |tx| {
            let mut statement = tx.prepare("SELECT
                json_extract(c.payload,'$.root_run_id'),json_extract(c.payload,'$.run_id'),json_extract(c.payload,'$.thread_id'),
                COALESCE(json_extract(c.payload,'$.kind'),'agent'),p.revision,json_extract(p.payload,'$.version'),
                json_extract(p.payload,'$.composition')=json_extract(c.payload,'$.composition'),
                json_extract(p.payload,'$.state.execution_run_id'),COALESCE(json_extract(p.payload,'$.state.model_sequence'),0),
                json_extract(p.payload,'$.state.in_flight'),json_extract(p.payload,'$.state.pending_tools[0]'),COALESCE(json_type(p.payload,'$.history_head')='object',0),json_extract(p.payload,'$.history_catalog_head'),p.key,json_extract(p.payload,'$.composition')
                FROM agent_runtime_children c LEFT JOIN agent_runtime_checkpoints p ON p.key=COALESCE(
                    json_extract(c.payload,'$.checkpoint_key'),printf('%d:%s%s',
                        length(CAST(json_extract(c.payload,'$.agent_name') AS BLOB)),json_extract(c.payload,'$.agent_name'),json_extract(c.payload,'$.thread_id')))
                WHERE c.root_id = ?1 AND c.mode = 'attached' AND c.key > ?2 AND COALESCE(json_extract(c.payload, '$.kind'), 'agent') IN ('agent', 'tool_program')
                ORDER BY c.key LIMIT ?3").map_err(db_error)?;
            let mut rows = statement.query(params![root,after,limit+1]).map_err(db_error)?;
            let mut targets = Vec::new();
            let mut last = None;
            // Reserve the envelope, separators and an escaped 4096-byte cursor.
            let mut bytes = 32 * 1024;
            let mut consumed = 0;
            while let Some(row) = rows.next().map_err(db_error)? {
                if consumed == limit { return Ok(ChildRecoveryPage {schema_version:1,targets,next:last}); }
                let root_id: String = row.get(0).map_err(db_error)?;
                let run: String = row.get(1).map_err(db_error)?;
                if root_id != root { return Err(Error::Checkpoint("child recovery root metadata changed".into())); }
                let revision: Option<u64> = row.get(4).map_err(db_error)?;
                if let Some(revision) = revision {
                    let version: Option<u32> = row.get(5).map_err(db_error)?;
                    let matches: Option<bool> = row.get(6).map_err(db_error)?;
                    let owner: Option<String> = row.get(7).map_err(db_error)?;
                    // Advisory metadata checks the physical envelope and current
                    // v3 root identity without reading archived message bytes.
                    let history_head: bool = row.get(11).map_err(db_error)?;
                    let catalog_head: Option<String> = row.get(12).map_err(db_error)?;
                    if !matches!((version, history_head, catalog_head.is_some()), (Some(1), false, false) | (Some(2), true, false) | (Some(3), false, true)) || matches != Some(true) || owner.as_ref().is_some_and(|id| id != &run) {
                        return Err(Error::Checkpoint("child recovery checkpoint identity changed".into()));
                    }
                    if let Some(raw) = catalog_head {
                        let head = serde_json::from_str(&raw).map_err(db_error)?;
                        let key: String = row.get(13).map_err(db_error)?;
                        let composition: String = row.get(14).map_err(db_error)?;
                        crate::durable::history_catalog::require_marked(tx)?;
                        crate::durable::history_catalog::verify_root(tx,&key,revision,&composition,&head)?;
                    }
                    let call: Option<String> = row.get(9).map_err(db_error)?;
                    if let Some(call) = call {
                        let call: ToolCall = serde_json::from_str(&call).map_err(db_error)?;
                        let front: Option<String> = row.get(10).map_err(db_error)?;
                        let front: Option<ToolCall> = front.map(|s|serde_json::from_str(&s).map_err(db_error)).transpose()?;
                        if front.as_ref() != Some(&call) { return Err(Error::Checkpoint("child recovery intent is not its pending operation".into())); }
                        let target = ChildRecoveryTarget {
                            root_run_id:root.clone(),run_id:run.clone(),thread_id:row.get(2).map_err(db_error)?,kind:row.get(3).map_err(db_error)?,
                            checkpoint_revision:revision,model_sequence:row.get(8).map_err(db_error)?,call,
                        };
                        let size = serde_json::to_vec(&target).map_err(db_error)?.len();
                        if size > 8 * 1024 * 1024 - 32 * 1024 {return Err(Error::Checkpoint("child recovery target exceeds response limit".into()));}
                        if bytes + size > 8 * 1024 * 1024 {return Ok(ChildRecoveryPage {schema_version:1,targets,next:last});}
                        bytes += size;
                        targets.push(target);
                    }
                }
                consumed += 1;
                last = Some(run);
            }
            Ok(ChildRecoveryPage {schema_version:1,targets,next:None})
        }).await
    }
}
