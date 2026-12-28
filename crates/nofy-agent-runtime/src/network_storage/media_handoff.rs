//! Native SQL peer handoff offer. The same root lease and transaction own
//! the sender check, mailbox delivery and immutable source receipt.
use super::*;
use crate::{
    mailbox::MailDelivery,
    media::{
        HistoricalMediaReadRequest, MediaReadGrant, MediaReadRequest, MediaSourceOrigin,
        PeerMediaIntent, PeerMediaRecord,
    },
};

impl NetworkRuntimeCore {
    pub(super) async fn load_media_handoff(
        &self,
        tx: &mut NativeTransaction<'_>,
        id: &str,
        lock: bool,
    ) -> Result<Option<PeerMediaRecord>, Error> {
        let stmt = if lock {
            self.query(
            "SELECT mail_seq,recipient_hash,reference_id,digest,payload FROM nofy_runtime_media_handoffs_v1 WHERE offer_id=$1 FOR UPDATE",
            "SELECT mail_seq,recipient_hash,reference_id,digest,payload FROM nofy_runtime_media_handoffs_v1 WHERE offer_id=? FOR UPDATE",
        )
        } else {
            self.query(
            "SELECT mail_seq,recipient_hash,reference_id,digest,payload FROM nofy_runtime_media_handoffs_v1 WHERE offer_id=$1",
            "SELECT mail_seq,recipient_hash,reference_id,digest,payload FROM nofy_runtime_media_handoffs_v1 WHERE offer_id=?",
        )
        };
        let row = sqlx::query(stmt)
            .bind(id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?;
        row.map(|row| {
            let payload: String = row.try_get("payload").map_err(db_error)?;
            let record: PeerMediaRecord = decode(&payload)?;
            record.validate()?;
            let sequence: i64 = row.try_get("mail_seq").map_err(db_error)?;
            let recipient: String = row.try_get("recipient_hash").map_err(db_error)?;
            let reference: String = row.try_get("reference_id").map_err(db_error)?;
            let digest: String = row.try_get("digest").map_err(db_error)?;
            if record.offer_id != id
                || u64::try_from(sequence).ok() != Some(record.sequence)
                || record.recipient_hash()? != recipient
                || record.reference_id != reference
                || crate::system::content_digest(&record)? != digest
            {
                return Err(invalid("peer media handoff receipt identity changed"));
            }
            Ok(record)
        })
        .transpose()
    }

    pub(super) async fn issue_peer_media(
        &self,
        tx: &mut NativeTransaction<'_>,
        lease: &Lease,
        intent: &PeerMediaIntent,
    ) -> Result<MailDelivery, Error> {
        let sender = intent.offer.sender();
        super::mailbox::verify_active_media_recipient(self, tx, lease, sender).await?;
        let key = crate::state::checkpoint_key(&sender.agent, &sender.thread_id);
        let composition = self.recipient_composition(tx, sender, &key).await?;
        let cp = self
            .load_checkpoint(tx, &key, true)
            .await?
            .ok_or_else(|| invalid("peer media sender checkpoint missing"))?;
        intent.verify_sender(&cp, &composition)?;
        let recipient = super::mailbox::resolve_media_recipient(
            self,
            tx,
            &sender.root_run_id,
            &intent.recipient_run_id,
        )
        .await?;
        let envelope = intent.envelope(recipient.clone())?;
        let reference = intent.offer.reference();
        let prior = self
            .load_media_handoff(tx, &envelope.input_id, true)
            .await?;
        let existing =
            super::mailbox::read_delivery(self, tx, &recipient, &envelope.input_id).await?;
        if let Some(prior) = prior {
            let old = existing.ok_or_else(|| invalid("peer media handoff delivery missing"))?;
            prior.verify_delivery(&old)?;
            if old.digest != envelope.fingerprint()? {
                return Err(invalid("peer media operation replay changed payload"));
            }
            return Ok(old);
        }
        if existing.is_some() {
            return Err(invalid("peer media delivery has no native offer proof"));
        }
        super::mailbox::verify_active_media_recipient(self, tx, lease, &recipient).await?;
        let stage = self.read_media_source(tx, reference.id()).await?;
        let grant = if let MediaSourceOrigin::Job(origin) = stage.ticket().origin()
            && sender.run_id == sender.root_run_id
            && origin.run_id == sender.run_id
        {
            let job = self
                .read_job(tx, &sender.run_id, true)
                .await?
                .ok_or_else(|| invalid("peer original source job missing"))?;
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
            self.verify_context_media_access(tx, lease, &request)
                .await?
        };
        // Merely a candidate access proof: never acquire a physical hold for a
        // transfer; the original identity and durable stage remain unchanged.
        let delivery = self.submit_mail_in_transaction(tx, envelope).await?;
        let record = PeerMediaRecord::new(&delivery, &stage, &cp, &grant)?;
        let stmt = self.query(
            "INSERT INTO nofy_runtime_media_handoffs_v1(offer_id,mail_seq,recipient_hash,reference_id,digest,payload) VALUES($1,$2,$3,$4,$5,$6)",
            "INSERT INTO nofy_runtime_media_handoffs_v1(offer_id,mail_seq,recipient_hash,reference_id,digest,payload) VALUES(?,?,?,?,?,?)",
        );
        sqlx::query(stmt)
            .bind(&record.offer_id)
            .bind(
                i64::try_from(record.sequence)
                    .map_err(|_| invalid("peer media sequence overflow"))?,
            )
            .bind(record.recipient_hash()?)
            .bind(&record.reference_id)
            .bind(crate::system::content_digest(&record)?)
            .bind(encode(&record)?)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        Ok(delivery)
    }
    pub(super) async fn confirm_peer_media(
        &self,
        tx: &mut NativeTransaction<'_>,
        delivery: &MailDelivery,
        replay: bool,
    ) -> Result<(), Error> {
        let old = self
            .load_media_handoff(tx, &delivery.envelope.input_id, true)
            .await?
            .ok_or_else(|| invalid("peer media acceptance has no native offer"))?;
        let stage = self.read_media_source(tx, &old.reference_id).await?;
        let checkpoint = if replay {
            None
        } else {
            let address = &delivery.envelope.address;
            let key = crate::state::checkpoint_key(&address.agent, &address.thread_id);
            let composition = self.recipient_composition(tx, address, &key).await?;
            let cp = self
                .load_checkpoint(tx, &key, true)
                .await?
                .ok_or_else(|| invalid("peer media recipient checkpoint missing"))?;
            Some((cp, composition))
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
            let stmt = self.query(
                "UPDATE nofy_runtime_media_handoffs_v1 SET digest=$1,payload=$2 WHERE offer_id=$3 AND digest=$4",
                "UPDATE nofy_runtime_media_handoffs_v1 SET digest=?,payload=? WHERE offer_id=? AND digest=?",
            );
            let changed = sqlx::query(stmt)
                .bind(crate::system::content_digest(&accepted)?)
                .bind(encode(&accepted)?)
                .bind(&old.offer_id)
                .bind(crate::system::content_digest(&old)?)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?
                .rows_affected();
            if changed != 1 {
                return Err(invalid("peer media acceptance changed concurrently"));
            }
        }
        Ok(())
    }
    pub(super) async fn accepted_peer_media_for(
        &self,
        tx: &mut NativeTransaction<'_>,
        address: &crate::mailbox::InputAddress,
        reference_id: &str,
    ) -> Result<Option<(PeerMediaRecord, MailDelivery)>, Error> {
        let hash = crate::system::content_digest(address)?;
        let stmt = self.query(
            "SELECT offer_id FROM nofy_runtime_media_handoffs_v1 WHERE recipient_hash=$1 AND reference_id=$2 ORDER BY mail_seq",
            "SELECT offer_id FROM nofy_runtime_media_handoffs_v1 WHERE recipient_hash=? AND reference_id=? ORDER BY mail_seq",
        );
        let ids = sqlx::query(stmt)
            .bind(hash)
            .bind(reference_id)
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
        for row in ids {
            let id: String = row.try_get("offer_id").map_err(db_error)?;
            let record = self
                .load_media_handoff(tx, &id, false)
                .await?
                .ok_or_else(|| invalid("peer media receipt missing"))?;
            if record.recipient != *address || record.reference_id != reference_id {
                return Err(invalid("peer media recipient index differs"));
            }
            if record.acceptance.is_none() {
                continue;
            }
            let delivery = super::mailbox::read_delivery_unlocked(self, tx, address, &id)
                .await?
                .ok_or_else(|| invalid("accepted peer delivery missing"))?;
            record.verify_delivery(&delivery)?;
            return Ok(Some((record, delivery)));
        }
        Ok(None)
    }
    pub(super) async fn historical_root_peer_media_for(
        &self,
        tx: &mut NativeTransaction<'_>,
        reader: &crate::runtime_contract::ProgramJobRecord,
        reference: &crate::media::MediaReference,
        cut: Option<&[crate::Message]>,
    ) -> Result<Option<crate::media::HistoricalPeerMedia>, Error> {
        use crate::runtime_contract::JobStatus;
        let stmt = self.query(
            "SELECT offer_id FROM nofy_runtime_media_handoffs_v1 WHERE reference_id=$1 ORDER BY mail_seq",
            "SELECT offer_id FROM nofy_runtime_media_handoffs_v1 WHERE reference_id=? ORDER BY mail_seq",
        );
        let rows = sqlx::query(stmt)
            .bind(reference.id())
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
        for row in rows {
            let id: String = row.try_get("offer_id").map_err(db_error)?;
            let record = self
                .load_media_handoff(tx, &id, false)
                .await?
                .ok_or_else(|| invalid("peer media receipt missing"))?;
            if record.reference_id != reference.id() {
                return Err(invalid("peer media reference index differs"));
            }
            let Some(acceptance) = &record.acceptance else {
                continue;
            };
            if record.recipient.root_run_id != record.recipient.run_id {
                continue;
            }
            let recipient_job = self
                .read_job(tx, &record.recipient.run_id, false)
                .await?
                .ok_or_else(|| invalid("peer media recipient job missing"))?;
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
                self.inherited_media_candidate(
                    tx,
                    reader,
                    &recipient_job,
                    reference,
                    Some((acceptance.message_index, &acceptance.view_digest)),
                )
                .await?
            };
            if !eligible {
                continue;
            }
            let delivery = super::mailbox::read_delivery_unlocked(self, tx, &record.recipient, &id)
                .await?
                .ok_or_else(|| invalid("accepted historical peer delivery missing"))?;
            record.verify_delivery(&delivery)?;
            if delivery.status != crate::mailbox::InputStatus::Delivered
                || delivery.reason.is_some()
            {
                return Err(invalid(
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
}
