use super::*;

impl<A: RuntimeAuthority> TreeObserver<A> {
    pub(super) async fn observe_control(
        &self,
        parent: &RunContext,
        record: crate::composition::ControlNodeRecord,
    ) -> Result<(), Error> {
        if record.context.run_id == parent.run_id {
            return Err(Error::Checkpoint(
                "control node cannot be its own parent".into(),
            ));
        }
        let value = ChildRunRecord {
            root_run_id: self.identity.run_id.clone(),
            parent_run_id: parent.run_id.clone(),
            run_id: record.context.run_id,
            thread_id: record.context.thread_id,
            agent_name: record.label,
            composition: record.composition,
            status: record.status,
            error: record.error,
            kind: Some(record.kind),
            checkpoint_key: Some(record.checkpoint_key),
            workflow_ref: Some(record.reference),
            node_id: Some(record.node_id),
        };
        crate::runtime_contract::RunLifecycle::record_control_node(
            &self.store,
            &self.identity.lease,
            value,
        )
        .await
    }
}
