//! Native Hook recovery tickets are advisory; acceptance rechecks every
//! original identity/revision and commits operator evidence atomically.
use super::*;
use crate::{
    governance::{BudgetCost, BudgetReceipt},
    hooks::primitive::frame::Resolution,
    hooks::primitive::{
        HookReconciliation, HookRecoveryKind, HookRecoveryPage, HookRecoveryTarget,
        HookRecoveryTicket, HookResolution,
    },
};
impl NetworkRuntimeCore {
    async fn hook_kind(
        &self,
        tx: &mut NativeTransaction<'_>,
        f: &Frame,
        saved: &Saved,
    ) -> Result<Option<HookRecoveryKind>, Error> {
        if saved.resolved {
            return Ok(None);
        }
        if saved.error.is_some() || matches!(saved.decision, Some(HookDecision::Pause { .. })) {
            return Ok(f.result.as_ref().map(|_| HookRecoveryKind::Gate));
        }
        if saved.decision.is_some() {
            return Ok(None);
        }
        if f.result.is_some() {
            return Ok(Some(HookRecoveryKind::Recorded));
        }
        if f.intent.scopes.is_empty() {
            return Ok(Some(HookRecoveryKind::Effect));
        }
        match governance::network::inspect_primitive_in_tx(
            self,
            tx,
            &f.intent.scopes,
            &f.intent.operation,
            &f.intent.fingerprint,
        )
        .await?
        {
            PrimitiveState::Recorded(_) => Ok(Some(HookRecoveryKind::Recorded)),
            PrimitiveState::Uncertain => Ok(Some(HookRecoveryKind::Effect)),
            PrimitiveState::Undispatched => Ok(None),
        }
    }
    pub async fn list_hook_recovery(
        &self,
        root: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<HookRecoveryPage, Error> {
        crate::system::bounded_name(root)?;
        if !(1..=256).contains(&limit) || after.is_some_and(|id| !primitive::digest_id(id)) {
            return Err(invalid("invalid Hook recovery page"));
        }
        let mut tx = self.begin().await?;
        let run = self.read_run(&mut tx, root, false).await?;
        let Some(run) = run else {
            tx.commit().await?;
            return Ok(HookRecoveryPage {
                schema_version: 1,
                targets: vec![],
                next: None,
            });
        };
        let thread = self
            .lock_thread(&mut tx, &run.thread, false)
            .await?
            .ok_or_else(|| invalid("Hook recovery thread missing"))?;
        if thread.active != root || thread.abandoned.is_some() {
            tx.commit().await?;
            return Ok(HookRecoveryPage {
                schema_version: 1,
                targets: vec![],
                next: None,
            });
        }
        let stmt = self.query(
            concat!(
                "SELECT effect_id FROM nofy_runtime_hook_effects_v1 ",
                "WHERE root_hash=$1 AND effect_id>$2 ORDER BY effect_id ",
                "LIMIT $3",
            ),
            concat!(
                "SELECT effect_id FROM nofy_runtime_hook_effects_v1 ",
                "WHERE root_hash=? AND effect_id>? ORDER BY effect_id ",
                "LIMIT ?",
            ),
        );
        let ids = sqlx::query_scalar::<_, String>(stmt)
            .bind(digest_key(root))
            .bind(after.unwrap_or_default())
            .bind((limit + 1) as i64)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        let mut result = vec![];
        let mut next = None;
        let mut bytes = 32768;
        for (idx, id) in ids.into_iter().enumerate() {
            if idx == limit {
                tx.commit().await?;
                return Ok(HookRecoveryPage {
                    schema_version: 1,
                    targets: result,
                    next,
                });
            }
            let (cp, frame) = self
                .load_hook_frame(&mut tx, &id)
                .await?
                .ok_or_else(|| invalid("Hook recovery indexed checkpoint missing"))?;
            if frame.intent.root != root || frame.intent.root_composition != run.record.composition
            {
                return Err(invalid("Hook recovery root changed"));
            }
            let (outer, saved) = self.hook_outer(&mut tx, &frame.intent).await?;
            if self
                .hook_source_matches(&mut tx, &frame.intent, &saved.event)
                .await?
                && let Some(kind) = self.hook_kind(&mut tx, &frame, &saved).await?
            {
                let target = HookRecoveryTarget {
                    ticket: HookRecoveryTicket {
                        id: frame.intent.id.clone(),
                        effect_revision: cp.revision,
                        hook_revision: outer.revision,
                        intent_digest: content_digest(&frame.intent)?,
                        kind,
                    },
                    event: saved.event,
                    tool: frame.intent.tool,
                };
                let size = encode(&target)?.len();
                if size > 8 * 1024 * 1024 - 32768 {
                    return Err(invalid("Hook recovery target exceeds response limit"));
                }
                if bytes + size > 8 * 1024 * 1024 {
                    tx.commit().await?;
                    return Ok(HookRecoveryPage {
                        schema_version: 1,
                        targets: result,
                        next,
                    });
                }
                bytes += size;
                result.push(target);
            }
            next = Some(id);
        }
        tx.commit().await?;
        Ok(HookRecoveryPage {
            schema_version: 1,
            targets: result,
            next: None,
        })
    }
    async fn verify_hook_ticket(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        ticket: &HookRecoveryTicket,
        cp: &Checkpoint,
        frame: &Frame,
        outer: &Checkpoint,
        saved: &Saved,
    ) -> Result<(), Error> {
        if frame.intent.root != root
            || ticket.effect_revision != cp.revision
            || ticket.hook_revision != outer.revision
            || ticket.intent_digest != content_digest(&frame.intent)?
            || self.hook_kind(tx, frame, saved).await?.as_ref() != Some(&ticket.kind)
            || !self
                .hook_source_matches(tx, &frame.intent, &saved.event)
                .await?
        {
            return Err(invalid(
                "Hook recovery ticket stale or belongs to another source",
            ));
        }
        Ok(())
    }
    pub async fn hook_recovery_target(
        &self,
        root: &str,
        ticket: &HookRecoveryTicket,
    ) -> Result<HookRecoveryTarget, Error> {
        let mut tx = self.begin().await?;
        let run = self
            .read_run(&mut tx, root, false)
            .await?
            .ok_or_else(|| invalid("Hook recovery root missing"))?;
        let thread = self
            .lock_thread(&mut tx, &run.thread, false)
            .await?
            .ok_or_else(|| invalid("Hook recovery thread missing"))?;
        if thread.active != root || thread.abandoned.is_some() {
            return Err(invalid("Hook recovery root not open"));
        }
        let (cp, frame) = self
            .load_hook_frame(&mut tx, &ticket.id)
            .await?
            .ok_or_else(|| invalid("Hook effect intent missing"))?;
        if frame.intent.root_composition != run.record.composition {
            return Err(invalid("Hook root composition changed"));
        }
        let (outer, saved) = self.hook_outer(&mut tx, &frame.intent).await?;
        self.verify_hook_ticket(&mut tx, root, ticket, &cp, &frame, &outer, &saved)
            .await?;
        let result = HookRecoveryTarget {
            ticket: ticket.clone(),
            event: saved.event,
            tool: frame.intent.tool,
        };
        tx.commit().await?;
        Ok(result)
    }
    async fn accepted_hook_resolution(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        composition: &str,
        command: &str,
        receipt: &HookReconciliation,
    ) -> Result<bool, Error> {
        let Some(cp) = self
            .hook_checkpoint(tx, &frame::command_key(root, command))
            .await?
        else {
            return Ok(false);
        };
        let old: Resolution = serde_json::from_value(cp.state.data)
            .map_err(|_| invalid("Hook command receipt encoding"))?;
        if cp.composition != composition
            || old.root != root
            || old.command != command
            || old.receipt != *receipt
        {
            return Err(invalid("Hook recovery command receipt cannot change"));
        }
        Ok(true)
    }
    pub async fn hook_evidence_accepted(
        &self,
        root: &str,
        command: &str,
        receipt: &HookReconciliation,
    ) -> Result<bool, Error> {
        let mut tx = self.begin().await?;
        let run = self
            .read_run(&mut tx, root, false)
            .await?
            .ok_or_else(|| invalid("Hook recovery root missing"))?;
        let result = self
            .accepted_hook_resolution(&mut tx, root, &run.record.composition, command, receipt)
            .await?;
        tx.commit().await?;
        Ok(result)
    }
    pub async fn accept_hook_evidence(
        &self,
        lease: &Lease,
        root: &str,
        composition: &str,
        command: &str,
        receipt: HookReconciliation,
    ) -> Result<(), Error> {
        receipt.validate()?;
        crate::system::bounded_name(command)?;
        let mut tx = self.begin().await?;
        self.check_lease(&mut tx, lease).await?;
        // Already committed original receipts remain readable by their own
        // thread even if a later turn owns it; they cannot redispatch.
        let run = self
            .read_run(&mut tx, root, false)
            .await?
            .ok_or_else(|| invalid("Hook recovery root missing"))?;
        if run.thread != lease.key() || run.record.composition != composition {
            return Err(invalid("Hook recovery root lease/composition changed"));
        }
        self.lock_thread(&mut tx, lease.key(), false)
            .await?
            .ok_or_else(|| invalid("Hook recovery thread missing"))?;
        if self
            .accepted_hook_resolution(&mut tx, root, composition, command, &receipt)
            .await?
        {
            self.check_lease(&mut tx, lease).await?;
            return tx.commit().await;
        }
        self.check_hook_root(&mut tx, lease, root, composition)
            .await?;
        let (cp, mut frame) = self
            .load_hook_frame(&mut tx, &receipt.ticket.id)
            .await?
            .ok_or_else(|| invalid("Hook effect intent missing"))?;
        if frame.intent.root_composition != composition {
            return Err(invalid("Hook recovery root composition changed"));
        }
        self.validate_hook_access(&mut tx, lease, &frame.intent)
            .await?;
        let (mut outer, mut saved) = self.hook_outer(&mut tx, &frame.intent).await?;
        self.verify_hook_ticket(&mut tx, root, &receipt.ticket, &cp, &frame, &outer, &saved)
            .await?;
        let intent = &frame.intent;
        let now = u64::try_from(self.now(&mut tx).await?)
            .map_err(|_| invalid("negative database time"))?;
        match receipt.ticket.kind {
            HookRecoveryKind::Gate => {
                let HookResolution::Decision { decision } = &receipt.resolution else {
                    return Err(invalid("Hook gate requires final decision"));
                };
                if matches!(decision, HookDecision::Pause { .. }) {
                    return Err(invalid("Hook gate must settle"));
                }
                primitive::check_decision(&intent.declaration, decision)?;
                saved.decision = Some(decision.clone());
                saved.error = None;
                saved.resolved = true;
                outer.state.data =
                    serde_json::to_value(&saved).map_err(|_| invalid("Hook gate encoding"))?;
            }
            HookRecoveryKind::Recorded => {
                if !matches!(receipt.resolution, HookResolution::Recorded) {
                    return Err(invalid("recorded Hook result cannot be replaced"));
                }
                let result = if let Some(result) = frame.result.clone() {
                    result
                } else {
                    let PrimitiveState::Recorded(recorded) =
                        governance::network::inspect_primitive_in_tx(
                            self,
                            &mut tx,
                            &intent.scopes,
                            &intent.operation,
                            &intent.fingerprint,
                        )
                        .await?
                    else {
                        return Err(invalid("original Hook receipt disappeared"));
                    };
                    governance::network::settle_primitive_in_tx(
                        self,
                        &mut tx,
                        &intent.scopes,
                        &intent.operation,
                        &intent.fingerprint,
                        &recorded,
                        false,
                        now,
                    )
                    .await?;
                    recorded.value
                };
                frame::finish_outer(&mut outer, &mut saved, intent, &result)?;
                frame.result = Some(result);
            }
            HookRecoveryKind::Effect => {
                let result = frame::result_value(intent, &receipt.resolution)?;
                if !intent.scopes.is_empty() {
                    let recorded = BudgetReceipt {
                        used: BudgetCost {
                            tool_calls: 1,
                            ..Default::default()
                        },
                        value: result.clone(),
                    };
                    governance::network::settle_primitive_in_tx(
                        self,
                        &mut tx,
                        &intent.scopes,
                        &intent.operation,
                        &intent.fingerprint,
                        &recorded,
                        true,
                        now,
                    )
                    .await?;
                }
                frame::finish_outer(&mut outer, &mut saved, intent, &result)?;
                frame.result = Some(result);
            }
        }
        self.save_hook_checkpoint(
            &mut tx,
            &frame.intent.journal_key,
            Some(outer.revision),
            outer,
        )
        .await?;
        frame.reconciliation = Some(command.into());
        self.store_hook_frame(&mut tx, Some(cp.revision), &frame)
            .await?;
        let value = Resolution {
            root: root.into(),
            command: command.into(),
            receipt,
        };
        let cp = Checkpoint {
            version: 1,
            revision: 0,
            composition: composition.into(),
            state: crate::RunState {
                data: serde_json::to_value(value)
                    .map_err(|_| invalid("Hook recovery command encoding"))?,
                ..Default::default()
            },
        };
        self.save_hook_checkpoint(&mut tx, &frame::command_key(root, command), None, cp)
            .await?;
        self.check_lease(&mut tx, lease).await?;
        tx.commit().await
    }
}
