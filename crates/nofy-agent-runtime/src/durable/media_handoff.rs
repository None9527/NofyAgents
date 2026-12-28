//! Native durable media handoff relation. The mailbox delivery and this
//! record are committed by the same authoritative transaction.
use super::*;

pub(super) fn install(db: &Connection) -> Result<(), Error> {
    db.execute_batch(
        "CREATE TABLE agent_runtime_media_handoffs(
            offer_id TEXT PRIMARY KEY NOT NULL,
            mail_seq INTEGER NOT NULL UNIQUE,
            recipient_hash TEXT NOT NULL,
            reference_id TEXT NOT NULL,
            digest TEXT NOT NULL,
            payload TEXT NOT NULL
        );
        CREATE INDEX agent_runtime_media_handoff_recipient
            ON agent_runtime_media_handoffs(recipient_hash,reference_id);
        CREATE INDEX agent_runtime_media_handoff_reference
            ON agent_runtime_media_handoffs(reference_id,mail_seq);",
    )
    .map_err(db_error)?;
    probe(db)
}

pub(super) fn probe(db: &Connection) -> Result<(), Error> {
    db.prepare("SELECT offer_id,mail_seq,recipient_hash,reference_id,digest,payload FROM agent_runtime_media_handoffs LIMIT 0")
        .map_err(db_error)?;
    Ok(())
}

use crate::{
    lease::Lease,
    mailbox::{InputAddress, MailDelivery},
    media::{
        HistoricalMediaReadRequest, MediaReadGrant, MediaReadRequest, MediaSourceOrigin,
        PeerMediaIntent, PeerMediaRecord,
    },
};

pub(super) fn load(tx: &Transaction<'_>, id: &str) -> Result<Option<PeerMediaRecord>, Error> {
    let row = tx.query_row(
        "SELECT mail_seq,recipient_hash,reference_id,digest,payload FROM agent_runtime_media_handoffs WHERE offer_id=?1",
        [id], |r| Ok((r.get::<_,u64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?))
    ).optional().map_err(db_error)?;
    row.map(|(sequence, recipient, reference, digest, payload)| {
        let record: PeerMediaRecord = serde_json::from_str(&payload).map_err(db_error)?;
        record.validate()?;
        if record.offer_id != id
            || record.sequence != sequence
            || record.recipient_hash()? != recipient
            || record.reference_id != reference
            || crate::system::content_digest(&record)? != digest
        {
            return Err(db_error("peer media handoff receipt identity changed"));
        }
        Ok(record)
    })
    .transpose()
}

fn sender_checkpoint(
    tx: &Transaction<'_>,
    sender: &InputAddress,
) -> Result<(crate::Checkpoint, String), Error> {
    let key = crate::state::checkpoint_key(&sender.agent, &sender.thread_id);
    let composition = super::media_stage::recipient_composition(tx, sender, &key)?;
    let (revision, payload): (u64, String) = tx
        .query_row(
            "SELECT revision,payload FROM agent_runtime_checkpoints WHERE key=?1",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(db_error)?;
    let cp = super::decode_checkpoint_payload(tx, &key, &payload)?;
    if cp.revision != revision {
        return Err(db_error("peer media sender checkpoint changed"));
    }
    Ok((cp, composition))
}

pub(crate) fn issue(
    tx: &Transaction<'_>,
    lease: &Lease,
    intent: &PeerMediaIntent,
) -> Result<MailDelivery, Error> {
    let sender = intent.offer.sender();
    crate::mailbox::verify_active_media_recipient(tx, lease, sender)?;
    let (cp, composition) = sender_checkpoint(tx, sender)?;
    intent.verify_sender(&cp, &composition)?;
    let recipient =
        crate::mailbox::resolve_media_recipient(tx, &sender.root_run_id, &intent.recipient_run_id)?;
    let envelope = intent.envelope(recipient.clone())?;
    let reference = intent.offer.reference();
    let prior = load(tx, &envelope.input_id)?;
    let existing = crate::mailbox::lookup_delivery(tx, &recipient, &envelope.input_id)?;
    if let Some(prior) = prior {
        let old = existing.ok_or_else(|| db_error("peer media handoff delivery missing"))?;
        prior.verify_delivery(&old)?;
        if old.digest != envelope.fingerprint()? {
            return Err(db_error("peer media operation replay changed payload"));
        }
        return Ok(old);
    }
    if existing.is_some() {
        return Err(db_error("peer media delivery has no native offer proof"));
    }
    crate::mailbox::verify_active_media_recipient(tx, lease, &recipient)?;
    let stage = super::media_read::source_stage(tx, reference.id())?;
    let grant = if let MediaSourceOrigin::Job(origin) = stage.ticket().origin()
        && sender.run_id == sender.root_run_id
        && origin.run_id == sender.run_id
    {
        let job = super::media_read::source_job(tx, &sender.run_id)?;
        let request = MediaReadRequest::fresh(origin.clone(), reference.clone(), 0..1)?;
        MediaReadGrant::authorize(lease, &job, &stage, &request)?
    } else {
        let request = if sender.run_id == sender.root_run_id {
            HistoricalMediaReadRequest::fresh(
                sender.run_id.clone(),
                sender.thread_id.clone(),
                reference.clone(),
                0..1,
            )?
        } else {
            HistoricalMediaReadRequest::fresh_child(sender.clone(), reference.clone(), 0..1)?
        };
        super::media_read::verify_context_media_access(tx, lease, &request)?
    };
    // The candidate proves source visibility; no hold is admitted and no
    // bytes are copied. Both rows are committed or rolled back together.
    let delivery = crate::mailbox::submit_in_transaction(tx, envelope)?;
    let record = PeerMediaRecord::new(&delivery, &stage, &cp, &grant)?;
    tx.execute("INSERT INTO agent_runtime_media_handoffs(offer_id,mail_seq,recipient_hash,reference_id,digest,payload) VALUES(?1,?2,?3,?4,?5,?6)",
        params![record.offer_id, record.sequence, record.recipient_hash()?, record.reference_id,
            crate::system::content_digest(&record)?, serde_json::to_string(&record).map_err(db_error)?]
    ).map_err(db_error)?;
    Ok(delivery)
}

/// Native recipient acknowledgment and acceptance are one transaction.
pub(crate) fn confirm(
    tx: &Transaction<'_>,
    delivery: &MailDelivery,
    replay: bool,
) -> Result<(), Error> {
    let old = load(tx, &delivery.envelope.input_id)?
        .ok_or_else(|| db_error("peer media acceptance has no native offer"))?;
    let stage = super::media_read::source_stage(tx, &old.reference_id)?;
    let checkpoint = if replay {
        None
    } else {
        Some(sender_checkpoint(tx, &delivery.envelope.address)?)
    };
    let accepted = old.confirm(
        delivery,
        &stage,
        checkpoint.as_ref().map(|(cp, _)| cp),
        checkpoint
            .as_ref()
            .map(|(_, composition)| composition.as_str()),
    )?;
    if accepted != old {
        let changed = tx.execute(
            "UPDATE agent_runtime_media_handoffs SET digest=?1,payload=?2 WHERE offer_id=?3 AND digest=?4",
            params![crate::system::content_digest(&accepted)?, serde_json::to_string(&accepted).map_err(db_error)?,
                old.offer_id, crate::system::content_digest(&old)?],
        ).map_err(db_error)?;
        if changed != 1 {
            return Err(db_error("peer media acceptance changed concurrently"));
        }
    }
    Ok(())
}

/// Find an accepted relation for exactly this active reader. A pending
/// offer is not a grant and no error from any retrieved receipt is ignored.
pub(crate) fn accepted_for(
    tx: &Transaction<'_>,
    address: &InputAddress,
    reference_id: &str,
) -> Result<Option<(PeerMediaRecord, MailDelivery)>, Error> {
    let hash = crate::system::content_digest(address)?;
    let mut statement = tx.prepare(
        "SELECT offer_id FROM agent_runtime_media_handoffs WHERE recipient_hash=?1 AND reference_id=?2 ORDER BY mail_seq"
    ).map_err(db_error)?;
    let ids = statement
        .query_map(params![hash, reference_id], |r| r.get::<_, String>(0))
        .map_err(db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_error)?;
    for id in ids {
        let record = load(tx, &id)?.ok_or_else(|| db_error("peer media receipt missing"))?;
        if record.recipient != *address || record.reference_id != reference_id {
            return Err(db_error("peer media recipient index differs"));
        }
        if record.acceptance.is_none() {
            continue;
        }
        let delivery = crate::mailbox::lookup_delivery(tx, address, &id)?
            .ok_or_else(|| db_error("accepted peer delivery missing"))?;
        record.verify_delivery(&delivery)?;
        return Ok(Some((record, delivery)));
    }
    Ok(None)
}

/// A historical root peer grant is eligible only on the precise reader
/// thread, or an actual ancestor with a certified copied view. A branch
/// admission supplies its exact prefix; an active read excludes its own run.
pub(crate) fn historical_root_for(
    tx: &Transaction<'_>,
    reader: &crate::runtime_contract::ProgramJobRecord,
    reference: &crate::media::MediaReference,
    cut: Option<&[crate::Message]>,
) -> Result<Option<crate::media::HistoricalPeerMedia>, Error> {
    use crate::runtime_contract::JobStatus;
    let mut statement = tx.prepare(
        "SELECT offer_id FROM agent_runtime_media_handoffs WHERE reference_id=?1 ORDER BY mail_seq"
    ).map_err(db_error)?;
    let ids = statement
        .query_map([reference.id()], |row| row.get::<_, String>(0))
        .map_err(db_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(db_error)?;
    for id in ids {
        let record = load(tx, &id)?.ok_or_else(|| db_error("peer media receipt missing"))?;
        if record.reference_id != reference.id() {
            return Err(db_error("peer media reference index differs"));
        }
        let Some(acceptance) = &record.acceptance else {
            continue;
        };
        if record.recipient.root_run_id != record.recipient.run_id {
            continue;
        }
        let recipient_job = super::media_read::source_job(tx, &record.recipient.run_id)?;
        record.verify_root_job(&recipient_job)?;
        if recipient_job.status != JobStatus::Closed {
            continue;
        }
        let same_job = recipient_job.submission.run_id == reader.submission.run_id;
        let inherited = recipient_job.submission.thread_key() != reader.submission.thread_key();
        let eligible = if same_job {
            match cut {
                Some(messages) => record.inside_cut(messages)?,
                None => false,
            }
        } else if !inherited {
            recipient_job.sequence < reader.sequence
        } else {
            crate::supervisor::jobs::inherited_media_candidate(
                tx,
                reader,
                &recipient_job,
                reference,
                Some((acceptance.message_index, &acceptance.view_digest)),
            )?
        };
        if !eligible {
            continue;
        }
        let delivery = crate::mailbox::lookup_delivery(tx, &record.recipient, &id)?
            .ok_or_else(|| db_error("accepted historical peer delivery missing"))?;
        record.verify_delivery(&delivery)?;
        if delivery.status != crate::mailbox::InputStatus::Delivered || delivery.reason.is_some() {
            return Err(db_error(
                "accepted historical peer delivery is not delivered",
            ));
        }
        return Ok(Some(crate::media::HistoricalPeerMedia {
            record,
            delivery,
            recipient_job,
            inherited,
        }));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn upgrades_v3_and_never_recreates_a_missing_v4_handoff_relation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime.db");
        let store = SqliteStore::open(&path).unwrap();
        store.transaction(|tx| {
            tx.execute_batch("DROP TABLE agent_runtime_media_handoffs; DROP TABLE agent_runtime_history_roots_v1; DROP TABLE agent_runtime_history_nodes_v1; DROP TABLE agent_runtime_history_blobs_v1; UPDATE agent_runtime_schema SET version=3;").map_err(db_error)?;
            Ok(())
        }).await.unwrap();
        drop(store);
        let store = SqliteStore::open(&path).unwrap();
        store
            .transaction(|tx| {
                let version: i64 = tx
                    .query_row("SELECT version FROM agent_runtime_schema", [], |r| r.get(0))
                    .map_err(db_error)?;
                assert_eq!(version, 5);
                super::probe(tx)?;
                tx.execute_batch("DROP TABLE agent_runtime_media_handoffs")
                    .map_err(db_error)?;
                Ok(())
            })
            .await
            .unwrap();
        drop(store);
        assert!(SqliteStore::open(&path).is_err());
    }
}
