//! SQLite pre-publication media rows use the original Runtime authority.
//! There is no separate side database or Agent-facing lookup by digest.
use super::*;
use crate::media::{
    MediaInventoryEntry, MediaInventoryPage, MediaInventoryRequest, MediaStage, MediaStageCatalog,
    MediaStageCommand, MediaStageTicket,
};
use async_trait::async_trait;

pub(super) fn install(db: &Connection) -> Result<(), Error> {
    db.execute_batch(
        "CREATE TABLE agent_runtime_media_objects(
            incarnation TEXT PRIMARY KEY NOT NULL,
            reference_id TEXT NOT NULL UNIQUE,
            digest TEXT NOT NULL,
            payload TEXT NOT NULL
        );",
    )
    .map_err(db_error)?;
    probe(db)
}

pub(super) fn probe(db: &Connection) -> Result<(), Error> {
    db.prepare(
        "SELECT incarnation,reference_id,digest,payload FROM agent_runtime_media_objects LIMIT 0",
    )
    .map_err(db_error)?;
    Ok(())
}

// A still-open pre-v6 SQLite executable must not bypass the new
// post-permit admission checks. Direct database administration is not a
// supported writer. The marker and these guards are installed atomically.
const RECLAMATION_GUARDED: &[&str] = &[
    "agent_runtime_checkpoints",
    "agent_runtime_session_ops",
    "agent_runtime_media_objects",
    "agent_runtime_history_blobs_v1",
    "agent_runtime_runs",
    "agent_runtime_commands",
    "agent_runtime_events",
    "agent_runtime_reconciliations",
];

fn reclamation_guard(table: &str, operation: &str) -> (String, String) {
    let name = format!("{table}_media_v6_{}", operation.to_ascii_lowercase());
    let sql = format!(
        "CREATE TRIGGER {name} BEFORE {operation} ON {table} BEGIN SELECT CASE WHEN nofy_media_reclamation_protocol_v6() != 6 THEN RAISE(ABORT,'media reclamation writer protocol') END; END"
    );
    (name, sql)
}

fn install_reclamation_guards(tx: &Transaction<'_>) -> Result<(), Error> {
    for table in RECLAMATION_GUARDED {
        for op in ["INSERT", "UPDATE", "DELETE"] {
            let (_, sql) = reclamation_guard(table, op);
            tx.execute_batch(&sql).map_err(db_error)?;
        }
    }
    probe_reclamation_guards(tx)
}

pub(super) fn probe_reclamation_guards(db: &Connection) -> Result<(), Error> {
    for table in RECLAMATION_GUARDED {
        for op in ["INSERT", "UPDATE", "DELETE"] {
            let (name, expected) = reclamation_guard(table, op);
            let sql: Option<String> = db
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type='trigger' AND name=?1",
                    [&name],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db_error)?;
            if sql.as_deref() != Some(expected.as_str()) {
                return Err(db_error(
                    "media reclamation writer guard missing or changed",
                ));
            }
        }
    }
    Ok(())
}

fn existing(tx: &Transaction<'_>, ticket: &MediaStageTicket) -> Result<Option<MediaStage>, Error> {
    let record: Option<(String, String, String)> = tx
        .query_row(
            "SELECT reference_id,digest,payload FROM agent_runtime_media_objects WHERE incarnation=?1",
            [ticket.incarnation().as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(db_error)?;
    record
        .map(|(reference_id, digest, payload)| {
            let stage: MediaStage = serde_json::from_str(&payload).map_err(db_error)?;
            if crate::system::content_digest(&stage)? != digest
                || reference_id != ticket.reference_id()
            {
                return Err(db_error("media stage record digest changed"));
            }
            stage.validate_for(ticket)?;
            Ok(stage)
        })
        .transpose()
}

/// Called only by the original job admission transaction (including replay).
/// No reference is reachable if the job insert or any later admission step
/// rolls back. No scan/table access when the job contains no media.
pub(crate) fn publish_job_media(
    tx: &Transaction<'_>,
    submission: &crate::runtime_contract::ProgramSubmission,
    allow_publish: bool,
) -> Result<(), Error> {
    publish_media_sources(
        tx,
        crate::media::job_media_references(submission)?,
        allow_publish,
    )
}

pub(crate) fn publish_media_sources(
    tx: &Transaction<'_>,
    references: Vec<(
        crate::media::MediaSourceOrigin,
        &crate::media::MediaReference,
    )>,
    allow_publish: bool,
) -> Result<(), Error> {
    if references.is_empty() {
        return Ok(());
    }
    let authority: String = tx
        .query_row("SELECT nofy_lease_authority()", [], |row| row.get(0))
        .map_err(db_error)?;
    for (origin, reference) in references {
        let original = crate::durable::media_read::source_stage(tx, reference.id())?;
        let published =
            original
                .clone()
                .publish_source(&authority, &origin, reference, allow_publish)?;
        update_stage(tx, &original, &published)?;
    }
    Ok(())
}

fn update_stage(tx: &Transaction<'_>, prior: &MediaStage, next: &MediaStage) -> Result<(), Error> {
    if prior == next {
        return Ok(());
    }
    const UPDATE: &str = "UPDATE agent_runtime_media_objects SET digest=?2,payload=?3 \
        WHERE incarnation=?1 AND digest=?4";
    let incarnation = prior.ticket().incarnation().as_str();
    let digest = crate::system::content_digest(next)?;
    let payload = serde_json::to_string(next).map_err(db_error)?;
    let previous = crate::system::content_digest(prior)?;
    let changed = tx
        .execute(UPDATE, params![incarnation, digest, payload, previous])
        .map_err(db_error)?;
    if changed != 1 {
        return Err(db_error("media stage changed concurrently"));
    }
    Ok(())
}

pub(crate) fn recipient_composition(
    tx: &Transaction<'_>,
    address: &crate::mailbox::InputAddress,
    key: &str,
) -> Result<String, Error> {
    let composition = if address.run_id == address.root_run_id {
        let payload: String = tx
            .query_row(
                "SELECT payload FROM agent_runtime_runs WHERE id=?1",
                [&address.root_run_id],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        let root: crate::history::ExecutionRecord =
            serde_json::from_str(&payload).map_err(db_error)?;
        if root.run_id != address.run_id
            || root.thread_id != address.thread_id
            || root.snapshot.name() != address.agent
        {
            return Err(db_error("media recipient root identity changed"));
        }
        root.composition
    } else {
        let child_key =
            serde_json::to_string(&(&address.root_run_id, &address.run_id)).map_err(db_error)?;
        let payload: String = tx
            .query_row(
                "SELECT payload FROM agent_runtime_children WHERE key=?1 AND mode='attached'",
                [&child_key],
                |row| row.get(0),
            )
            .map_err(db_error)?;
        let child: crate::history::ChildRunRecord =
            serde_json::from_str(&payload).map_err(db_error)?;
        if child.root_run_id != address.root_run_id
            || child.run_id != address.run_id
            || child.thread_id != address.thread_id
            || child.agent_name != address.agent
            || child.checkpoint_key.as_deref() != Some(key)
            || child.status != "running"
        {
            return Err(db_error("media recipient child identity changed"));
        }
        child.composition
    };
    Ok(composition)
}

pub(crate) fn publish_tool_media(
    tx: &Transaction<'_>,
    lease: &crate::lease::Lease,
    key: &str,
    expected: Option<i64>,
    checkpoint: &crate::Checkpoint,
    commit: &crate::media::ToolMediaCommit,
) -> Result<(), Error> {
    crate::mailbox::verify_active_media_recipient(tx, lease, commit.address())?;
    let composition = recipient_composition(tx, commit.address(), key)?;
    let (revision, payload): (i64, String) = tx
        .query_row(
            "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db_error)?
        .ok_or_else(|| db_error("tool media previous checkpoint missing"))?;
    let previous = crate::durable::decode_checkpoint_payload(tx, key, &payload)?;
    if Some(revision) != expected
        || i64::try_from(previous.revision).ok() != Some(revision)
        || previous.composition != composition
    {
        return Err(db_error("tool media previous checkpoint identity changed"));
    }
    let (references, proof) = commit.verify(key, &previous, checkpoint)?;
    for admission in references {
        let origin = admission.origin;
        let reference = admission.reference;
        let previously_retained = admission.previously_retained;
        let stage = crate::durable::media_read::source_stage(tx, reference.id())?;
        let confirmed = stage.clone().confirm_tool(
            lease.authority(),
            &origin,
            &reference,
            &proof,
            previously_retained,
        )?;
        update_stage(tx, &stage, &confirmed)?;
    }
    Ok(())
}

/// Commit the immutable acceptance proof in the very same transaction as
/// the native Delivered acknowledgement; replay never creates a new proof.
pub(crate) fn confirm_mailbox_media(
    tx: &Transaction<'_>,
    delivery: &crate::mailbox::MailDelivery,
    replay: bool,
) -> Result<(), Error> {
    if matches!(
        &delivery.envelope.input,
        crate::mailbox::MailInput::PeerMedia { .. }
    ) {
        return crate::durable::media_handoff::confirm(tx, delivery, replay);
    }
    let references = crate::media::mailbox_media_references(&delivery.envelope)?;
    if references.is_empty() {
        return Ok(());
    }
    let proof = if replay {
        None
    } else {
        let address = &delivery.envelope.address;
        let key = crate::state::checkpoint_key(&address.agent, &address.thread_id);
        let composition = recipient_composition(tx, address, &key)?;
        let (revision, payload): (u64, String) = tx
            .query_row(
                "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
                [&key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_error)?
            .ok_or_else(|| db_error("mailbox media checkpoint missing"))?;
        let cp = crate::durable::decode_checkpoint_payload(tx, &key, &payload)?;
        if cp.revision != revision || cp.version != 1 || cp.composition != composition {
            return Err(db_error("mailbox media checkpoint identity changed"));
        }
        Some(crate::media::MailboxMediaAcceptance::from_checkpoint(
            delivery, &cp,
        )?)
    };
    for (origin, reference) in references {
        let stage = crate::durable::media_read::source_stage(tx, reference.id())?;
        let confirmed =
            stage
                .clone()
                .confirm_mailbox(&origin, reference, delivery, proof.as_ref())?;
        update_stage(tx, &stage, &confirmed)?;
    }
    Ok(())
}

fn history_audit(
    tx: &Transaction<'_>,
    reference_id: &str,
) -> Result<crate::media::MediaHistoryAudit, Error> {
    let mut audit = crate::media::MediaHistoryAudit::new(reference_id)?;
    let mut stmt = tx
        .prepare("SELECT key,revision,payload FROM agent_runtime_checkpoints ORDER BY key")
        .map_err(db_error)?;
    let mut rows = stmt.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let key: String = row.get(0).map_err(db_error)?;
        let revision: u64 = row.get(1).map_err(db_error)?;
        let payload: String = row.get(2).map_err(db_error)?;
        let cp = crate::durable::decode_checkpoint_payload(tx, &key, &payload)?;
        if cp.revision != revision {
            return Err(db_error("history audit checkpoint revision changed"));
        }
        audit.checkpoint(&key, &cp)?;
    }
    // One chunk at a time; even detached retained bytes are evidence.
    let mut stmt = tx
        .prepare("SELECT digest FROM agent_runtime_history_blobs_v1 ORDER BY digest")
        .map_err(db_error)?;
    let mut rows = stmt.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let digest: String = row.get(0).map_err(db_error)?;
        let blob = super::history_catalog::blob(tx, &digest)?;
        audit.chunk(&digest, &blob.decode()?)?;
    }
    Ok(audit)
}

fn check_reclamation_cut(tx: &Transaction<'_>, ticket: &MediaStageTicket) -> Result<(), Error> {
    use crate::media::reclamation::Candidate;
    let candidate = Candidate::new(ticket.reference_id(), ticket.authority());
    // Validate complete hold/handoff records, never trust a negative
    // indexed hint when the underlying durable identity may disagree.
    let mut stmt = tx
        .prepare("SELECT hold_id FROM agent_runtime_media_reads ORDER BY hold_id")
        .map_err(db_error)?;
    let mut rows = stmt.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let id: String = row.get(0).map_err(db_error)?;
        let hold =
            super::media_read::load(tx, &id)?.ok_or_else(|| db_error("media hold disappeared"))?;
        if hold.authority() != ticket.authority()
            || (!hold.released()
                && (hold.incarnation() == ticket.incarnation().as_str()
                    || hold.retained_reference().id() == ticket.reference_id()))
        {
            return Err(db_error(
                "media reclamation has read hold or unknown authority",
            ));
        }
    }
    let mut stmt = tx
        .prepare("SELECT offer_id FROM agent_runtime_media_handoffs ORDER BY offer_id")
        .map_err(db_error)?;
    let mut rows = stmt.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let id: String = row.get(0).map_err(db_error)?;
        let offer = super::media_handoff::load(tx, &id)?
            .ok_or_else(|| db_error("media handoff disappeared"))?;
        if offer.reference_id == ticket.reference_id()
            || &offer.source_incarnation == ticket.incarnation()
        {
            return Err(db_error("media reclamation has retained peer offer"));
        }
    }
    candidate.history(&history_audit(tx, ticket.reference_id())?)?;
    // Stream each root source. Every malformed identity fails closed; no
    // SQL pattern matching on arbitrary model text.
    let mut jobs = tx
        .prepare("SELECT run_id,digest,payload FROM agent_runtime_jobs ORDER BY run_id")
        .map_err(db_error)?;
    let mut rows = jobs.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        candidate.job(
            &row.get::<_, String>(0).map_err(db_error)?,
            &row.get::<_, String>(1).map_err(db_error)?,
            &row.get::<_, String>(2).map_err(db_error)?,
        )?;
    }
    let mut mail = tx
        .prepare("SELECT digest,payload FROM agent_runtime_mailbox ORDER BY sequence")
        .map_err(db_error)?;
    let mut rows = mail.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        candidate.mailbox(
            &row.get::<_, String>(0).map_err(db_error)?,
            &row.get::<_, String>(1).map_err(db_error)?,
        )?;
    }
    let mut sessions = tx
        .prepare(
            "SELECT command_id,digest,payload FROM agent_runtime_session_ops ORDER BY command_id",
        )
        .map_err(db_error)?;
    let mut rows = sessions.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        candidate.session(
            &row.get::<_, String>(0).map_err(db_error)?,
            &row.get::<_, String>(1).map_err(db_error)?,
            &row.get::<_, String>(2).map_err(db_error)?,
        )?;
    }
    let mut stages = tx.prepare("SELECT incarnation,reference_id,digest,payload FROM agent_runtime_media_objects ORDER BY incarnation").map_err(db_error)?;
    let mut rows = stages.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        candidate.stage(
            &row.get::<_, String>(0).map_err(db_error)?,
            &row.get::<_, String>(1).map_err(db_error)?,
            &row.get::<_, String>(2).map_err(db_error)?,
            &row.get::<_, String>(3).map_err(db_error)?,
        )?;
    }
    let mut runs = tx
        .prepare("SELECT id,payload FROM agent_runtime_runs ORDER BY id")
        .map_err(db_error)?;
    let mut rows = runs.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        candidate.run(
            &row.get::<_, String>(0).map_err(db_error)?,
            &row.get::<_, String>(1).map_err(db_error)?,
        )?;
    }
    let mut actions = tx.prepare("SELECT command_id,digest,payload,result FROM agent_runtime_commands WHERE scope='' AND kind!='cancel' ORDER BY sequence").map_err(db_error)?;
    let mut rows = actions.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let result: Option<String> = row.get(3).map_err(db_error)?;
        candidate.action(
            &row.get::<_, String>(0).map_err(db_error)?,
            &row.get::<_, String>(1).map_err(db_error)?,
            &row.get::<_, String>(2).map_err(db_error)?,
            result.as_deref(),
        )?;
    }
    let mut reconciliations = tx.prepare("SELECT key,root_id,child_id,call_id,payload FROM agent_runtime_reconciliations ORDER BY key").map_err(db_error)?;
    let mut rows = reconciliations.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        candidate.reconciliation(
            &row.get::<_, String>(0).map_err(db_error)?,
            &row.get::<_, String>(1).map_err(db_error)?,
            &row.get::<_, String>(2).map_err(db_error)?,
            &row.get::<_, String>(3).map_err(db_error)?,
            None,
            &row.get::<_, String>(4).map_err(db_error)?,
        )?;
    }
    let mut events = tx
        .prepare("SELECT id,root_id,payload FROM agent_runtime_events ORDER BY id")
        .map_err(db_error)?;
    let mut rows = events.query([]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let cursor: u64 = row.get(0).map_err(db_error)?;
        let root: String = row.get(1).map_err(db_error)?;
        let envelope: crate::events::EventEnvelope =
            serde_json::from_str(&row.get::<_, String>(2).map_err(db_error)?).map_err(db_error)?;
        if envelope.cursor != cursor || envelope.scope.root_run_id != root {
            return Err(db_error("event evidence identity changed"));
        }
        candidate.event(&envelope)?;
    }
    Ok(())
}

fn reclamation_marked(tx: &Transaction<'_>) -> Result<bool, Error> {
    tx.query_row("SELECT version=6 FROM agent_runtime_schema", [], |r| {
        r.get(0)
    })
    .map_err(db_error)
}
fn guard_retired_ids(
    tx: &Transaction<'_>,
    ids: impl IntoIterator<Item = String>,
) -> Result<(), Error> {
    for id in ids {
        let found: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM agent_runtime_media_objects WHERE reference_id=?1)",
                [&id],
                |r| r.get(0),
            )
            .map_err(db_error)?;
        if found
            && super::media_read::source_stage(tx, &id)?
                .reclamation()
                .is_some()
        {
            return Err(db_error(
                "native storage cannot reference a retired media incarnation",
            ));
        }
    }
    Ok(())
}
pub(super) fn guard_reclaimed_history(
    tx: &Transaction<'_>,
    plan: &crate::context_policy::history_segments::CatalogPlan,
) -> Result<(), Error> {
    guard_retired_ids(tx, crate::media::reclamation::write_plan_references(plan)?)
}
pub(crate) fn guard_reclaimed_session(
    tx: &Transaction<'_>,
    op: &crate::runtime_contract::SessionOperation,
) -> Result<(), Error> {
    if !reclamation_marked(tx)? {
        return Ok(());
    }
    guard_retired_ids(tx, crate::media::reclamation::session_references(op)?)
}

pub(crate) fn guard_reclaimed_outcome(
    tx: &Transaction<'_>,
    outcome: Option<&crate::RunOutcome>,
) -> Result<(), Error> {
    if let Some(outcome) = outcome
        && reclamation_marked(tx)?
    {
        guard_retired_ids(tx, crate::media::reclamation::outcome_references(outcome)?)?;
    }
    Ok(())
}
pub(crate) fn guard_reclaimed_event(
    tx: &Transaction<'_>,
    event: &crate::events::RunEvent,
) -> Result<(), Error> {
    if matches!(event, crate::events::RunEvent::ToolCompleted { .. }) {
        let ids = crate::media::reclamation::event_references(event)?;
        if !ids.is_empty() && reclamation_marked(tx)? {
            guard_retired_ids(tx, ids)?;
        }
    }
    Ok(())
}
pub(crate) fn guard_reclaimed_reconciliation(
    tx: &Transaction<'_>,
    saved: &crate::runtime_contract::SavedToolEvidence,
) -> Result<(), Error> {
    if reclamation_marked(tx)? {
        guard_retired_ids(
            tx,
            crate::media::reclamation::tool_evidence_references(saved)?,
        )?;
    }
    Ok(())
}
pub(crate) fn guard_reclaimed_action(
    tx: &Transaction<'_>,
    action: &crate::runtime_contract::ManagedAction,
) -> Result<(), Error> {
    if reclamation_marked(tx)? {
        guard_retired_ids(tx, crate::media::reclamation::action_references(action)?)?;
    }
    Ok(())
}

impl SqliteStore {
    fn verify_media_ticket(&self, ticket: &MediaStageTicket) -> Result<(), Error> {
        ticket.validate()?;
        if ticket.authority() != self.logical_identity() {
            return Err(db_error("media stage belongs to another authority"));
        }
        Ok(())
    }
}

#[async_trait]
impl MediaStageCatalog for SqliteStore {
    async fn offer_peer_media(
        &self,
        lease: &crate::lease::Lease,
        intent: &crate::media::PeerMediaIntent,
    ) -> Result<crate::mailbox::MailDelivery, Error> {
        let lease = lease.clone();
        let intent = intent.clone();
        let clock = self.clock.clone();
        self.transaction(move |tx| {
            check_lease(tx, &lease, clock.now_ms())?;
            let delivery = crate::durable::media_handoff::issue(tx, &lease, &intent)?;
            check_lease(tx, &lease, clock.now_ms())?;
            Ok(delivery)
        })
        .await
    }

    async fn mutate_media_stage(
        &self,
        ticket: &MediaStageTicket,
        command: MediaStageCommand,
    ) -> Result<MediaStage, Error> {
        self.verify_media_ticket(ticket)?;
        let ticket = ticket.clone();
        self.transaction(move |tx| {
            if let Some(view) = ticket.view() && reclamation_marked(tx)? {
                guard_retired_ids(tx, [view.parent_id.clone()])?;
            }
            let prior = existing(tx, &ticket)?;
            let stage = command.apply(&ticket, prior.clone())?;
            if prior.as_ref() != Some(&stage) {
                let digest = crate::system::content_digest(&stage)?;
                let payload = serde_json::to_string(&stage).map_err(db_error)?;
                let changed = if let Some(prior) = prior {
                    tx.execute(
                        "UPDATE agent_runtime_media_objects SET digest=?2,payload=?3 WHERE incarnation=?1 AND digest=?4",
                        params![ticket.incarnation().as_str(), digest, payload, crate::system::content_digest(&prior)?],
                    )
                } else {
                    tx.execute(
                        "INSERT INTO agent_runtime_media_objects(incarnation,reference_id,digest,payload) VALUES(?1,?2,?3,?4)",
                        params![ticket.incarnation().as_str(), ticket.reference_id(), digest, payload],
                    )
                }.map_err(db_error)?;
                if changed != 1 {
                    return Err(db_error("media stage changed concurrently"));
                }
            }
            Ok(stage)
        }).await
    }

    async fn inspect_media_reclamation(
        &self,
        ticket: &MediaStageTicket,
    ) -> Result<crate::media::MediaReclamationProposal, Error> {
        self.verify_media_ticket(ticket)?;
        if self.placement.is_some() || self.admission.is_some() {
            return Err(db_error("managed placement reclamation is not enabled"));
        }
        let ticket = ticket.clone();
        self.read_transaction(move |tx| {
            super::history_catalog::require_marked(tx)?;
            let version: u32 = tx
                .query_row("SELECT version FROM agent_runtime_schema", [], |r| r.get(0))
                .map_err(db_error)?;
            let prior = existing(tx, &ticket)?
                .ok_or_else(|| db_error("media reclamation target missing"))?;
            let proposal = prior.reclamation_proposal(version)?;
            check_reclamation_cut(tx, &ticket)?;
            Ok(proposal)
        })
        .await
    }

    async fn prepare_media_reclamation(
        &self,
        ticket: &MediaStageTicket,
    ) -> Result<crate::media::MediaReclamationRecord, Error> {
        self.verify_media_ticket(ticket)?;
        // First explicit scope: a standalone authority. Host-managed
        // placement/export retirement remains a separate unresolved cut.
        if self.placement.is_some() || self.admission.is_some() {
            return Err(db_error("managed placement reclamation is not enabled"));
        }
        let ticket = ticket.clone();
        self.transaction(move |tx| {
            super::history_catalog::require_marked(tx)?;
            let prior = existing(tx, &ticket)?
                .ok_or_else(|| db_error("media reclamation target missing"))?;
            if let Some(record) = prior.reclamation() {
                if !reclamation_marked(tx)? {
                    return Err(db_error("unmarked reclamation record"));
                }
                probe_reclamation_guards(tx)?;
                return Ok(record.clone());
            }
            let next = prior.clone().prepare_reclamation()?;
            check_reclamation_cut(tx, &ticket)?;
            // Additive format marker on *first* tombstone only. Old v5
            // checkpoint writers refuse the marked authority.
            if !reclamation_marked(tx)? {
                install_reclamation_guards(tx)?;
                let changed = tx
                    .execute(
                        "UPDATE agent_runtime_schema SET version=6 WHERE version=5",
                        [],
                    )
                    .map_err(db_error)?;
                if changed != 1 {
                    return Err(db_error("media reclamation schema marker changed"));
                }
            } else {
                probe_reclamation_guards(tx)?;
            }
            update_stage(tx, &prior, &next)?;
            Ok(next
                .reclamation()
                .ok_or_else(|| db_error("native prepare missing record"))?
                .clone())
        })
        .await
    }

    async fn confirm_media_reclamation(
        &self,
        permit: &crate::media::MediaReclamationPermit,
    ) -> Result<crate::media::MediaReclamationRecord, Error> {
        self.verify_media_ticket(permit.ticket())?;
        if self.placement.is_some() || self.admission.is_some() {
            return Err(db_error("managed placement reclamation is not enabled"));
        }
        let permit = permit.clone();
        self.transaction(move |tx| {
            let marked: bool = tx
                .query_row("SELECT version=6 FROM agent_runtime_schema", [], |r| {
                    r.get(0)
                })
                .map_err(db_error)?;
            if !marked {
                return Err(db_error("media reclamation marker missing"));
            }
            probe_reclamation_guards(tx)?;
            let prior = existing(tx, permit.ticket())?
                .ok_or_else(|| db_error("media reclamation target missing"))?;
            let next = prior.clone().confirm_reclamation(&permit)?;
            update_stage(tx, &prior, &next)?;
            Ok(next
                .reclamation()
                .ok_or_else(|| db_error("native confirm missing record"))?
                .clone())
        })
        .await
    }

    async fn checkpoint_media_evidence(
        &self,
        key: &str,
    ) -> Result<Option<crate::media::CheckpointMediaEvidence>, Error> {
        let key = key.to_owned();
        self.read_transaction(move |tx| {
            let row: Option<(u64, String)> = tx
                .query_row(
                    "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
                    [&key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(db_error)?;
            row.map(|(revision, payload)| {
                let cp = crate::durable::decode_checkpoint_payload(tx, &key, &payload)?;
                if cp.revision != revision {
                    return Err(db_error("checkpoint media evidence revision changed"));
                }
                crate::media::CheckpointMediaEvidence::observe(&cp)
            })
            .transpose()
        })
        .await
    }

    async fn audit_media_history(
        &self,
        reference_id: &str,
    ) -> Result<crate::media::MediaHistoryAudit, Error> {
        let id = reference_id.to_owned();
        self.read_transaction(move |tx| history_audit(tx, &id))
            .await
    }

    async fn media_inventory(
        &self,
        request: MediaInventoryRequest,
    ) -> Result<MediaInventoryPage, Error> {
        request.validate()?;
        let authority = self.logical_identity().to_owned();
        self.read_transaction(move |tx| {
            let mut stmt = tx.prepare("SELECT m.incarnation,m.reference_id,m.digest,m.payload,
                EXISTS(SELECT 1 FROM agent_runtime_media_reads r WHERE r.incarnation=m.incarnation AND r.released=0),
                EXISTS(SELECT 1 FROM agent_runtime_media_handoffs h WHERE h.reference_id=m.reference_id)
                FROM agent_runtime_media_objects m WHERE m.incarnation>?1
                ORDER BY m.incarnation LIMIT ?2").map_err(db_error)?;
            let cursor = request.after.as_ref().map_or("", |id| id.as_str());
            let mut rows = stmt.query(params![cursor, i64::from(request.limit)+1]).map_err(db_error)?;
            let mut entries = Vec::new();
            while let Some(row) = rows.next().map_err(db_error)? {
                let incarnation: String = row.get(0).map_err(db_error)?;
                let reference_id: String = row.get(1).map_err(db_error)?;
                let digest: String = row.get(2).map_err(db_error)?;
                let payload: String = row.get(3).map_err(db_error)?;
                entries.push(MediaInventoryEntry::from_catalog_row(&authority,
                    serde_json::from_str(&payload).map_err(db_error)?, &incarnation,
                    &reference_id, &digest, row.get::<_, bool>(4).map_err(db_error)?,
                    row.get::<_, bool>(5).map_err(db_error)?)?);
            }
            Ok(MediaInventoryPage::bounded(entries, request.limit))
        }).await
    }

    async fn media_stage(&self, ticket: &MediaStageTicket) -> Result<Option<MediaStage>, Error> {
        self.verify_media_ticket(ticket)?;
        let ticket = ticket.clone();
        self.read_transaction(move |tx| existing(tx, &ticket)).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{MediaStageState, MediaStageTicket, catalog_contract};

    #[tokio::test]
    async fn checkpoint_media_evidence_reads_native_cold_history() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        let key =
            crate::media::checkpoint_evidence_contract(&store, store.logical_identity()).await;
        // Physical v3 root, rather than a v1 full-vector stand-in.
        let db = Connection::open(&path).unwrap();
        let version: u64 = db.query_row(
            "SELECT json_extract(payload,'$.version') FROM agent_runtime_checkpoints WHERE key=?1",
            [&key], |row| row.get(0),
        ).unwrap();
        assert_eq!(version, 3);
        drop(store);
        let reopened = SqliteStore::open(&path).unwrap();
        let recovered = reopened
            .checkpoint_media_evidence(&key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.revision, 4);
        assert_eq!(recovered.references.len(), 1);
    }

    #[tokio::test]
    async fn native_reclamation_fences_late_pins_and_recovers_physical_ack() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        let authority = store.logical_identity().to_owned();
        crate::media::reclamation_contract(store, authority, || async {
            SqliteStore::open(&path).unwrap()
        })
        .await;
        let db = Connection::open(&path).unwrap();
        let version: u64 = db
            .query_row("SELECT version FROM agent_runtime_schema", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 6);
        // A simulated still-open old/runtime-unregistered writer cannot
        // bypass the native guard directly.
        assert!(db.execute("INSERT INTO agent_runtime_checkpoints(key,revision,payload) VALUES('old-writer',1,'{}')", []).is_err());
        assert!(
            db.execute("UPDATE agent_runtime_media_objects SET payload=payload", [])
                .is_err()
        );
        assert!(db.execute("INSERT INTO agent_runtime_reconciliations(key,root_id,child_id,call_id,payload) VALUES('old-writer','r','c','call','{}')", []).is_err());
        // Missing trigger must not be silently installed on reopen.
        let (guard, _) = reclamation_guard("agent_runtime_checkpoints", "INSERT");
        db.execute_batch(&format!("DROP TRIGGER {guard}")).unwrap();
        assert!(SqliteStore::open(&path).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "explicit isolated guest filesystem allocation profile"]
    async fn reclamation_physical_allocation_profile() {
        use crate::media::{
            JobMediaOrigin, LocalMediaBlobStore, MediaBlobStore, MediaStoreResolver,
            reclaim_abandoned_media, stage_original_bytes,
        };
        use futures::TryStreamExt;
        use std::os::unix::fs::MetadataExt;
        use std::sync::Arc;
        struct Resolver(Arc<LocalMediaBlobStore>);
        impl MediaStoreResolver for Resolver {
            fn resolve(&self, identity: &str) -> Result<Arc<dyn MediaBlobStore>, Error> {
                assert_eq!(identity, "allocation-fixture");
                Ok(self.0.clone())
            }
        }
        fn available_kib(path: &std::path::Path) -> u64 {
            let output = std::process::Command::new("df")
                .arg("-kP")
                .arg(path)
                .output()
                .unwrap();
            assert!(output.status.success());
            let text = String::from_utf8(output.stdout).unwrap();
            text.lines()
                .last()
                .unwrap()
                .split_whitespace()
                .nth(3)
                .unwrap()
                .parse()
                .unwrap()
        }
        // WSL tmpfs is guest allocation, not Windows VHDX compaction.
        let dir = if std::path::Path::new("/dev/shm").is_dir() {
            tempfile::tempdir_in("/dev/shm").unwrap()
        } else {
            tempfile::tempdir().unwrap()
        };
        let db_dir = tempfile::tempdir().unwrap();
        let path = db_dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        let root = dir.path().join("media");
        let storage = Arc::new(LocalMediaBlobStore::open(&root).unwrap());
        let resolver = Resolver(storage.clone());
        let make_ticket = || {
            MediaStageTicket::fresh(
                store.logical_identity().into(),
                "allocation-fixture".into(),
                JobMediaOrigin {
                    run_id: "allocation-fixture".into(),
                    thread_id: "allocation-fixture".into(),
                    attachment_index: 0,
                },
                "application/octet-stream".into(),
            )
            .unwrap()
        };
        let protected = make_ticket();
        let control = vec![0x39_u8; 4096];
        stage_original_bytes(
            &store,
            storage.as_ref(),
            &protected,
            Box::pin(futures::stream::iter([Ok(control.clone())])),
            None,
        )
        .await
        .unwrap();
        let free_before = available_kib(dir.path());
        let ticket = make_ticket();
        let kib = 16 * 1024;
        let bytes = vec![0x5b_u8; kib * 1024];
        stage_original_bytes(
            &store,
            storage.as_ref(),
            &ticket,
            Box::pin(futures::stream::iter([Ok(bytes)])),
            None,
        )
        .await
        .unwrap();
        store
            .mutate_media_stage(&ticket, MediaStageCommand::Abandon)
            .await
            .unwrap();
        let file = root.join(format!("{}.blob", ticket.incarnation().as_str()));
        let allocated = std::fs::metadata(&file).unwrap().blocks() * 512;
        assert!(allocated >= (kib * 1024) as u64);
        let free_after_write = available_kib(dir.path());
        let receipt = reclaim_abandoned_media(&store, &resolver, &ticket)
            .await
            .unwrap();
        assert!(receipt.confirmed());
        assert!(!file.exists());
        let free_after_delete = available_kib(dir.path());
        let state = store.media_stage(&protected).await.unwrap().unwrap();
        let MediaStageState::Verified { blob } = state.state() else {
            panic!("protected control");
        };
        assert_eq!(
            storage
                .read_range(blob, 0..4096)
                .await
                .unwrap()
                .try_collect::<Vec<_>>()
                .await
                .unwrap()
                .concat(),
            control
        );
        println!(
            "physical_allocation {{\"file_allocated_bytes\":{allocated},\"free_before_kib\":{free_before},\"free_after_write_kib\":{free_after_write},\"free_after_delete_kib\":{free_after_delete},\"protected_control_verified\":true}}"
        );
        // An unlink receipt is not a physical block-free receipt while an
        // unrelated OS handle is still open. This is a fixture-only negative
        // control, separate from the native writer/read-hold assertions.
        {
            use std::io::Write;
            let path = dir.path().join("open-handle-control.bin");
            let mut handle = std::fs::File::create(&path).unwrap();
            handle.write_all(&vec![0x2b; 4 * 1024 * 1024]).unwrap();
            handle.sync_all().unwrap();
            let before_unlink = available_kib(dir.path());
            std::fs::remove_file(&path).unwrap();
            let after_unlink = available_kib(dir.path());
            let retained_bytes = handle.metadata().unwrap().blocks() * 512;
            assert!(retained_bytes >= 4 * 1024 * 1024);
            drop(handle);
            let after_close = available_kib(dir.path());
            println!(
                "open_handle_negative_control {{retained_bytes:{retained_bytes},before_unlink_kib:{before_unlink},after_unlink_kib:{after_unlink},after_close_kib:{after_close}}}"
            );
        }
        drop(store);
        let reopened = SqliteStore::open(&path).unwrap();
        assert!(
            reopened
                .media_stage(&ticket)
                .await
                .unwrap()
                .unwrap()
                .reclamation()
                .unwrap()
                .confirmed()
        );
    }

    #[tokio::test]
    async fn durable_media_staging_reopens_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        let ticket = catalog_contract(&store, store.logical_identity()).await;
        drop(store);
        let store = SqliteStore::open(&path).unwrap();
        assert!(matches!(
            store.media_stage(&ticket).await.unwrap().unwrap().state(),
            MediaStageState::Abandoned { verified: Some(_) }
        ));
        let id = ticket.incarnation().as_str().to_owned();
        store
            .transaction(move |tx| {
                tx.execute(
                    "UPDATE agent_runtime_media_objects SET digest='tampered' WHERE incarnation=?1",
                    [id],
                )
                .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
        assert!(store.media_stage(&ticket).await.is_err());
        assert!(
            store
                .media_inventory(MediaInventoryRequest {
                    after: None,
                    limit: 128
                })
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn media_reference_is_atomic_with_original_job_admission() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        let ticket = crate::media::publication_contract(&store, store.logical_identity()).await;
        drop(store);
        let reopened = SqliteStore::open(&path).unwrap();
        use crate::runtime_contract::{RuntimeAuthorityPort, RuntimeHandle};
        let handle = RuntimeHandle::erase(reopened.clone());
        let media = handle
            .media_catalog()
            .expect("native same-authority media capability");
        assert_eq!(
            media.media_stage(&ticket).await.unwrap(),
            reopened.media_stage(&ticket).await.unwrap()
        );
        assert!(matches!(
            reopened
                .media_stage(&ticket)
                .await
                .unwrap()
                .unwrap()
                .state(),
            MediaStageState::Reachable { .. }
        ));
    }

    #[tokio::test]
    async fn migrates_legacy_schema_but_never_recreates_missing_v2_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        store.transaction(|tx| {
            tx.execute_batch("DROP TABLE agent_runtime_media_handoffs; DROP TABLE agent_runtime_media_reads; DROP TABLE agent_runtime_media_objects; DROP TABLE agent_runtime_history_roots_v1; DROP TABLE agent_runtime_history_nodes_v1; DROP TABLE agent_runtime_history_blobs_v1; UPDATE agent_runtime_schema SET version=1;").map_err(db_error)?;
            Ok(())
        }).await.unwrap();
        drop(store);
        let upgraded = SqliteStore::open(&path).unwrap();
        let ticket = MediaStageTicket::fresh(
            upgraded.logical_identity().to_owned(),
            "store".into(),
            crate::media::JobMediaOrigin {
                run_id: "migration".into(),
                thread_id: "migration".into(),
                attachment_index: 0,
            },
            "image/png".into(),
        )
        .unwrap();
        assert_eq!(
            upgraded
                .mutate_media_stage(&ticket, MediaStageCommand::Reserve)
                .await
                .unwrap()
                .state(),
            &MediaStageState::Reserved
        );
        upgraded
            .transaction(|tx| {
                tx.execute_batch("DROP TABLE agent_runtime_media_objects;")
                    .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
        drop(upgraded);
        assert!(SqliteStore::open(&path).is_err());
    }
    #[tokio::test]
    async fn media_reader_schema_v2_upgrade_preserves_original_catalog_and_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        let ticket = catalog_contract(&store, store.logical_identity()).await;
        let original = store.media_stage(&ticket).await.unwrap().unwrap();
        store.transaction(|tx| {
            tx.execute_batch("DROP TABLE agent_runtime_media_handoffs; DROP TABLE agent_runtime_media_reads; DROP TABLE agent_runtime_history_roots_v1; DROP TABLE agent_runtime_history_nodes_v1; DROP TABLE agent_runtime_history_blobs_v1; UPDATE agent_runtime_schema SET version=2;")
                .map_err(db_error)?;
            Ok(())
        }).await.unwrap();
        drop(store);
        let upgraded = SqliteStore::open(&path).unwrap();
        assert_eq!(
            upgraded.media_stage(&ticket).await.unwrap().unwrap(),
            original
        );
        upgraded
            .transaction(|tx| {
                let version: i64 = tx
                    .query_row("SELECT version FROM agent_runtime_schema", [], |r| r.get(0))
                    .map_err(db_error)?;
                assert_eq!(version, 5);
                super::super::media_read::probe(tx)?;
                Ok(())
            })
            .await
            .unwrap();
        drop(upgraded);
        let reopened = SqliteStore::open(&path).unwrap();
        assert_eq!(
            reopened.media_stage(&ticket).await.unwrap().unwrap(),
            original
        );
        reopened
            .transaction(|tx| {
                tx.execute_batch("DROP TABLE agent_runtime_media_reads")
                    .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
        drop(reopened);
        assert!(
            SqliteStore::open(&path).is_err(),
            "marked reader catalog must never be recreated"
        );
    }
}
