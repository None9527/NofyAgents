//! Native asynchronous mailbox. Producer admission shares the original thread
//! lock with the run lifecycle; consumers additionally hold the root lease.
use super::*;
use crate::mailbox::{
    InputAddress, InputInbox, InputKind, InputStatus, MailDelivery, MailEnvelope, MailboxSender,
};

pub(super) async fn resolve_media_recipient(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    root_run_id: &str,
    run_id: &str,
) -> Result<InputAddress, Error> {
    let (thread_id, agent) = if root_run_id == run_id {
        let (_, root) = core.lock_run_thread(tx, root_run_id).await?;
        if root.record.run_id != root_run_id || !root.record.snapshot.is_agent() {
            return Err(invalid("invalid peer media root recipient"));
        }
        (
            root.record.thread_id,
            root.record.snapshot.name().to_string(),
        )
    } else {
        let child = core
            .read_child(tx, root_run_id, run_id)
            .await?
            .ok_or_else(|| invalid("peer media child recipient missing"))?;
        if child.root_run_id != root_run_id
            || child.run_id != run_id
            || child.kind.as_deref().is_some_and(|kind| kind != "agent")
        {
            return Err(invalid("invalid peer media child recipient"));
        }
        (child.thread_id, child.agent_name)
    };
    let address = InputAddress {
        root_run_id: root_run_id.into(),
        run_id: run_id.into(),
        thread_id,
        agent,
    };
    recipient(core, tx, &address, false, true).await?;
    Ok(address)
}

fn terminal(status: &str) -> bool {
    matches!(status, "completed" | "refused" | "truncated")
}
async fn recipient(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    address: &InputAddress,
    active: bool,
    mail: bool,
) -> Result<(String, String), Error> {
    address.key()?;
    let (thread, run) = core.lock_run_thread(tx, &address.root_run_id).await?;
    if active {
        if run.record.status == "abandoned" || thread.abandoned.is_some() {
            return Err(invalid("run was abandoned; its thread is sealed"));
        }
        if thread.active != address.root_run_id {
            return Err(invalid("a newer run owns the input thread"));
        }
    }
    let status = if address.run_id == address.root_run_id {
        if run.record.thread_id != address.thread_id || run.record.snapshot.name() != address.agent
        {
            return Err(invalid("mailbox root recipient mismatch"));
        }
        if mail && !run.record.snapshot.is_agent() {
            return Err(invalid(
                "model-free root accepts cancellation, not Agent mail",
            ));
        }
        run.record.status
    } else {
        let child = core
            .read_child(tx, &address.root_run_id, &address.run_id)
            .await?
            .ok_or_else(|| invalid("mailbox recipient is not a recorded child"))?;
        if child.thread_id != address.thread_id
            || child.agent_name != address.agent
            || child.root_run_id != address.root_run_id
        {
            return Err(invalid("mailbox child recipient mismatch"));
        }
        if active && child.kind.as_deref().is_some_and(|kind| kind != "agent") {
            return Err(invalid(
                "this control/tool node is not an Agent mailbox recipient",
            ));
        }
        child.status
    };
    Ok((run.thread, status))
}
fn decode_delivery(
    row: &sqlx::any::AnyRow,
    address: &InputAddress,
    input_id: Option<&str>,
) -> Result<MailDelivery, Error> {
    let key: String = row.try_get("address_key").map_err(db_error)?;
    let id: String = row.try_get("input_id").map_err(db_error)?;
    let sequence: i64 = row.try_get("mail_seq").map_err(db_error)?;
    let digest: String = row.try_get("digest").map_err(db_error)?;
    let envelope: MailEnvelope = decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
    let status = match row
        .try_get::<String, _>("status")
        .map_err(db_error)?
        .as_str()
    {
        "pending" => InputStatus::Pending,
        "claimed" => InputStatus::Claimed,
        "delivered" => InputStatus::Delivered,
        "rejected" => InputStatus::Rejected,
        _ => return Err(invalid("unknown mailbox status")),
    };
    if sequence <= 0
        || key != address.key()?
        || envelope.address.key()? != key
        || envelope.input_id != id
        || input_id.is_some_and(|wanted| wanted != id)
    {
        return Err(invalid("mailbox delivery identity changed"));
    }
    let delivery = MailDelivery {
        sequence: sequence as u64,
        digest,
        envelope,
        status,
        reason: row.try_get("reason").map_err(db_error)?,
    };
    delivery.validate()?;
    Ok(delivery)
}
async fn verify_address(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    address: &InputAddress,
    create: bool,
) -> Result<bool, Error> {
    let key = address.key()?;
    let hash = digest_key(&key);
    if create {
        let stmt = core.query(
            concat!(
                "INSERT INTO nofy_runtime_addresses_v1(address_hash,addre",
                "ss_key,root_id) VALUES($1,$2,$3) ON ",
                "CONFLICT(address_hash) DO NOTHING",
            ),
            concat!(
                "INSERT INTO nofy_runtime_addresses_v1(address_hash,addre",
                "ss_key,root_id) VALUES(?,?,?) ON DUPLICATE KEY UPDATE ",
                "address_hash=address_hash",
            ),
        );
        sqlx::query(stmt)
            .bind(&hash)
            .bind(&key)
            .bind(&address.root_run_id)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
    }
    let stmt = core.query(
        concat!(
            "SELECT address_key,root_id FROM ",
            "nofy_runtime_addresses_v1 WHERE address_hash=$1 FOR ",
            "UPDATE",
        ),
        concat!(
            "SELECT address_key,root_id FROM ",
            "nofy_runtime_addresses_v1 WHERE address_hash=? FOR ",
            "UPDATE",
        ),
    );
    let Some(row) = sqlx::query(stmt)
        .bind(hash)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
    else {
        return Ok(false);
    };
    let original: String = row.try_get("address_key").map_err(db_error)?;
    let root: String = row.try_get("root_id").map_err(db_error)?;
    if original != key || root != address.root_run_id {
        return Err(invalid("mailbox address identity changed"));
    }
    Ok(true)
}
pub(super) async fn read_delivery(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    address: &InputAddress,
    id: &str,
) -> Result<Option<MailDelivery>, Error> {
    read_delivery_with_lock(core, tx, address, id, true).await
}

/// Accepted deliveries in historical reads are immutable; do not lock a
/// foreign branch's mailbox rows merely to inspect its acceptance.
pub(super) async fn read_delivery_unlocked(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    address: &InputAddress,
    id: &str,
) -> Result<Option<MailDelivery>, Error> {
    read_delivery_with_lock(core, tx, address, id, false).await
}
async fn read_delivery_with_lock(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    address: &InputAddress,
    id: &str,
    lock: bool,
) -> Result<Option<MailDelivery>, Error> {
    let stmt = if lock {
        core.query(
            concat!(
                "SELECT address_key,input_id,mail_seq,digest,payload,stat",
                "us,reason FROM nofy_runtime_mailbox_v1 WHERE ",
                "address_hash=$1 AND input_hash=$2 FOR UPDATE",
            ),
            concat!(
                "SELECT address_key,input_id,mail_seq,digest,payload,stat",
                "us,reason FROM nofy_runtime_mailbox_v1 WHERE ",
                "address_hash=? AND input_hash=? FOR UPDATE",
            ),
        )
    } else {
        core.query(
        "SELECT address_key,input_id,mail_seq,digest,payload,status,reason FROM nofy_runtime_mailbox_v1 WHERE address_hash=$1 AND input_hash=$2",
        "SELECT address_key,input_id,mail_seq,digest,payload,status,reason FROM nofy_runtime_mailbox_v1 WHERE address_hash=? AND input_hash=?",
    )
    };
    let row = sqlx::query(stmt)
        .bind(digest_key(&address.key()?))
        .bind(digest_key(id))
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?;
    row.map(|row| decode_delivery(&row, address, Some(id)))
        .transpose()
}
/// Read the immutable delivered evidence without taking foreign session or
/// address writer locks. The catalog independently verifies status and proof.
pub(super) async fn verify_active_media_recipient(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    lease: &crate::lease::Lease,
    address: &InputAddress,
) -> Result<(), Error> {
    let (root_key, status) = recipient(core, tx, address, true, true).await?;
    if root_key != lease.key() || status != "running" {
        return Err(invalid("media operation is not the active recipient"));
    }
    Ok(())
}

pub(super) async fn media_delivery(
    core: &NetworkRuntimeCore,
    tx: &mut NativeTransaction<'_>,
    origin: &crate::media::MailboxMediaOrigin,
) -> Result<MailDelivery, Error> {
    let stmt = core.query(
        "SELECT address_key,input_id,mail_seq,digest,payload,status,reason FROM nofy_runtime_mailbox_v1 WHERE address_hash=$1 AND input_hash=$2",
        "SELECT address_key,input_id,mail_seq,digest,payload,status,reason FROM nofy_runtime_mailbox_v1 WHERE address_hash=? AND input_hash=?",
    );
    let row = sqlx::query(stmt)
        .bind(digest_key(&origin.address.key()?))
        .bind(digest_key(&origin.input_id))
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
        .ok_or_else(|| invalid("mailbox media receipt missing"))?;
    decode_delivery(&row, &origin.address, Some(&origin.input_id))
}

async fn require_fenced_recipient(
    state: &NetworkFencedState,
    tx: &mut NativeTransaction<'_>,
    address: &InputAddress,
    mail: bool,
) -> Result<(), Error> {
    state.core.check_lease(tx, &state.proof).await?;
    let (thread, _) = recipient(&state.core, tx, address, true, mail).await?;
    if thread != state.proof.key() {
        return Err(invalid("mailbox control belongs to another root lease"));
    }
    Ok(())
}

impl NetworkRuntimeCore {
    /// Same mailbox transaction and capacity/idempotence predicates as public
    /// input. The peer issuer adds its native receipt atomically.
    pub(super) async fn submit_mail_in_transaction(
        &self,
        tx: &mut NativeTransaction<'_>,
        envelope: MailEnvelope,
    ) -> Result<MailDelivery, Error> {
        let digest = envelope.fingerprint()?;
        let key = envelope.address.key()?;
        let payload = encode(&envelope)?;
        let hash = digest_key(&key);
        recipient(self, tx, &envelope.address, false, true).await?;
        if !verify_address(self, tx, &envelope.address, true).await? {
            return Err(invalid("mailbox address missing"));
        }
        if let Some(old) = read_delivery(self, tx, &envelope.address, &envelope.input_id).await? {
            if old.digest != digest {
                return Err(invalid("input ID reused with different payload"));
            }
            self.publish_media_sources(
                tx,
                crate::media::mailbox_media_references(&envelope)?,
                false,
            )
            .await?;
            return Ok(old);
        }
        let (_, status) = recipient(self, tx, &envelope.address, true, true).await?;
        if terminal(&status) {
            return Err(invalid(
                "completed run does not accept in-turn mailbox inputs; submit a new turn",
            ));
        }
        let stmt = self.query(
            concat!(
                "SELECT COUNT(*) AS total,CAST(COALESCE(SUM(CASE WHEN ",
                "status IN('pending','claimed') THEN 1 ELSE 0 END),0) AS ",
                "BIGINT) AS pending,CAST(COALESCE(SUM(CASE WHEN status ",
                "IN('pending','claimed') THEN OCTET_LENGTH(payload) ELSE ",
                "0 END),0) AS BIGINT) AS bytes FROM ",
                "nofy_runtime_mailbox_v1 WHERE address_hash=$1",
            ),
            concat!(
                "SELECT COUNT(*) AS total,CAST(COALESCE(SUM(CASE WHEN ",
                "status IN('pending','claimed') THEN 1 ELSE 0 END),0) AS ",
                "SIGNED) AS pending,CAST(COALESCE(SUM(CASE WHEN status ",
                "IN('pending','claimed') THEN OCTET_LENGTH(payload) ELSE ",
                "0 END),0) AS SIGNED) AS bytes FROM ",
                "nofy_runtime_mailbox_v1 WHERE address_hash=?",
            ),
        );
        let counts = sqlx::query(stmt)
            .bind(&hash)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        let total: i64 = counts.try_get("total").map_err(db_error)?;
        let pending: i64 = counts.try_get("pending").map_err(db_error)?;
        let bytes: i64 = counts.try_get("bytes").map_err(db_error)?;
        if total < 0
            || pending < 0
            || bytes < 0
            || total >= 8192
            || pending >= 1024
            || (bytes as u64).saturating_add(payload.len() as u64) > 8 * 1024 * 1024
        {
            return Err(invalid("mailbox capacity exceeded"));
        }
        self.publish_media_sources(tx, crate::media::mailbox_media_references(&envelope)?, true)
            .await?;
        let sequence = self.checked_sequence(tx, "mail").await?;
        let stmt = self.query(
            concat!(
                "INSERT INTO nofy_runtime_mailbox_v1(address_hash,address",
                "_key,input_hash,input_id,root_hash,mail_seq,digest,paylo",
                "ad,status) VALUES($1,$2,$3,$4,$5,$6,$7,$8,'pending')",
            ),
            concat!(
                "INSERT INTO nofy_runtime_mailbox_v1(address_hash,address",
                "_key,input_hash,input_id,root_hash,mail_seq,digest,paylo",
                "ad,status) VALUES(?,?,?,?,?,?,?,?,'pending')",
            ),
        );
        sqlx::query(stmt)
            .bind(hash)
            .bind(key)
            .bind(digest_key(&envelope.input_id))
            .bind(&envelope.input_id)
            .bind(digest_key(&envelope.address.root_run_id))
            .bind(sequence)
            .bind(&digest)
            .bind(payload)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        Ok(MailDelivery {
            sequence: sequence as u64,
            digest,
            envelope,
            status: InputStatus::Pending,
            reason: None,
        })
    }
}

#[async_trait::async_trait]
impl MailboxSender for NetworkRuntimeCore {
    async fn submit(&self, envelope: MailEnvelope) -> Result<MailDelivery, Error> {
        if matches!(&envelope.input, crate::mailbox::MailInput::PeerMedia { .. }) {
            return Err(Error::Composition(
                "peer media requires native handoff authority".into(),
            ));
        }
        let mut tx = self.begin().await?;
        let delivery = self.submit_mail_in_transaction(&mut tx, envelope).await?;
        tx.commit().await?;
        Ok(delivery)
    }
    async fn input_status(
        &self,
        address: &InputAddress,
        input_id: &str,
    ) -> Result<Option<MailDelivery>, Error> {
        let mut tx = self.begin().await?;
        recipient(self, &mut tx, address, false, true).await?;
        if !verify_address(self, &mut tx, address, false).await? {
            return Ok(None);
        }
        let result = read_delivery(self, &mut tx, address, input_id).await?;
        tx.commit().await?;
        Ok(result)
    }
    async fn cancel(&self, address: &InputAddress, command_id: &str) -> Result<u64, Error> {
        let mut tx = self.begin().await?;
        let cursor = self.cancel_in_tx(&mut tx, address, command_id).await?;
        tx.commit().await?;
        Ok(cursor)
    }
}
impl NetworkRuntimeCore {
    pub(super) async fn cancel_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        address: &InputAddress,
        command_id: &str,
    ) -> Result<u64, Error> {
        let key = address.key()?;
        if command_id.trim().is_empty() || command_id.len() > 256 {
            return Err(Error::Composition("cancel ID must be 1..=256 bytes".into()));
        }
        recipient(self, tx, address, false, false).await?;
        if !verify_address(self, tx, address, true).await? {
            return Err(invalid("mailbox address missing"));
        }
        let hash = digest_key(&key);
        let cmd_hash = digest_key(command_id);
        let stmt = self.query(
            concat!(
                "SELECT scope_key,command_id,root_id,kind,address_key,com",
                "mand_seq FROM nofy_runtime_commands_v1 WHERE ",
                "scope_hash=$1 AND command_hash=$2 FOR UPDATE",
            ),
            concat!(
                "SELECT scope_key,command_id,root_id,kind,address_key,com",
                "mand_seq FROM nofy_runtime_commands_v1 WHERE ",
                "scope_hash=? AND command_hash=? FOR UPDATE",
            ),
        );
        if let Some(row) = sqlx::query(stmt)
            .bind(&hash)
            .bind(&cmd_hash)
            .fetch_optional(&mut **tx)
            .await
            .map_err(db_error)?
        {
            let scope: String = row.try_get("scope_key").map_err(db_error)?;
            let command: String = row.try_get("command_id").map_err(db_error)?;
            let root: String = row.try_get("root_id").map_err(db_error)?;
            let kind: String = row.try_get("kind").map_err(db_error)?;
            let original: Option<String> = row.try_get("address_key").map_err(db_error)?;
            let seq: i64 = row.try_get("command_seq").map_err(db_error)?;
            if scope != key
                || command != command_id
                || root != address.root_run_id
                || kind != "cancel"
                || original.as_deref() != Some(&key)
                || seq <= 0
            {
                return Err(invalid("cancel command identity changed"));
            }
            return Ok(seq as u64);
        }
        let (_, status) = recipient(self, tx, address, true, false).await?;
        if terminal(&status) {
            return Err(invalid("cannot cancel a completed run"));
        }
        let stmt = self.query(
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_commands_v1 WHERE ",
                "scope_hash=$1 AND kind='cancel'",
            ),
            concat!(
                "SELECT COUNT(*) FROM nofy_runtime_commands_v1 WHERE ",
                "scope_hash=? AND kind='cancel'",
            ),
        );
        let total: i64 = sqlx::query_scalar(stmt)
            .bind(&hash)
            .fetch_one(&mut **tx)
            .await
            .map_err(db_error)?;
        if !(0..8192).contains(&total) {
            return Err(invalid("cancel journal capacity exceeded"));
        }
        let digest = digest_key(&format!("{key}:{command_id}"));
        let sequence = self.checked_sequence(tx, "command").await?;
        let stmt = self.query(
            concat!(
                "INSERT INTO nofy_runtime_commands_v1(scope_hash,scope_ke",
                "y,command_hash,command_id,root_hash,root_id,command_seq,",
                "kind,address_hash,address_key,acknowledged,digest,payloa",
                "d) VALUES($1,$2,$3,$4,$5,$6,$7,'cancel',$8,$9,0,$10,'{}'",
                ")",
            ),
            concat!(
                "INSERT INTO nofy_runtime_commands_v1(scope_hash,scope_ke",
                "y,command_hash,command_id,root_hash,root_id,command_seq,",
                "kind,address_hash,address_key,acknowledged,digest,payloa",
                "d) VALUES(?,?,?,?,?,?,?,'cancel',?,?,0,?,'{}')",
            ),
        );
        sqlx::query(stmt)
            .bind(&hash)
            .bind(&key)
            .bind(cmd_hash)
            .bind(command_id)
            .bind(digest_key(&address.root_run_id))
            .bind(&address.root_run_id)
            .bind(sequence)
            .bind(&hash)
            .bind(&key)
            .bind(digest)
            .execute(&mut **tx)
            .await
            .map_err(db_error)?;
        tx.work_change(
            &address.root_run_id,
            &address.run_id,
            "cancel_requested",
            None,
        )?;
        Ok(sequence as u64)
    }
}

impl NetworkRuntimeCore {
    pub(super) async fn reject_root_inputs_in_tx(
        &self,
        tx: &mut NativeTransaction<'_>,
        root: &str,
        reason: &str,
        now: u64,
    ) -> Result<u64, Error> {
        let stmt = self.query(
            concat!(
                "SELECT address_hash,address_key,input_hash,input_id,mail",
                "_seq,digest,payload,status,reason FROM ",
                "nofy_runtime_mailbox_v1 WHERE root_hash=$1 AND status ",
                "IN('pending','claimed') ORDER BY mail_seq LIMIT 32769 ",
                "FOR UPDATE",
            ),
            concat!(
                "SELECT address_hash,address_key,input_hash,input_id,mail",
                "_seq,digest,payload,status,reason FROM ",
                "nofy_runtime_mailbox_v1 WHERE root_hash=? AND status ",
                "IN('pending','claimed') ORDER BY mail_seq LIMIT 32769 ",
                "FOR UPDATE",
            ),
        );
        let rows = sqlx::query(stmt)
            .bind(digest_key(root))
            .fetch_all(&mut **tx)
            .await
            .map_err(db_error)?;
        if rows.len() > 32768 {
            return Err(invalid(
                "abandoned input journal exceeds native batch limit",
            ));
        }
        let mut events = Vec::with_capacity(rows.len());
        for row in rows {
            let e: MailEnvelope = decode(&row.try_get::<String, _>("payload").map_err(db_error)?)?;
            let addr = &e.address;
            if addr.root_run_id != root
                || row.try_get::<String, _>("address_hash").map_err(db_error)?
                    != digest_key(&addr.key()?)
                || row.try_get::<String, _>("input_hash").map_err(db_error)?
                    != digest_key(&e.input_id)
            {
                return Err(invalid("abandonment input identity changed"));
            }
            let d = decode_delivery(&row, addr, Some(&e.input_id))?;
            let seq =
                i64::try_from(d.sequence).map_err(|_| invalid("input sequence out of range"))?;
            let stmt = self.query(
                concat!(
                    "UPDATE nofy_runtime_mailbox_v1 SET ",
                    "status='rejected',reason=$1 WHERE mail_seq=$2 AND ",
                    "status IN('pending','claimed')",
                ),
                concat!(
                    "UPDATE nofy_runtime_mailbox_v1 SET ",
                    "status='rejected',reason=? WHERE mail_seq=? AND status ",
                    "IN('pending','claimed')",
                ),
            );
            let changed = sqlx::query(stmt)
                .bind(reason)
                .bind(seq)
                .execute(&mut **tx)
                .await
                .map_err(db_error)?
                .rows_affected();
            if changed != 1 {
                return Err(invalid("abandonment input changed"));
            }
            events.push((
                crate::events::EventEnvelope {
                    version: 1,
                    cursor: 0,
                    timestamp_ms: now,
                    scope: crate::events::EventScope {
                        root_run_id: root.into(),
                        run_id: addr.run_id.clone(),
                        thread_id: addr.thread_id.clone(),
                        parent_run_id: None,
                        node_id: None,
                        agent: addr.agent.clone(),
                    },
                    event: crate::events::RunEvent::Input {
                        input_id: e.input_id,
                        sequence: d.sequence,
                        kind: e.input.kind(),
                        status: InputStatus::Rejected,
                        reason: Some(reason.into()),
                    },
                },
                None,
            ));
        }
        let count = events.len() as u64;
        self.append_events_in_tx(tx, root, events).await?;
        Ok(count)
    }
}

#[async_trait::async_trait]
impl InputInbox for NetworkFencedState {
    fn identity(&self) -> String {
        format!("network-mailbox-v1:{}", self.core.authority_identity())
    }
    fn is_durable(&self) -> bool {
        true
    }
    async fn claim(
        &self,
        address: &InputAddress,
        kind: InputKind,
    ) -> Result<Option<MailDelivery>, Error> {
        let mut tx = self.core.begin().await?;
        require_fenced_recipient(self, &mut tx, address, true).await?;
        if !verify_address(&self.core, &mut tx, address, false).await? {
            return Ok(None);
        }
        let key = address.key()?;
        let hash = digest_key(&key);
        let stmt = self.core.query(
            concat!(
                "SELECT address_key,input_id,mail_seq,digest,payload,stat",
                "us,reason FROM nofy_runtime_mailbox_v1 WHERE ",
                "address_hash=$1 AND status IN('pending','claimed') ",
                "ORDER BY mail_seq LIMIT 1025 FOR UPDATE",
            ),
            concat!(
                "SELECT address_key,input_id,mail_seq,digest,payload,stat",
                "us,reason FROM nofy_runtime_mailbox_v1 WHERE ",
                "address_hash=? AND status IN('pending','claimed') ORDER ",
                "BY mail_seq LIMIT 1025 FOR UPDATE",
            ),
        );
        let rows = sqlx::query(stmt)
            .bind(&hash)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        if rows.len() > 1024 {
            return Err(invalid("mailbox pending capacity exceeded"));
        }
        let mut selected = None;
        for row in rows {
            let mut current = decode_delivery(&row, address, None)?;
            let candidate = current.envelope.input.kind();
            if candidate == kind {
                let stmt = self.core.query(
                    concat!(
                        "UPDATE nofy_runtime_mailbox_v1 SET status='claimed' ",
                        "WHERE address_hash=$1 AND mail_seq=$2",
                    ),
                    concat!(
                        "UPDATE nofy_runtime_mailbox_v1 SET status='claimed' ",
                        "WHERE address_hash=? AND mail_seq=?",
                    ),
                );
                let seq = i64::try_from(current.sequence)
                    .map_err(|_| invalid("mailbox sequence out of range"))?;
                sqlx::query(stmt)
                    .bind(&hash)
                    .bind(seq)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_error)?;
                current.status = InputStatus::Claimed;
                selected = Some(current);
                break;
            }
            if candidate == InputKind::Tool {
                break;
            }
        }
        self.core.check_lease(&mut tx, &self.proof).await?;
        tx.commit().await?;
        Ok(selected)
    }
    async fn acknowledge(
        &self,
        delivery: &MailDelivery,
        rejection: Option<String>,
    ) -> Result<(), Error> {
        delivery.validate()?;
        if rejection.as_ref().is_some_and(|r| r.len() > 4096) {
            return Err(Error::Composition("input rejection exceeds 4 KiB".into()));
        }
        let mut tx = self.core.begin().await?;
        let address = &delivery.envelope.address;
        require_fenced_recipient(self, &mut tx, address, true).await?;
        if !verify_address(&self.core, &mut tx, address, false).await? {
            return Err(invalid("mailbox address missing"));
        }
        let old = read_delivery(&self.core, &mut tx, address, &delivery.envelope.input_id)
            .await?
            .ok_or_else(|| invalid("mailbox receipt missing"))?;
        if old.digest != delivery.digest || old.sequence != delivery.sequence {
            return Err(invalid("mailbox ack payload mismatch"));
        }
        let expected = if rejection.is_some() {
            InputStatus::Rejected
        } else {
            InputStatus::Delivered
        };
        if old.status == expected && old.reason == rejection {
            if rejection.is_none() {
                self.core.confirm_mailbox_media(&mut tx, &old, true).await?;
            }
            return Ok(());
        }
        if old.status != InputStatus::Claimed {
            return Err(invalid("input ack requires the original claimed delivery"));
        }
        if rejection.is_none() {
            self.core
                .confirm_mailbox_media(&mut tx, &old, false)
                .await?;
        }
        let status = if rejection.is_some() {
            "rejected"
        } else {
            "delivered"
        };
        let stmt = self.core.query(
            concat!(
                "UPDATE nofy_runtime_mailbox_v1 SET status=$1,reason=$2 ",
                "WHERE address_hash=$3 AND mail_seq=$4",
            ),
            concat!(
                "UPDATE nofy_runtime_mailbox_v1 SET status=?,reason=? ",
                "WHERE address_hash=? AND mail_seq=?",
            ),
        );
        let sequence =
            i64::try_from(old.sequence).map_err(|_| invalid("mailbox sequence out of range"))?;
        let changed = sqlx::query(stmt)
            .bind(status)
            .bind(rejection)
            .bind(digest_key(&address.key()?))
            .bind(sequence)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?
            .rows_affected();
        if changed != 1 {
            return Err(invalid("mailbox receipt changed"));
        }
        self.core.check_lease(&mut tx, &self.proof).await?;
        tx.commit().await
    }
    async fn pending_cancel(&self, address: &InputAddress) -> Result<Option<u64>, Error> {
        let mut tx = self.core.begin().await?;
        require_fenced_recipient(self, &mut tx, address, false).await?;
        if !verify_address(&self.core, &mut tx, address, false).await? {
            return Ok(None);
        }
        let key = address.key()?;
        let stmt = self.core.query(
            concat!(
                "SELECT command_seq,address_key FROM ",
                "nofy_runtime_commands_v1 WHERE kind='cancel' AND ",
                "address_hash=$1 AND acknowledged=0 ORDER BY command_seq ",
                "DESC LIMIT 1 FOR UPDATE",
            ),
            concat!(
                "SELECT command_seq,address_key FROM ",
                "nofy_runtime_commands_v1 WHERE kind='cancel' AND ",
                "address_hash=? AND acknowledged=0 ORDER BY command_seq ",
                "DESC LIMIT 1 FOR UPDATE",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(digest_key(&key))
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?;
        let result = row
            .map(|r| {
                let seq: i64 = r.try_get("command_seq").map_err(db_error)?;
                let original: Option<String> = r.try_get("address_key").map_err(db_error)?;
                if seq <= 0 || original.as_deref() != Some(&key) {
                    return Err(invalid("cancel recipient identity changed"));
                }
                Ok(seq as u64)
            })
            .transpose()?;
        self.core.check_lease(&mut tx, &self.proof).await?;
        tx.commit().await?;
        Ok(result)
    }
    async fn acknowledge_cancel(&self, address: &InputAddress, through: u64) -> Result<(), Error> {
        let through = i64::try_from(through).map_err(|_| invalid("cancel cursor out of range"))?;
        let mut tx = self.core.begin().await?;
        require_fenced_recipient(self, &mut tx, address, false).await?;
        if !verify_address(&self.core, &mut tx, address, false).await? {
            return Err(invalid("cancel recipient missing"));
        }
        let key = address.key()?;
        let hash = digest_key(&key);
        let stmt = self.core.query(
            concat!(
                "SELECT address_key FROM nofy_runtime_commands_v1 WHERE ",
                "kind='cancel' AND address_hash=$1 AND command_seq=$2 ",
                "FOR UPDATE",
            ),
            concat!(
                "SELECT address_key FROM nofy_runtime_commands_v1 WHERE ",
                "kind='cancel' AND address_hash=? AND command_seq=? FOR ",
                "UPDATE",
            ),
        );
        let row = sqlx::query(stmt)
            .bind(&hash)
            .bind(through)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?
            .ok_or_else(|| invalid("cancel resume cursor does not exist for this recipient"))?;
        let original: Option<String> = row.try_get("address_key").map_err(db_error)?;
        if original.as_deref() != Some(&key) {
            return Err(invalid("cancel recipient identity changed"));
        }
        let stmt = self.core.query(
            concat!(
                "UPDATE nofy_runtime_commands_v1 SET acknowledged=1 ",
                "WHERE kind='cancel' AND address_hash=$1 AND ",
                "command_seq<=$2 AND acknowledged=0",
            ),
            concat!(
                "UPDATE nofy_runtime_commands_v1 SET acknowledged=1 ",
                "WHERE kind='cancel' AND address_hash=? AND ",
                "command_seq<=? AND acknowledged=0",
            ),
        );
        let changed = sqlx::query(stmt)
            .bind(hash)
            .bind(through)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?
            .rows_affected();
        for _ in 0..changed {
            tx.work_change(
                &address.root_run_id,
                &address.run_id,
                "cancel_acknowledged",
                None,
            )?;
        }
        self.core.check_lease(&mut tx, &self.proof).await?;
        tx.commit().await
    }
}
