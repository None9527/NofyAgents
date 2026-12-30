use super::*;
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
use crate::media::{MediaInventoryEntry, MediaInventorySourceState, MediaInventoryWriterState};

#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
pub(crate) async fn catalog_contract(
    catalog: &dyn MediaStageCatalog,
    authority: &str,
) -> MediaStageTicket {
    use crate::media::{LocalMediaBlobStore, MediaBlobStore};
    use futures::stream;
    let ticket = MediaStageTicket::fresh(
        authority.to_owned(),
        "test-media-store".into(),
        JobMediaOrigin {
            run_id: "test-run".into(),
            thread_id: "test-thread".into(),
            attachment_index: 0,
        },
        "image/png".into(),
    )
    .unwrap();
    use MediaStageCommand as Command;
    assert!(catalog.media_stage(&ticket).await.unwrap().is_none());
    let (a, b) = tokio::join!(
        catalog.mutate_media_stage(&ticket, Command::Reserve),
        catalog.mutate_media_stage(&ticket, Command::Reserve)
    );
    let initial = a.unwrap();
    assert_eq!(initial, b.unwrap());
    assert_eq!(initial.state(), &MediaStageState::Reserved);
    assert!(!initial.writer_closed());
    let legacy_payload = serde_json::to_value(&initial).unwrap();
    assert!(legacy_payload.get("writer_lifecycle").is_none());
    assert_eq!(
        serde_json::from_value::<MediaStage>(legacy_payload).unwrap(),
        initial
    );
    let wrong = MediaStageTicket {
        writer: MediaIncarnation::new(),
        ..ticket.clone()
    };
    assert!(
        catalog
            .mutate_media_stage(&wrong, Command::Reserve)
            .await
            .is_err()
    );
    assert!(catalog.media_stage(&wrong).await.is_err());
    // A conflict on reference_id alone must not be accepted as an
    // idempotent replay of a different incarnation.
    let alias = MediaStageTicket {
        incarnation: MediaIncarnation::new(),
        ..ticket.clone()
    };
    assert!(
        catalog
            .mutate_media_stage(&alias, Command::Reserve)
            .await
            .is_err()
    );
    assert!(catalog.media_stage(&alias).await.unwrap().is_none());
    assert_eq!(
        catalog.media_stage(&ticket).await.unwrap(),
        Some(initial.clone())
    );

    let dir = tempfile::tempdir().unwrap();
    let bytes = LocalMediaBlobStore::open(&dir.path().join("media")).unwrap();
    let blob = bytes
        .ingest(
            ticket.incarnation(),
            Box::pin(stream::iter([Ok(b"media bytes".to_vec())])),
            None,
        )
        .await
        .unwrap();
    let verified = catalog
        .mutate_media_stage(&ticket, Command::Verify(blob.clone()))
        .await
        .unwrap();
    assert_eq!(
        verified.state(),
        &MediaStageState::Verified { blob: blob.clone() }
    );
    assert!(
        !verified.writer_closed(),
        "legacy Verify is not closure evidence"
    );
    assert!(
        catalog
            .mutate_media_stage(
                &ticket,
                Command::VerifyClosed {
                    receipt: MediaWriterClosure::attest_completed(&ticket, &blob).unwrap(),
                    blob: blob.clone(),
                }
            )
            .await
            .is_err(),
        "legacy reservation must not acquire fresh closure"
    );
    assert_eq!(
        catalog
            .mutate_media_stage(&ticket, Command::Verify(blob.clone()))
            .await
            .unwrap(),
        verified
    );
    assert_eq!(
        catalog
            .mutate_media_stage(&ticket, Command::Reserve)
            .await
            .unwrap(),
        verified
    );
    let false_receipt = MediaBlob::from_verified_parts(
        ticket.incarnation().clone(),
        "a".repeat(64),
        blob.byte_len(),
        blob.chunk_sha256().to_owned(),
    )
    .unwrap();
    assert!(
        catalog
            .mutate_media_stage(&ticket, Command::Verify(false_receipt))
            .await
            .is_err()
    );
    let wrong_authority = MediaStageTicket {
        authority: "other-authority".into(),
        ..ticket.clone()
    };
    assert!(catalog.media_stage(&wrong_authority).await.is_err());

    let (settled, late) = tokio::join!(
        catalog.mutate_media_stage(&ticket, Command::Abandon),
        catalog.mutate_media_stage(&ticket, Command::Verify(blob.clone()))
    );
    let expected = MediaStageState::Abandoned {
        verified: Some(blob.clone()),
    };
    assert_eq!(settled.unwrap().state(), &expected);
    if let Ok(late) = late {
        assert_eq!(late, verified);
    }
    let retired = catalog.media_stage(&ticket).await.unwrap().unwrap();
    assert_eq!(retired.state(), &expected);
    assert!(
        catalog
            .mutate_media_stage(&ticket, Command::Verify(blob))
            .await
            .is_err()
    );
    assert_eq!(
        catalog
            .mutate_media_stage(&ticket, Command::Reserve)
            .await
            .unwrap(),
        retired
    );
    physical_ingress_contract(catalog, authority).await;
    ticket
}

/// An independent cold-root fixture: a persisted typed reference is a
/// conservative pin even for a stage that cannot publish, and an archived
/// prefix must not disappear from diagnostics when a hot tail changes.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) async fn checkpoint_evidence_contract(
    catalog: &(impl MediaStageCatalog + crate::Checkpointer),
    authority: &str,
) -> String {
    use crate::media::{CheckpointMediaPosition as Position, LocalMediaBlobStore};
    use crate::{Checkpoint, InputPart, Message, ModelRequest, RunState};
    let dir = tempfile::tempdir().unwrap();
    let backend = LocalMediaBlobStore::open(&dir.path().join("media")).unwrap();
    let ticket = MediaStageTicket::fresh(
        authority.to_owned(),
        "checkpoint-evidence-fixture".into(),
        JobMediaOrigin {
            run_id: "cold-pin-fixture".into(),
            thread_id: "cold-pin-fixture".into(),
            attachment_index: 0,
        },
        "image/png".into(),
    )
    .unwrap();
    let reference = stage_original_bytes(
        catalog,
        &backend,
        &ticket,
        Box::pin(futures::stream::iter([Ok(vec![1, 2, 3])])),
        None,
    )
    .await
    .unwrap();
    let retired = catalog
        .mutate_media_stage(&ticket, MediaStageCommand::Abandon)
        .await
        .unwrap();
    assert!(retired.writer_closed());
    assert!(matches!(
        retired.state(),
        MediaStageState::Abandoned { verified: Some(_) }
    ));
    let key = format!("media-cold-pin-{}", ticket.incarnation().as_str());
    assert!(
        catalog
            .checkpoint_media_evidence(&key)
            .await
            .unwrap()
            .is_none()
    );
    let message = Message::UserParts {
        content: vec![InputPart::Media {
            reference: reference.clone(),
        }],
    };
    let mut cp = Checkpoint {
        version: 1,
        revision: 1,
        composition: "fixture-history".into(),
        state: RunState {
            complete: true,
            messages: vec![
                message.clone(),
                Message::Assistant {
                    content: "x".repeat(100_000),
                    tool_calls: vec![],
                },
            ],
            ..Default::default()
        },
    };
    // No earlier diagnostic may override a subsequently committed cold pin.
    let no_pin = catalog.audit_media_history(reference.id()).await.unwrap();
    assert!(!no_pin.matching_checkpoints.contains(&key));
    catalog.save(&key, None, cp.clone()).await.unwrap();
    let evidence = catalog
        .checkpoint_media_evidence(&key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(evidence.revision, 1);
    assert_eq!(evidence.references.len(), 1);
    assert_eq!(evidence.references[0].reference, reference);
    assert_eq!(evidence.references[0].positions, [Position::History].into());
    assert!(!evidence.opaque_positions);
    let pins = catalog.audit_media_history(reference.id()).await.unwrap();
    assert!(pins.matching_checkpoints.contains(&key));
    assert!(!pins.matching_chunks.is_empty());
    assert!(catalog.prepare_media_reclamation(&ticket).await.is_err());
    assert!(
        catalog
            .media_stage(&ticket)
            .await
            .unwrap()
            .unwrap()
            .reclamation()
            .is_none()
    );

    cp.revision = 2;
    cp.state.complete = false;
    cp.state.messages.push(Message::User {
        content: "new tail without media".into(),
    });
    cp.state.input_progress.capture.insert(0, message.clone());
    cp.state.pending_model = Some(crate::model::PendingModel {
        operation_id: "pending-model-fixture".into(),
        request: ModelRequest {
            messages: vec![message.clone()],
            tools: vec![],
            settings: serde_json::Value::Null,
        },
        context_revisions: vec![],
    });
    catalog.save(&key, Some(1), cp.clone()).await.unwrap();
    let evidence = catalog
        .checkpoint_media_evidence(&key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(evidence.revision, 2);
    assert_eq!(
        evidence.references[0].positions,
        [
            Position::History,
            Position::CapturedInput,
            Position::PendingModel
        ]
        .into()
    );
    // A diagnostic can observe a retained descriptor without reviving an
    // abandoned source or granting access to its physical bytes.
    assert_eq!(
        catalog.media_stage(&ticket).await.unwrap().unwrap(),
        retired
    );
    let mut changed = serde_json::to_value(&reference).unwrap();
    changed["sha256"] = serde_json::json!("a".repeat(64));
    let inconsistent: MediaReference = serde_json::from_value(changed).unwrap();
    cp.revision = 3;
    cp.state
        .pending_model
        .as_mut()
        .unwrap()
        .request
        .messages
        .push(Message::UserParts {
            content: vec![InputPart::Media {
                reference: inconsistent,
            }],
        });
    catalog.save(&key, Some(2), cp.clone()).await.unwrap();
    assert!(catalog.checkpoint_media_evidence(&key).await.is_err());
    cp.revision = 4;
    cp.state
        .pending_model
        .as_mut()
        .unwrap()
        .request
        .messages
        .pop()
        .unwrap();
    catalog.save(&key, Some(3), cp).await.unwrap();
    let recovered = catalog
        .checkpoint_media_evidence(&key)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(recovered.revision, 4);
    assert_eq!(recovered.references[0].reference, reference);
    key
}

/// Native shared isolated backend contract with actual local byte deletion.
/// Both SQL backends and SQLite run precisely the same logical/physical test.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) async fn reclamation_contract<C, F, Fut>(catalog: C, authority: String, reopen: F)
where
    C: MediaStageCatalog + crate::Checkpointer + crate::runtime_contract::RuntimeAuthority,
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = C>,
{
    use crate::media::{
        LocalMediaBlobStore, MediaBlobStore, MediaRetentionObservation, MediaStoreResolver,
    };
    use crate::{Checkpoint, InputPart, Message, RunState};
    use futures::TryStreamExt;
    use std::sync::Arc;

    struct Resolver(Arc<LocalMediaBlobStore>);
    impl MediaStoreResolver for Resolver {
        fn resolve(&self, identity: &str) -> Result<Arc<dyn MediaBlobStore>, Error> {
            assert_eq!(identity, "reclamation-fixture");
            Ok(self.0.clone())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let storage = Arc::new(LocalMediaBlobStore::open(&dir.path().join("media")).unwrap());
    let resolver = Resolver(storage.clone());
    let make_ticket = || {
        MediaStageTicket::fresh(
            authority.clone(),
            "reclamation-fixture".into(),
            JobMediaOrigin {
                run_id: "reclamation-fixture".into(),
                thread_id: "reclamation-fixture".into(),
                attachment_index: 0,
            },
            "image/png".into(),
        )
        .unwrap()
    };
    let payload = b"independently verified physical media bytes".to_vec();
    let create = |bytes: Vec<u8>| {
        Box::pin(futures::stream::iter([Ok(bytes)])) as crate::media::MediaByteStream
    };
    let old = make_ticket();
    let reference = stage_original_bytes(
        &catalog,
        storage.as_ref(),
        &old,
        create(payload.clone()),
        None,
    )
    .await
    .unwrap();
    // Verified but publishable, and admitted-but-unclosed, are not garbage.
    assert!(catalog.inspect_media_reclamation(&old).await.is_err());
    assert!(catalog.prepare_media_reclamation(&old).await.is_err());
    let unknown = make_ticket();
    catalog
        .mutate_media_stage(&unknown, MediaStageCommand::ReserveFresh)
        .await
        .unwrap();
    catalog
        .mutate_media_stage(&unknown, MediaStageCommand::Abandon)
        .await
        .unwrap();
    assert!(catalog.inspect_media_reclamation(&unknown).await.is_err());
    assert!(catalog.prepare_media_reclamation(&unknown).await.is_err());

    catalog
        .mutate_media_stage(&old, MediaStageCommand::Abandon)
        .await
        .unwrap();
    // Verify the same typed source semantics used by native event and
    // reconciliation cuts; arbitrary business JSON is not a media receipt.
    {
        use crate::events::{EventEnvelope, EventScope, RunEvent};
        use crate::media::reclamation::{Candidate, event_references, tool_evidence_references};
        use crate::runtime_contract::{ChildReconciliation, SavedToolEvidence, tool_evidence_key};
        let result = serde_json::json!({"tool_id":"fixture","value":null,"model_output":[{"type":"media","reference":reference}]});
        let call = crate::ToolCall {
            id: "call".into(),
            name: "fixture".into(),
            arguments: serde_json::json!({}),
        };
        let event = RunEvent::ToolCompleted {
            call_id: call.id.clone(),
            result: result.clone(),
            is_error: false,
        };
        assert!(event_references(&event).unwrap().contains(reference.id()));
        let candidate = Candidate::new(reference.id(), &authority);
        let envelope = EventEnvelope {
            version: 1,
            cursor: 1,
            timestamp_ms: 1,
            scope: EventScope {
                root_run_id: "root".into(),
                run_id: "child".into(),
                thread_id: "thread".into(),
                parent_run_id: Some("root".into()),
                node_id: None,
                agent: "fixture".into(),
            },
            event,
        };
        assert!(candidate.event(&envelope).is_err());
        let saved = SavedToolEvidence {
            model_sequence: 1,
            receipt: ChildReconciliation {
                child_run_id: "child".into(),
                model_sequence: 1,
                call,
                result,
                is_error: false,
            },
            thread_id: "thread".into(),
            composition: "fixture".into(),
        };
        assert!(
            tool_evidence_references(&saved)
                .unwrap()
                .contains(reference.id())
        );
        let key = tool_evidence_key("root", "child", 1, "call");
        let json = serde_json::to_string(&saved).unwrap();
        let digest = crate::system::content_digest(&saved).unwrap();
        assert!(
            candidate
                .reconciliation(&key, "root", "child", "call", Some(&digest), &json)
                .is_err()
        );
        let unrelated = Candidate::new("unrelated", &authority);
        assert!(unrelated.event(&envelope).is_ok());
        assert!(
            unrelated
                .reconciliation(&key, "root", "child", "call", Some(&digest), &json)
                .is_ok()
        );
        assert!(
            unrelated
                .reconciliation(&key, "root", "wrong", "call", Some(&digest), &json)
                .is_err()
        );
    }
    let old_stage = catalog.media_stage(&old).await.unwrap().unwrap();
    let proposal = catalog.inspect_media_reclamation(&old).await.unwrap();
    assert_eq!(proposal.ticket, old);
    assert_eq!(proposal.blob.byte_len(), payload.len() as u64);
    assert_eq!(
        proposal.expected_stage_digest,
        crate::system::content_digest(&old_stage).unwrap()
    );
    assert_eq!(
        proposal.reason,
        MediaReclamationReason::ClosedNeverPublishedWithNoNativePin
    );
    assert_eq!(catalog.media_stage(&old).await.unwrap().unwrap(), old_stage);
    assert!(matches!(proposal.authority_version, 5 | 6));
    let pending = catalog.prepare_media_reclamation(&old).await.unwrap();
    assert_eq!(proposal.blob, *pending.permit().blob());
    assert!(catalog.inspect_media_reclamation(&old).await.is_err());
    assert!(!pending.confirmed());
    assert_eq!(pending.permit().blob().byte_len(), payload.len() as u64);
    assert_eq!(
        catalog.prepare_media_reclamation(&old).await.unwrap(),
        pending
    );
    assert_eq!(
        inventory_entry(&catalog, &old)
            .await
            .retention_observation(),
        MediaRetentionObservation::ReclamationPending
    );
    assert!(
        catalog
            .mutate_media_stage(&old, MediaStageCommand::ReserveFresh)
            .await
            .is_err()
    );
    assert!(
        catalog
            .mutate_media_stage(
                &old,
                MediaStageCommand::Verify(pending.permit().blob().clone())
            )
            .await
            .is_err()
    );

    let cp = |reference: MediaReference, large: bool| Checkpoint {
        version: 1,
        revision: 1,
        composition: "reclamation-fixture".into(),
        state: RunState {
            complete: true,
            messages: vec![
                Message::UserParts {
                    content: vec![InputPart::Media { reference }],
                },
                Message::Assistant {
                    content: "x".repeat(if large { 100_000 } else { 1 }),
                    tool_calls: vec![],
                },
            ],
            ..Default::default()
        },
    };
    // Post-cut raw SDK writes cannot revive a pin, including a newly sealed
    // history chunk. Same physical bytes are not an identity substitute.
    for large in [false, true] {
        let key = format!("retired-pin-{large}-{}", old.incarnation().as_str());
        assert!(
            catalog
                .save(&key, None, cp(reference.clone(), large))
                .await
                .is_err()
        );
        assert!(catalog.load(&key).await.unwrap().is_none());
    }
    let handle = crate::runtime_contract::RuntimeHandle::erase(catalog.clone());
    crate::agent::assert_retired_media_delta(&handle, reference.clone()).await;
    drop(handle);
    let before = storage
        .read_range(pending.permit().blob(), 0..payload.len() as u64)
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .concat();
    assert_eq!(before, payload);
    // Simulate physical deletion succeeded but metadata ACK was lost.
    storage.delete_incarnation(old.incarnation()).await.unwrap();
    assert!(
        storage
            .read_range(pending.permit().blob(), 0..payload.len() as u64)
            .await
            .is_err()
    );
    assert!(
        !catalog
            .media_stage(&old)
            .await
            .unwrap()
            .unwrap()
            .reclamation()
            .unwrap()
            .confirmed()
    );

    // A fresh incarnation of equal content must survive the delayed retry.
    let fresh = make_ticket();
    let fresh_reference = stage_original_bytes(
        &catalog,
        storage.as_ref(),
        &fresh,
        create(payload.clone()),
        None,
    )
    .await
    .unwrap();
    assert_eq!(fresh_reference.sha256(), reference.sha256());
    assert_ne!(fresh.incarnation(), old.incarnation());
    let fresh_stage = catalog.media_stage(&fresh).await.unwrap().unwrap();
    let MediaStageState::Verified { blob: fresh_blob } = fresh_stage.state() else {
        panic!("fresh verified original");
    };
    let fresh_blob = fresh_blob.clone();

    // Native authority reopened on new connection, no copied receipt.
    drop(catalog);
    let catalog = reopen().await;
    let restored = catalog.media_stage(&old).await.unwrap().unwrap();
    assert_eq!(restored.reclamation(), Some(&pending));
    let confirmed = reclaim_abandoned_media(&catalog, &resolver, &old)
        .await
        .unwrap();
    assert!(confirmed.confirmed());
    assert_eq!(confirmed.permit(), pending.permit());
    // Fault-inject a namespace rollback *after* the durable confirmation.
    // This is not a physical power-loss test: restore exactly the private
    // fixture's old file, as a filesystem recovery could do, then retry.
    let old_path = dir
        .path()
        .join("media")
        .join(format!("{}.blob", old.incarnation().as_str()));
    let mut restored_file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&old_path)
        .unwrap();
    std::io::Write::write_all(&mut restored_file, &payload).unwrap();
    restored_file.sync_all().unwrap();
    drop(restored_file);
    assert!(old_path.is_file());
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // Deliberately disallow FILE_SHARE_DELETE. A blocked physical
        // reconciliation must report failure even with a historical ACK.
        let hold = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(&old_path)
            .unwrap();
        assert!(
            reclaim_abandoned_media(&catalog, &resolver, &old)
                .await
                .is_err()
        );
        assert!(old_path.is_file());
        drop(hold);
    }
    assert_eq!(
        reclaim_abandoned_media(&catalog, &resolver, &old)
            .await
            .unwrap(),
        confirmed
    );
    assert!(!old_path.exists());
    assert_eq!(
        catalog
            .media_stage(&old)
            .await
            .unwrap()
            .unwrap()
            .reclamation(),
        Some(&confirmed)
    );
    let actual = storage
        .read_range(&fresh_blob, 0..payload.len() as u64)
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .concat();
    assert_eq!(actual, payload);
    assert_eq!(
        inventory_entry(&catalog, &old)
            .await
            .retention_observation(),
        MediaRetentionObservation::Reclaimed
    );

    // Competing late raw history pin and cut: exactly one wins. The cut
    // re-evaluates a fresh transaction, not an earlier inventory result.
    let racing = make_ticket();
    let racing_ref = stage_original_bytes(
        &catalog,
        storage.as_ref(),
        &racing,
        create(payload.clone()),
        None,
    )
    .await
    .unwrap();
    catalog
        .mutate_media_stage(&racing, MediaStageCommand::Abandon)
        .await
        .unwrap();
    let key = format!("concurrent-pin-{}", racing.incarnation().as_str());
    let observed = catalog.audit_media_history(racing_ref.id()).await.unwrap();
    assert!(observed.matching_checkpoints.is_empty());
    let _stale_proposal = catalog.inspect_media_reclamation(&racing).await.unwrap();
    let (permit, pin) = tokio::join!(
        catalog.prepare_media_reclamation(&racing),
        catalog.save(&key, None, cp(racing_ref, true))
    );
    assert_ne!(
        permit.is_ok(),
        pin.is_ok(),
        "one atomic cut or late pin must win"
    );
    if pin.is_ok() {
        assert!(catalog.inspect_media_reclamation(&racing).await.is_err());
        assert!(catalog.prepare_media_reclamation(&racing).await.is_err());
        assert!(
            catalog
                .media_stage(&racing)
                .await
                .unwrap()
                .unwrap()
                .reclamation()
                .is_none()
        );
    } else {
        assert!(
            reclaim_abandoned_media(&catalog, &resolver, &racing)
                .await
                .unwrap()
                .confirmed()
        );
        assert!(catalog.load(&key).await.unwrap().is_none());
    }
    // Complete the original late-pin race above under its existing clear
    // coverage fixture. Stage an independent control before introducing
    // the task journal's intentionally conservative opaque-data coverage.
    let control = make_ticket();
    stage_original_bytes(
        &catalog,
        storage.as_ref(),
        &control,
        create(b"unrelated eligible control".to_vec()),
        None,
    )
    .await
    .unwrap();
    catalog
        .mutate_media_stage(&control, MediaStageCommand::Abandon)
        .await
        .unwrap();
    let control_cut = catalog.prepare_media_reclamation(&control).await.unwrap();

    // Only a pending child's immutable fork now retains this abandoned
    // physical object. The parent checkpoint contains no media or history.
    let frozen_ticket = make_ticket();
    let frozen_reference = stage_original_bytes(
        &catalog,
        storage.as_ref(),
        &frozen_ticket,
        create(payload.clone()),
        None,
    )
    .await
    .unwrap();
    let frozen_stage = catalog.media_stage(&frozen_ticket).await.unwrap().unwrap();
    let MediaStageState::Verified { blob: frozen_blob } = frozen_stage.state() else {
        panic!("verified frozen media");
    };
    let frozen_blob = frozen_blob.clone();
    catalog
        .mutate_media_stage(&frozen_ticket, MediaStageCommand::Abandon)
        .await
        .unwrap();
    let handle = crate::runtime_contract::RuntimeHandle::erase(catalog.clone());
    let frozen_task = crate::tasks::freeze_media_task(&handle, frozen_reference.clone()).await;
    drop(handle);
    let pins = catalog
        .audit_media_history(frozen_reference.id())
        .await
        .unwrap();
    assert_eq!(pins.matching_checkpoints.len(), 1);
    assert!(!pins.matching_checkpoints.contains(&frozen_task.source_key));
    assert!(!pins.matching_chunks.is_empty());
    assert!(
        catalog
            .prepare_media_reclamation(&frozen_ticket)
            .await
            .is_err()
    );

    // Reopen a real authority after replacing the source parent root.
    drop(catalog);
    let catalog = reopen().await;
    let control_done = reclaim_abandoned_media(&catalog, &resolver, &control)
        .await
        .unwrap();
    assert!(control_done.confirmed());
    assert_eq!(control_done.permit(), control_cut.permit());

    // The independent control object was actually reclaimed, while the
    // child-only reference still resolves to the exact immutable bytes.
    let pins_after = catalog
        .audit_media_history(frozen_reference.id())
        .await
        .unwrap();
    assert_eq!(pins_after.matching_checkpoints, pins.matching_checkpoints);
    assert!(
        catalog
            .prepare_media_reclamation(&frozen_ticket)
            .await
            .is_err()
    );
    let original = storage
        .read_range(&frozen_blob, 0..payload.len() as u64)
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .concat();
    assert_eq!(original, payload);
    let handle = crate::runtime_contract::RuntimeHandle::erase(catalog.clone());
    crate::tasks::recover_frozen_media_task(&handle, frozen_task).await;

    // Existing arbitrary journal data/in-flight tool arguments have no
    // typed media coverage contract. A brand-new unrelated retirement
    // must still fail closed, even when directly audited pins are absent.
    let unknown_control = make_ticket();
    let unknown_reference = stage_original_bytes(
        &catalog,
        storage.as_ref(),
        &unknown_control,
        create(b"later opaque coverage control".to_vec()),
        None,
    )
    .await
    .unwrap();
    catalog
        .mutate_media_stage(&unknown_control, MediaStageCommand::Abandon)
        .await
        .unwrap();
    let unknown_audit = catalog
        .audit_media_history(unknown_reference.id())
        .await
        .unwrap();
    assert!(unknown_audit.matching_checkpoints.is_empty());
    assert!(unknown_audit.opaque_checkpoints > 0);
    assert!(
        catalog
            .prepare_media_reclamation(&unknown_control)
            .await
            .is_err()
    );
}

#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
async fn physical_ingress_contract(catalog: &dyn MediaStageCatalog, authority: &str) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::oneshot;
    let ticket = || {
        MediaStageTicket::fresh(
            authority.to_owned(),
            "test-media-store".into(),
            JobMediaOrigin {
                run_id: "test-ingress".into(),
                thread_id: "test-thread".into(),
                attachment_index: 0,
            },
            "image/png".into(),
        )
        .unwrap()
    };
    let dir = tempfile::tempdir().unwrap();
    let backend = crate::media::LocalMediaBlobStore::open(&dir.path().join("media")).unwrap();
    // Existing third-party implementations only implement ingest/read/delete.
    // The default must preserve content verification without implying closure.
    struct LegacyBackend<'a>(&'a crate::media::LocalMediaBlobStore);
    #[async_trait]
    impl crate::media::MediaBlobStore for LegacyBackend<'_> {
        async fn ingest(
            &self,
            incarnation: &MediaIncarnation,
            source: crate::media::MediaByteStream,
            max_bytes: Option<u64>,
        ) -> Result<MediaBlob, Error> {
            self.0.ingest(incarnation, source, max_bytes).await
        }
        async fn read_range(
            &self,
            blob: &MediaBlob,
            range: std::ops::Range<u64>,
        ) -> Result<crate::media::MediaByteStream, Error> {
            self.0.read_range(blob, range).await
        }
        async fn delete_incarnation(&self, incarnation: &MediaIncarnation) -> Result<(), Error> {
            self.0.delete_incarnation(incarnation).await
        }
    }
    let legacy = ticket();
    let source = Box::pin(futures::stream::iter([Ok(b"legacy".to_vec())]));
    stage_original_bytes(catalog, &LegacyBackend(&backend), &legacy, source, None)
        .await
        .unwrap();
    let legacy = catalog.media_stage(&legacy).await.unwrap().unwrap();
    assert!(!legacy.writer_closed());
    assert!(legacy.reference().is_ok());

    let race = ticket();
    let (entered, wait_enter) = oneshot::channel();
    let (resume, wait_resume) = oneshot::channel();
    let duplicate_polls = std::sync::Arc::new(AtomicUsize::new(0));
    let polls = duplicate_polls.clone();
    let first = Box::pin(futures::stream::once(async move {
        entered.send(()).unwrap();
        wait_resume.await.unwrap();
        Ok(b"first physical stream".to_vec())
    }));
    let duplicate = Box::pin(futures::stream::once(async move {
        polls.fetch_add(1, Ordering::SeqCst);
        Ok(b"duplicate physical stream".to_vec())
    }));
    let (first, duplicate) = tokio::join!(
        stage_original_bytes(catalog, &backend, &race, first, None),
        async {
            wait_enter.await.unwrap();
            let result = stage_original_bytes(catalog, &backend, &race, duplicate, None).await;
            resume.send(()).unwrap();
            result
        }
    );
    assert_eq!(
        duplicate_polls.load(Ordering::SeqCst),
        0,
        "duplicate must not poll input"
    );
    assert!(duplicate.is_err());
    let verified = first.unwrap();
    assert_eq!(verified.byte_len(), 21);
    let closed = catalog.media_stage(&race).await.unwrap().unwrap();
    assert!(closed.writer_closed());
    let MediaStageState::Verified { blob } = closed.state() else {
        panic!("expected verified stage")
    };
    assert_eq!(
        catalog
            .mutate_media_stage(
                &race,
                MediaStageCommand::VerifyClosed {
                    blob: blob.clone(),
                    receipt: MediaWriterClosure::attest_completed(&race, blob).unwrap(),
                }
            )
            .await
            .unwrap(),
        closed
    );
    assert_eq!(
        catalog
            .media_stage(&race)
            .await
            .unwrap()
            .unwrap()
            .reference()
            .unwrap(),
        verified
    );

    let concurrent = ticket();
    let (a, b) = tokio::join!(
        catalog.mutate_media_stage(&concurrent, MediaStageCommand::ReserveFresh),
        catalog.mutate_media_stage(&concurrent, MediaStageCommand::ReserveFresh)
    );
    assert_ne!(
        a.is_ok(),
        b.is_ok(),
        "exactly one fresh native writer admission"
    );
    let winning = a.or(b).unwrap();
    assert_eq!(winning.state(), &MediaStageState::Reserved);
    assert!(!winning.writer_closed());
    assert_eq!(
        catalog.media_stage(&concurrent).await.unwrap(),
        Some(winning)
    );

    let lost = ticket();
    catalog
        .mutate_media_stage(&lost, MediaStageCommand::ReserveFresh)
        .await
        .unwrap();
    let retry_polls = std::sync::Arc::new(AtomicUsize::new(0));
    let polls = retry_polls.clone();
    let retry = Box::pin(futures::stream::once(async move {
        polls.fetch_add(1, Ordering::SeqCst);
        Ok(b"uncertain retry".to_vec())
    }));
    assert!(
        stage_original_bytes(catalog, &backend, &lost, retry, None)
            .await
            .is_err()
    );
    assert_eq!(retry_polls.load(Ordering::SeqCst), 0);
    assert_eq!(
        catalog.media_stage(&lost).await.unwrap().unwrap().state(),
        &MediaStageState::Reserved
    );
    assert!(
        !catalog
            .media_stage(&lost)
            .await
            .unwrap()
            .unwrap()
            .writer_closed()
    );

    // Abandon while a physical stream is alive does not prove quiescence.
    // When the real backend later finishes, record closure without reviving
    // the source. The invoking helper must still refuse a reference.
    let abandoned = ticket();
    let (entered, wait_enter) = oneshot::channel();
    let (resume, wait_resume) = oneshot::channel();
    let delayed = Box::pin(futures::stream::once(async move {
        entered.send(()).unwrap();
        wait_resume.await.unwrap();
        Ok(b"late durable bytes".to_vec())
    }));
    let (result, retired) = tokio::join!(
        stage_original_bytes(catalog, &backend, &abandoned, delayed, None),
        async {
            wait_enter.await.unwrap();
            let retired = catalog
                .mutate_media_stage(&abandoned, MediaStageCommand::Abandon)
                .await
                .unwrap();
            assert!(!retired.writer_closed());
            resume.send(()).unwrap();
            retired
        }
    );
    assert!(
        result.is_err(),
        "abandoned bytes must never become a reference"
    );
    assert_eq!(
        retired.state(),
        &MediaStageState::Abandoned { verified: None }
    );
    let closed_retired = catalog.media_stage(&abandoned).await.unwrap().unwrap();
    assert!(closed_retired.writer_closed());
    assert!(closed_retired.reference().is_err());
    let MediaStageState::Abandoned {
        verified: Some(blob),
    } = closed_retired.state()
    else {
        panic!("late physical receipt missing")
    };
    assert_eq!(
        catalog
            .mutate_media_stage(
                &abandoned,
                MediaStageCommand::VerifyClosed {
                    blob: blob.clone(),
                    receipt: MediaWriterClosure::attest_completed(&abandoned, blob).unwrap(),
                }
            )
            .await
            .unwrap(),
        closed_retired
    );
    let bad = MediaWriterClosure::attest_completed(&abandoned, blob).unwrap();
    assert!(
        catalog
            .mutate_media_stage(
                &race,
                MediaStageCommand::VerifyClosed {
                    blob: blob.clone(),
                    receipt: bad,
                }
            )
            .await
            .is_err()
    );

    // A failed stream or a dropped future is not positive physical closure.
    let failed = ticket();
    let error_input = Box::pin(futures::stream::iter([Err(conflict(
        "injected source failure",
    ))]));
    assert!(
        stage_original_bytes(catalog, &backend, &failed, error_input, None)
            .await
            .is_err()
    );
    let failed_state = catalog
        .mutate_media_stage(&failed, MediaStageCommand::Abandon)
        .await
        .unwrap();
    assert!(!failed_state.writer_closed());

    // Force the native create-new publication to fail after streaming and
    // flushing the temporary file. A storage error is not a close receipt.
    let blocked = ticket();
    use crate::media::MediaBlobStore;
    backend
        .ingest(
            blocked.incarnation(),
            Box::pin(futures::stream::iter([Ok(b"existing".to_vec())])),
            None,
        )
        .await
        .unwrap();
    let collision = Box::pin(futures::stream::iter([Ok(b"must not replace".to_vec())]));
    assert!(
        stage_original_bytes(catalog, &backend, &blocked, collision, None)
            .await
            .is_err()
    );
    let blocked_state = catalog
        .mutate_media_stage(&blocked, MediaStageCommand::Abandon)
        .await
        .unwrap();
    assert!(!blocked_state.writer_closed());

    let cancelled = ticket();
    let (entered, wait_enter) = oneshot::channel();
    {
        let open = Box::pin(futures::stream::once(async move {
            entered.send(()).unwrap();
            std::future::pending::<Result<Vec<u8>, Error>>().await
        }));
        let pending = stage_original_bytes(catalog, &backend, &cancelled, open, None);
        tokio::pin!(pending);
        tokio::select! {
            result = &mut pending => panic!("writer completed without source: {result:?}"),
            result = wait_enter => result.unwrap(),
        }
        // dropping the in-flight future is intentionally not a receipt
    }
    let cancelled_state = catalog
        .mutate_media_stage(&cancelled, MediaStageCommand::Abandon)
        .await
        .unwrap();
    assert!(!cancelled_state.writer_closed());

    // Simulate a backend that owns a detached asynchronous writer. Dropping
    // the caller while its ingest is pending must not assert closure, even
    // when that writer later really publishes a readable immutable blob.
    struct DetachedBackend {
        store: crate::media::LocalMediaBlobStore,
        completed: std::sync::Mutex<Option<oneshot::Sender<MediaBlob>>>,
    }
    #[async_trait]
    impl crate::media::MediaBlobStore for DetachedBackend {
        async fn ingest(
            &self,
            incarnation: &MediaIncarnation,
            source: crate::media::MediaByteStream,
            max_bytes: Option<u64>,
        ) -> Result<MediaBlob, Error> {
            let store = self.store.clone();
            let incarnation = incarnation.clone();
            let completed = self.completed.lock().unwrap().take().unwrap();
            tokio::spawn(async move {
                let blob = store.ingest(&incarnation, source, max_bytes).await?;
                completed.send(blob.clone()).unwrap();
                Ok(blob)
            })
            .await
            .map_err(|_| conflict("detached test writer join failure"))?
        }
        async fn ingest_with_closure(
            &self,
            ticket: &MediaStageTicket,
            source: crate::media::MediaByteStream,
            max_bytes: Option<u64>,
        ) -> Result<(MediaBlob, Option<MediaWriterClosure>), Error> {
            let blob = self.ingest(ticket.incarnation(), source, max_bytes).await?;
            Ok((
                blob.clone(),
                Some(MediaWriterClosure::attest_completed(ticket, &blob)?),
            ))
        }
        async fn read_range(
            &self,
            blob: &MediaBlob,
            range: std::ops::Range<u64>,
        ) -> Result<crate::media::MediaByteStream, Error> {
            self.store.read_range(blob, range).await
        }
        async fn delete_incarnation(&self, incarnation: &MediaIncarnation) -> Result<(), Error> {
            self.store.delete_incarnation(incarnation).await
        }
    }
    let detached = ticket();
    let (completed, wait_completed) = oneshot::channel();
    let detached_backend = DetachedBackend {
        store: backend.clone(),
        completed: std::sync::Mutex::new(Some(completed)),
    };
    let (entered, wait_enter) = oneshot::channel();
    let (release, wait_release) = oneshot::channel();
    {
        let source = Box::pin(futures::stream::once(async move {
            entered.send(()).unwrap();
            wait_release.await.unwrap();
            Ok(b"detached physical publish".to_vec())
        }));
        let pending = stage_original_bytes(catalog, &detached_backend, &detached, source, None);
        tokio::pin!(pending);
        tokio::select! {
            result = &mut pending => panic!("detached writer completed before release: {result:?}"),
            result = wait_enter => result.unwrap(),
        }
    }
    let retired = catalog
        .mutate_media_stage(&detached, MediaStageCommand::Abandon)
        .await
        .unwrap();
    assert!(!retired.writer_closed());
    release.send(()).unwrap();
    let blob = wait_completed.await.unwrap();
    use futures::TryStreamExt;
    let read = backend
        .read_range(&blob, 0..blob.byte_len())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .concat();
    assert_eq!(read, b"detached physical publish");
    assert_eq!(
        catalog.media_stage(&detached).await.unwrap().unwrap(),
        retired
    );

    // Query the same native catalog in small pages. No bytes are loaded,
    // no original row is mutated, and no state is a deletion authorization.
    assert!(
        catalog
            .media_inventory(MediaInventoryRequest {
                after: None,
                limit: 0
            })
            .await
            .is_err()
    );
    let mut after = None;
    let mut observed = std::collections::BTreeMap::new();
    loop {
        let page = catalog
            .media_inventory(MediaInventoryRequest {
                after: after.clone(),
                limit: 2,
            })
            .await
            .unwrap();
        assert!(page.entries.len() <= 2);
        for entry in &page.entries {
            if let Some(previous) = &after {
                assert!(entry.incarnation.as_str() > previous.as_str());
            }
            assert!(
                observed
                    .insert(entry.incarnation.as_str().to_owned(), entry.clone())
                    .is_none()
            );
        }
        match page.next_after {
            Some(cursor) => {
                assert_eq!(page.entries.last().unwrap().incarnation, cursor);
                after = Some(cursor);
            }
            None => break,
        }
    }
    let completed = &observed[race.incarnation().as_str()];
    assert_eq!(completed.source_state, MediaInventorySourceState::Verified);
    assert_eq!(completed.writer_state, MediaInventoryWriterState::Closed);
    assert_eq!(completed.verified_bytes, Some(21));
    use crate::media::MediaRetentionObservation as Observation;
    assert_eq!(
        completed.retention_observation(),
        Observation::RetainPublishable
    );
    let retired = &observed[abandoned.incarnation().as_str()];
    assert_eq!(retired.source_state, MediaInventorySourceState::Abandoned);
    assert_eq!(retired.writer_state, MediaInventoryWriterState::Closed);
    assert_eq!(retired.retention_observation(), Observation::NeedsRootAudit);
    let unknown = &observed[cancelled.incarnation().as_str()];
    assert_eq!(unknown.source_state, MediaInventorySourceState::Abandoned);
    assert_eq!(
        unknown.writer_state,
        MediaInventoryWriterState::AdmittedUnclosed
    );
    assert_eq!(unknown.verified_bytes, None);
    assert_eq!(
        unknown.retention_observation(),
        Observation::RetainUnknownWriter
    );
    assert_eq!(
        observed[legacy.ticket().incarnation().as_str()].writer_state,
        MediaInventoryWriterState::AdmittedUnclosed
    );
    assert_eq!(
        catalog.media_stage(&abandoned).await.unwrap().unwrap(),
        closed_retired
    );
}

#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
async fn inventory_entry(
    catalog: &dyn MediaStageCatalog,
    ticket: &MediaStageTicket,
) -> MediaInventoryEntry {
    let mut after = None;
    loop {
        let page = catalog
            .media_inventory(MediaInventoryRequest { after, limit: 128 })
            .await
            .unwrap();
        if let Some(entry) = page
            .entries
            .into_iter()
            .find(|entry| &entry.incarnation == ticket.incarnation())
        {
            return entry;
        }
        after = page.next_after;
        assert!(after.is_some(), "original missing from native inventory");
    }
}

/// Exercise the real queue admission rather than a stand-alone state mock.
#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
pub(crate) async fn publication_contract<
    A: crate::runtime_contract::RuntimeAuthority
        + MediaStageCatalog
        + crate::media::JobMediaReadCatalog,
>(
    catalog: &A,
    authority: &str,
) -> MediaStageTicket {
    use crate::{
        InputPart, Model, ModelRequest, ModelResponse, RunContext, StaticPrompt,
        interjection::PendingInterjection,
        media::{LocalMediaBlobStore, MediaBlobStore},
        program::CompiledProgram,
        registry::{InstanceFactory, ModuleDefinition, ModuleInstance, ModuleRef, ModuleRegistry},
        runtime_contract::ProgramSubmission,
    };
    use futures::stream;
    use std::sync::Arc;
    struct Never;
    #[async_trait]
    impl Model for Never {
        async fn complete(&self, _: ModelRequest, _: &RunContext) -> Result<ModelResponse, Error> {
            Err(conflict("publication fixture must never dispatch"))
        }
    }
    let mut registry = ModuleRegistry::default();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "media.fixture.model",
            "1",
            ModuleInstance::Model(Arc::new(Never)),
        )))
        .unwrap();
    registry
        .register_factory(Arc::new(InstanceFactory::new(
            "media.fixture.prompt",
            "1",
            ModuleInstance::Prompt(Arc::new(StaticPrompt("Inspect original media.".into()))),
        )))
        .unwrap();
    for (id, factory) in [
        ("model", "media.fixture.model"),
        ("prompt", "media.fixture.prompt"),
    ] {
        registry
            .define(ModuleDefinition {
                reference: ModuleRef::new(id, "1"),
                factory: factory.into(),
                config: serde_json::json!({}),
                dependencies: Default::default(),
            })
            .unwrap();
    }
    let definition = serde_json::from_value(serde_json::json!({
        "name":"media-job-fixture", "model":{"id":"model","version":"1"}, "prompt":{"id":"prompt","version":"1"}
    })).unwrap();
    let compiled =
        CompiledProgram::for_agent(&crate::compile::compile_agent(definition, &registry).unwrap())
            .unwrap();
    let run = format!("media-run-{}", MediaIncarnation::new().as_str());
    let thread = format!("media-thread-{}", MediaIncarnation::new().as_str());
    let origin = JobMediaOrigin {
        run_id: run.clone(),
        thread_id: thread.clone(),
        attachment_index: 0,
    };
    let ticket = MediaStageTicket::fresh(
        authority.into(),
        "test-store".into(),
        origin.clone(),
        "image/png".into(),
    )
    .unwrap();
    let wrong_position = MediaStageTicket::fresh(
        authority.into(),
        "test-store".into(),
        origin,
        "image/png".into(),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let store = LocalMediaBlobStore::open(&dir.path().join("media")).unwrap();
    let stride = crate::media::MEDIA_INTEGRITY_CHUNK;
    let mut payload = b"raw evidence".to_vec();
    payload.extend((0..2 * stride + 37).map(|i| (i % 251) as u8));
    let mut descriptors = Vec::new();
    for stage in [&ticket, &wrong_position] {
        catalog
            .mutate_media_stage(stage, MediaStageCommand::Reserve)
            .await
            .unwrap();
        let blob = store
            .ingest(
                stage.incarnation(),
                Box::pin(stream::iter([Ok(payload.clone())])),
                None,
            )
            .await
            .unwrap();
        let verified = catalog
            .mutate_media_stage(stage, MediaStageCommand::Verify(blob))
            .await
            .unwrap();
        descriptors.push(InputPart::Media {
            reference: verified.reference().unwrap(),
        });
    }
    let submit = |id: &str, attachments: Vec<InputPart>| {
        ProgramSubmission::for_program(
            &compiled,
            &thread,
            id,
            Some(PendingInterjection {
                text: "Inspect.".into(),
                attachments,
            }),
        )
        .unwrap()
    };
    // Inserting the first reference and failing the second must roll back the
    // whole job plus its first reference. Equal bytes confer no access.
    assert!(
        catalog
            .enqueue_program_job(submit(&run, descriptors.clone()))
            .await
            .is_err()
    );
    assert!(catalog.execution_job(&run).await.unwrap().is_none());
    for stage in [&ticket, &wrong_position] {
        assert!(matches!(
            catalog.media_stage(stage).await.unwrap().unwrap().state(),
            MediaStageState::Verified { .. }
        ));
    }
    let part = descriptors.first().unwrap().clone();
    let denied = crate::governance::sample_model(
        &Never,
        ModelRequest {
            messages: vec![crate::Message::UserParts {
                content: vec![part.clone()],
            }],
            tools: vec![],
            settings: serde_json::Value::Null,
        },
        &RunContext::default(),
        "media-before-materialization",
        false,
        |_| std::future::ready(Ok(())),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(denied, Error::Composition(ref message) if message.contains("unmaterialized media reference"))
    );
    let valid = submit(&run, vec![part.clone()]);
    let accepted = catalog.enqueue_program_job(valid.clone()).await.unwrap();
    let replay = catalog.enqueue_program_job(valid).await.unwrap();
    assert_eq!(accepted.digest, replay.digest);
    let reachable = catalog.media_stage(&ticket).await.unwrap().unwrap();
    assert!(matches!(
        reachable.state(),
        MediaStageState::Reachable { .. }
    ));
    assert!(
        catalog
            .mutate_media_stage(&ticket, MediaStageCommand::Abandon)
            .await
            .is_err()
    );
    let misuse = format!("media-misuse-{}", MediaIncarnation::new().as_str());
    assert!(
        catalog
            .enqueue_program_job(submit(&misuse, vec![part]))
            .await
            .is_err()
    );
    assert!(catalog.execution_job(&misuse).await.unwrap().is_none());

    // Physical read admission uses the *committed* original job and a live
    // lease, not a digest, prospective writer ticket or requested scope.
    use futures::TryStreamExt;
    use std::time::Duration;
    let lease = catalog
        .acquire_lease(
            accepted.submission.thread_key(),
            "reader-one".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let reference = reachable.reference().unwrap();
    let request = crate::media::MediaReadRequest::fresh(
        ticket.job_origin().unwrap().clone(),
        reference.clone(),
        4..12,
    )
    .unwrap();
    assert!(
        catalog.hold_job_media(&lease, &request).await.is_err(),
        "queued is not active read authority"
    );
    let claimed = catalog
        .claim_queued_job(&lease, &run, &accepted.digest, true)
        .await
        .unwrap()
        .unwrap();
    assert!(!claimed.initialized);
    // A queue claim is not an acknowledged running job. Exercise the real
    // begin + checkpoint proof + input acknowledgment used by the worker.
    let composition = compiled.composition_identity().to_string();
    catalog
        .begin_execution(
            &lease,
            crate::history::ExecutionRecord {
                submission: Some(accepted.digest.clone()),
                run_id: run.clone(),
                thread_id: thread.clone(),
                snapshot: accepted.submission.snapshot.clone(),
                composition: composition.clone(),
                status: "running".into(),
                outcome: None,
                error: None,
                model_failure: None,
            },
            false,
        )
        .await
        .unwrap();
    let proof = claimed.saved.proof().unwrap();
    use crate::Checkpointer;
    catalog
        .fenced_state(&lease)
        .unwrap()
        .save(
            lease.key(),
            None,
            crate::Checkpoint {
                version: 1,
                revision: 1,
                composition,
                state: crate::RunState {
                    execution_run_id: Some(run.clone()),
                    input_progress: crate::mailbox::InputProgress {
                        initial: Some(proof),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
    catalog
        .acknowledge_initial_job_input(&lease, &claimed.saved)
        .await
        .unwrap();
    assert_eq!(
        catalog.execution_job(&run).await.unwrap().unwrap().status,
        crate::runtime_contract::JobStatus::Running
    );
    // The common native source contract also proves an explicit peer offer:
    // a real admitted sender/child, immutable source and mailbox under the
    // same root lease. Pending offers cannot acquire read authority.
    use crate::mailbox::{
        InputAcknowledgment, InputAddress, InputInbox, InputKind, InputStatus, MailInput,
        MailboxSender,
    };
    let sender = InputAddress {
        root_run_id: run.clone(),
        run_id: run.clone(),
        thread_id: thread.clone(),
        agent: accepted.submission.snapshot.name().to_string(),
    };
    let child_id = format!("{}-handoff-child", run);
    let sibling_id = format!("{}-handoff-sibling", run);
    let mut children = Vec::new();
    for target in [&child_id, &sibling_id] {
        let child = crate::history::ChildRunRecord {
            root_run_id: run.clone(),
            parent_run_id: run.clone(),
            run_id: target.clone(),
            thread_id: format!("{target}-thread"),
            agent_name: "media-recipient-fixture".into(),
            composition: compiled.composition_identity().to_string(),
            status: "running".into(),
            error: None,
            kind: Some("agent".into()),
            checkpoint_key: Some(crate::state::checkpoint_key(
                "media-recipient-fixture",
                &format!("{target}-thread"),
            )),
            workflow_ref: None,
            node_id: None,
        };
        children.push(InputAddress {
            root_run_id: run.clone(),
            run_id: target.clone(),
            thread_id: child.thread_id.clone(),
            agent: child.agent_name.clone(),
        });
        catalog.begin_attached_child(&lease, child).await.unwrap();
    }
    let child_address = children.first().unwrap().clone();
    let sibling_address = children.last().unwrap().clone();
    let fenced = catalog.fenced_state(&lease).unwrap();
    let before = fenced.load(lease.key()).await.unwrap().unwrap();
    let mut dispatch = before.clone();
    dispatch.revision += 1;
    let call = crate::ToolCall {
        id: "peer-offer-fixture".into(),
        name: "agent_messages".into(),
        arguments: serde_json::json!({}),
    };
    dispatch.state.in_flight = Some(call.clone());
    dispatch.state.pending_tools.push_back(call.clone());
    dispatch.state.tool_revision = "peer-fixture-revision".into();
    dispatch.state.messages.push(crate::Message::UserParts {
        content: vec![InputPart::Media {
            reference: reference.clone(),
        }],
    });
    let op = crate::tools::operation_key(
        &dispatch.state,
        &RunContext::new(thread.clone(), run.clone()),
        &call,
    )
    .unwrap();
    let offer = crate::media::PeerMediaIntent::fixture(
        sender.clone(),
        call.clone(),
        op.clone(),
        reference.clone(),
        child_id.clone(),
    );
    assert!(
        catalog.offer_peer_media(&lease, &offer).await.is_err(),
        "no committed dispatch"
    );
    fenced
        .save(lease.key(), Some(before.revision), dispatch.clone())
        .await
        .unwrap();
    let delivery = catalog.offer_peer_media(&lease, &offer).await.unwrap();
    assert_eq!(delivery.envelope.address, child_address);
    assert_eq!(delivery.status, InputStatus::Pending);
    let observed = inventory_entry(catalog, &ticket).await;
    assert_eq!(observed.source_state, MediaInventorySourceState::Reachable);
    assert!(
        observed.indexed_peer_offer,
        "pending native peer offer remains visible"
    );
    let repeated = catalog.offer_peer_media(&lease, &offer).await.unwrap();
    assert_eq!(delivery.sequence, repeated.sequence);
    assert_eq!(delivery.digest, repeated.digest);
    let changed = crate::media::PeerMediaIntent::fixture(
        sender.clone(),
        call,
        op,
        reference.clone(),
        sibling_id.clone(),
    );
    assert!(
        catalog.offer_peer_media(&lease, &changed).await.is_err(),
        "one operation cannot change recipient"
    );
    assert!(
        MailboxSender::input_status(catalog, &sibling_address, &delivery.envelope.input_id)
            .await
            .unwrap()
            .is_none()
    );
    for address in [child_address.clone(), sibling_address.clone()] {
        let pending =
            crate::media::HistoricalMediaReadRequest::fresh_child(address, reference.clone(), 0..1)
                .unwrap();
        assert!(
            catalog.hold_context_media(&lease, &pending).await.is_err(),
            "pending offer is not a read grant"
        );
    }
    // A claimed delivery alone and a malformed committed view cannot
    // mint a recipient acceptance. Only the exact synthetic view may ACK.
    let claimed_peer = fenced
        .claim(&child_address, InputKind::PeerMedia)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(claimed_peer.sequence, delivery.sequence);
    assert!(
        fenced.acknowledge(&claimed_peer, None).await.is_err(),
        "no recipient checkpoint"
    );
    let MailInput::PeerMedia { offer: peer } = &claimed_peer.envelope.input else {
        panic!("typed peer delivery expected");
    };
    let child_key = crate::state::checkpoint_key(&child_address.agent, &child_address.thread_id);
    let mut recipient_cp = crate::Checkpoint {
        version: 1,
        revision: 1,
        composition: compiled.composition_identity().to_string(),
        state: crate::RunState {
            execution_run_id: Some(child_address.run_id.clone()),
            messages: vec![crate::Message::User {
                content: "not the certified view".into(),
            }],
            ..Default::default()
        },
    };
    recipient_cp.state.hook_progress.synthetic_inputs.push(0);
    recipient_cp
        .state
        .input_progress
        .delivered
        .insert(delivery.sequence, delivery.digest.clone());
    recipient_cp.state.input_progress.unacknowledged = Some(InputAcknowledgment {
        delivery: claimed_peer.clone(),
        rejection: None,
        peer_index: Some(0),
    });
    fenced
        .save(&child_key, None, recipient_cp.clone())
        .await
        .unwrap();
    assert!(
        fenced.acknowledge(&claimed_peer, None).await.is_err(),
        "wrong synthetic view"
    );
    recipient_cp.revision += 1;
    recipient_cp.state.messages = vec![peer.message()];
    fenced
        .save(&child_key, Some(1), recipient_cp.clone())
        .await
        .unwrap();
    let mut forged = claimed_peer.clone();
    forged.digest = "a".repeat(64);
    assert!(fenced.acknowledge(&forged, None).await.is_err());
    fenced.acknowledge(&claimed_peer, None).await.unwrap();
    recipient_cp.revision += 1;
    recipient_cp.state.input_progress.unacknowledged = None;
    fenced
        .save(&child_key, Some(2), recipient_cp.clone())
        .await
        .unwrap();
    // Delivery replay after the checkpoint moves beyond the ACK must remain
    // idempotent, without consulting a no-longer-present ACK.
    fenced.acknowledge(&claimed_peer, None).await.unwrap();
    let delivered_peer =
        MailboxSender::input_status(catalog, &child_address, &delivery.envelope.input_id)
            .await
            .unwrap()
            .unwrap();
    assert_eq!(delivered_peer.status, InputStatus::Delivered);
    assert!(
        fenced
            .claim(&child_address, InputKind::PeerMedia)
            .await
            .unwrap()
            .is_none()
    );
    let received_read = crate::media::HistoricalMediaReadRequest::fresh_child(
        child_address.clone(),
        reference.clone(),
        0..1,
    )
    .unwrap();
    let crate::media::MediaReadAdmission::Granted(received_grant) = catalog
        .hold_context_media(&lease, &received_read)
        .await
        .unwrap()
    else {
        panic!("accepted peer media must grant an exact read hold");
    };
    assert_eq!(received_grant.blob().incarnation(), ticket.incarnation());
    assert_eq!(received_grant.reference(), &reference);
    assert!(
        inventory_entry(catalog, &ticket)
            .await
            .indexed_unreleased_read
    );
    assert!(matches!(
        catalog
            .hold_context_media(&lease, &received_read)
            .await
            .unwrap(),
        crate::media::MediaReadAdmission::AlreadyHeld
    ));
    catalog.finish_media_read(&received_grant).await.unwrap();
    // Other holds may remain; a peer pin is not removed by finishing a read.
    assert!(inventory_entry(catalog, &ticket).await.indexed_peer_offer);
    let sibling_read = crate::media::HistoricalMediaReadRequest::fresh_child(
        sibling_address.clone(),
        reference.clone(),
        0..1,
    )
    .unwrap();
    assert!(
        catalog
            .hold_context_media(&lease, &sibling_read)
            .await
            .is_err(),
        "accepted grant cannot leak to sibling"
    );
    // Explicit onward handoff proves the child's accepted relation, rather
    // than ambient root visibility. A sibling receives the same incarnation.
    let mut child_dispatch = recipient_cp.clone();
    child_dispatch.revision += 1;
    let child_call = crate::ToolCall {
        id: "peer-onward-fixture".into(),
        name: "agent_messages".into(),
        arguments: serde_json::json!({}),
    };
    child_dispatch.state.in_flight = Some(child_call.clone());
    child_dispatch
        .state
        .pending_tools
        .push_back(child_call.clone());
    child_dispatch.state.tool_revision = "peer-fixture-revision".into();
    let child_op = crate::tools::operation_key(
        &child_dispatch.state,
        &RunContext::new(
            child_address.thread_id.clone(),
            child_address.run_id.clone(),
        ),
        &child_call,
    )
    .unwrap();
    fenced
        .save(
            &child_key,
            Some(recipient_cp.revision),
            child_dispatch.clone(),
        )
        .await
        .unwrap();
    let onward = crate::media::PeerMediaIntent::fixture(
        child_address.clone(),
        child_call,
        child_op,
        reference.clone(),
        sibling_id.clone(),
    );
    let onward_delivery = catalog.offer_peer_media(&lease, &onward).await.unwrap();
    assert_eq!(onward_delivery.envelope.address, sibling_address);
    let onward_claim = fenced
        .claim(&sibling_address, InputKind::PeerMedia)
        .await
        .unwrap()
        .unwrap();
    let MailInput::PeerMedia {
        offer: onward_offer,
    } = &onward_claim.envelope.input
    else {
        panic!("peer expected");
    };
    let sibling_key =
        crate::state::checkpoint_key(&sibling_address.agent, &sibling_address.thread_id);
    let mut sibling_cp = crate::Checkpoint {
        version: 1,
        revision: 1,
        composition: compiled.composition_identity().to_string(),
        state: crate::RunState {
            execution_run_id: Some(sibling_address.run_id.clone()),
            messages: vec![onward_offer.message()],
            ..Default::default()
        },
    };
    sibling_cp.state.hook_progress.synthetic_inputs.push(0);
    sibling_cp
        .state
        .input_progress
        .delivered
        .insert(onward_claim.sequence, onward_claim.digest.clone());
    sibling_cp.state.input_progress.unacknowledged = Some(InputAcknowledgment {
        delivery: onward_claim.clone(),
        rejection: None,
        peer_index: Some(0),
    });
    fenced.save(&sibling_key, None, sibling_cp).await.unwrap();
    fenced.acknowledge(&onward_claim, None).await.unwrap();
    let onward_read = crate::media::HistoricalMediaReadRequest::fresh_child(
        sibling_address.clone(),
        reference.clone(),
        0..1,
    )
    .unwrap();
    let crate::media::MediaReadAdmission::Granted(onward_grant) = catalog
        .hold_context_media(&lease, &onward_read)
        .await
        .unwrap()
    else {
        panic!("explicit onward grant");
    };
    assert_eq!(onward_grant.blob().incarnation(), ticket.incarnation());
    catalog.finish_media_read(&onward_grant).await.unwrap();

    // A completely different producer: original attached child mailbox media.
    // Root has no ambient access; explicit child->root acceptance is required.
    let child_media_id = "child-original-input";
    let child_ticket = MediaStageTicket::fresh_source(
        authority.into(),
        "test-store".into(),
        MailboxMediaOrigin {
            address: child_address.clone(),
            input_id: child_media_id.into(),
            kind: InputKind::Interject,
            attachment_index: 0,
        }
        .into(),
        "image/png".into(),
    )
    .unwrap();
    catalog
        .mutate_media_stage(&child_ticket, MediaStageCommand::Reserve)
        .await
        .unwrap();
    let child_blob = store
        .ingest(
            child_ticket.incarnation(),
            Box::pin(stream::iter([Ok(payload.clone())])),
            None,
        )
        .await
        .unwrap();
    let child_verified = catalog
        .mutate_media_stage(&child_ticket, MediaStageCommand::Verify(child_blob))
        .await
        .unwrap();
    let root_peer_reference = child_verified.reference().unwrap();
    let child_input = MailboxSender::submit(
        catalog,
        crate::mailbox::MailEnvelope {
            address: child_address.clone(),
            input_id: child_media_id.into(),
            input: MailInput::Interject {
                message: PendingInterjection {
                    text: "child original".into(),
                    attachments: vec![InputPart::Media {
                        reference: root_peer_reference.clone(),
                    }],
                },
            },
        },
    )
    .await
    .unwrap();
    let child_claim = fenced
        .claim(&child_address, InputKind::Interject)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(child_claim.sequence, child_input.sequence);
    let mut child_source_cp = child_dispatch.clone();
    child_source_cp.revision += 1;
    child_source_cp.state.in_flight = None;
    child_source_cp.state.pending_tools.clear();
    let child_index = child_source_cp.state.messages.len();
    let child_raw = crate::Message::UserParts {
        content: vec![
            InputPart::Text {
                text: "child original".into(),
            },
            InputPart::Media {
                reference: root_peer_reference.clone(),
            },
        ],
    };
    child_source_cp.state.messages.push(child_raw.clone());
    child_source_cp
        .state
        .input_progress
        .capture
        .insert(child_index, child_raw);
    child_source_cp
        .state
        .hook_progress
        .synthetic_inputs
        .push(child_index);
    child_source_cp
        .state
        .input_progress
        .delivered
        .insert(child_claim.sequence, child_claim.digest.clone());
    child_source_cp.state.input_progress.unacknowledged = Some(InputAcknowledgment {
        delivery: child_claim.clone(),
        rejection: None,
        peer_index: None,
    });
    fenced
        .save(
            &child_key,
            Some(child_dispatch.revision),
            child_source_cp.clone(),
        )
        .await
        .unwrap();
    fenced.acknowledge(&child_claim, None).await.unwrap();
    let child_original_stage = catalog.media_stage(&child_ticket).await.unwrap().unwrap();
    let denied_root = crate::media::HistoricalMediaReadRequest::fresh(
        run.clone(),
        thread.clone(),
        root_peer_reference.clone(),
        0..1,
    )
    .unwrap();
    assert!(
        catalog
            .hold_context_media(&lease, &denied_root)
            .await
            .is_err(),
        "child original is not ambient root media"
    );
    let mut child_send_cp = child_source_cp.clone();
    child_send_cp.revision += 1;
    child_send_cp.state.input_progress.unacknowledged = None;
    let child_send_call = crate::ToolCall {
        id: "child-to-root-fixture".into(),
        name: "agent_messages".into(),
        arguments: serde_json::json!({}),
    };
    child_send_cp.state.in_flight = Some(child_send_call.clone());
    child_send_cp
        .state
        .pending_tools
        .push_back(child_send_call.clone());
    let op = crate::tools::operation_key(
        &child_send_cp.state,
        &RunContext::new(
            child_address.thread_id.clone(),
            child_address.run_id.clone(),
        ),
        &child_send_call,
    )
    .unwrap();
    fenced
        .save(&child_key, Some(child_source_cp.revision), child_send_cp)
        .await
        .unwrap();
    let to_root = crate::media::PeerMediaIntent::fixture(
        child_address.clone(),
        child_send_call,
        op,
        root_peer_reference.clone(),
        run.clone(),
    );
    let root_offer = catalog.offer_peer_media(&lease, &to_root).await.unwrap();
    assert_eq!(root_offer.envelope.address, sender);
    assert!(
        catalog
            .hold_context_media(&lease, &denied_root)
            .await
            .is_err(),
        "unaccepted child offer"
    );
    let root_claim = fenced
        .claim(&sender, InputKind::PeerMedia)
        .await
        .unwrap()
        .unwrap();
    let MailInput::PeerMedia {
        offer: root_peer_offer,
    } = &root_claim.envelope.input
    else {
        panic!("peer expected")
    };
    assert_eq!(
        catalog.media_stage(&ticket).await.unwrap().unwrap(),
        reachable
    );
    let mut restored = before;
    restored.revision = dispatch.revision + 1;
    let root_peer_index = restored.state.messages.len();
    restored.state.messages.push(root_peer_offer.message());
    restored
        .state
        .hook_progress
        .synthetic_inputs
        .push(root_peer_index);
    restored
        .state
        .input_progress
        .delivered
        .insert(root_claim.sequence, root_claim.digest.clone());
    restored.state.input_progress.unacknowledged = Some(InputAcknowledgment {
        delivery: root_claim.clone(),
        rejection: None,
        peer_index: Some(root_peer_index),
    });
    fenced
        .save(lease.key(), Some(dispatch.revision), restored.clone())
        .await
        .unwrap();
    assert!(
        catalog.offer_peer_media(&lease, &offer).await.is_err(),
        "settled dispatch cannot issue or replay"
    );
    fenced.acknowledge(&root_claim, None).await.unwrap();
    let previous = restored.revision;
    restored.revision += 1;
    restored.state.input_progress.unacknowledged = None;
    fenced
        .save(lease.key(), Some(previous), restored)
        .await
        .unwrap();
    let crate::media::MediaReadAdmission::Granted(root_peer_grant) = catalog
        .hold_context_media(&lease, &denied_root)
        .await
        .unwrap()
    else {
        panic!("accepted child original");
    };
    assert_eq!(
        root_peer_grant.blob().incarnation(),
        child_ticket.incarnation()
    );
    assert_eq!(
        catalog.media_stage(&child_ticket).await.unwrap().unwrap(),
        child_original_stage
    );
    catalog.finish_media_read(&root_peer_grant).await.unwrap();
    for target in [&child_id, &sibling_id] {
        catalog
            .end_attached_child(&lease, &run, target, "completed".into(), None)
            .await
            .unwrap();
    }
    let foreign = catalog
        .acquire_lease(
            "unrelated-media-thread".into(),
            "reader-other".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert!(catalog.hold_job_media(&foreign, &request).await.is_err());
    catalog.release_lease(&foreign).await.unwrap();

    let mut wrong_origin = ticket.job_origin().unwrap().clone();
    wrong_origin.attachment_index = 1;
    let wrong_request =
        crate::media::MediaReadRequest::fresh(wrong_origin, reference.clone(), 4..12).unwrap();
    assert!(
        catalog
            .hold_job_media(&lease, &wrong_request)
            .await
            .is_err()
    );
    let other = catalog
        .media_stage(&wrong_position)
        .await
        .unwrap()
        .unwrap()
        .reference()
        .unwrap();
    assert_eq!(other.sha256(), reference.sha256());
    let wrong_reference = crate::media::MediaReadRequest::fresh(
        ticket.job_origin().unwrap().clone(),
        other.clone(),
        4..12,
    )
    .unwrap();
    assert!(
        catalog
            .hold_job_media(&lease, &wrong_reference)
            .await
            .is_err(),
        "equal bytes are not permission"
    );
    use crate::media::MediaReadAdmission::{AlreadyHeld, Granted};
    let (a, b) = tokio::join!(
        catalog.hold_job_media(&lease, &request),
        catalog.hold_job_media(&lease, &request)
    );
    let grant = match (a.unwrap(), b.unwrap()) {
        (Granted(grant), AlreadyHeld) | (AlreadyHeld, Granted(grant)) => grant,
        other => panic!("one physical reader only: {other:?}"),
    };
    assert_eq!(grant.store_identity(), "test-store");
    assert_eq!(grant.reference(), &reference);
    assert_eq!(grant.blob().incarnation(), ticket.incarnation());
    let bytes = store
        .read_range(grant.blob(), grant.range())
        .await
        .unwrap()
        .try_collect::<Vec<_>>()
        .await
        .unwrap()
        .concat();
    assert_eq!(bytes, b"evidence");
    assert!(matches!(
        catalog.hold_job_media(&lease, &request).await.unwrap(),
        AlreadyHeld
    ));
    let mut tamper = serde_json::to_value(&request).unwrap();
    tamper["start"] = serde_json::json!(0);
    let changed = serde_json::from_value(tamper).unwrap();
    assert!(
        catalog.hold_job_media(&lease, &changed).await.is_err(),
        "same hold ID cannot change range"
    );

    // Native encoder handoff verifies the complete original independently,
    // resolves only the catalog-issued store, and closes the exact hold
    // on each known outcome. Neither capacity nor cancellation admits a read.
    struct Resolver(Arc<dyn MediaBlobStore>);
    impl crate::media::MediaStoreResolver for Resolver {
        fn resolve(&self, identity: &str) -> Result<Arc<dyn MediaBlobStore>, Error> {
            if identity != "test-store" {
                return Err(conflict("unregistered storage identity"));
            }
            Ok(self.0.clone())
        }
    }
    let resolve = Resolver(Arc::new(store.clone()));
    let cancel = tokio_util::sync::CancellationToken::new();
    let full = || {
        crate::media::MediaReadRequest::fresh(
            ticket.job_origin().unwrap().clone(),
            reference.clone(),
            0..reference.byte_len(),
        )
        .unwrap()
    };
    let materialization = full();
    assert!(
        crate::media::read_original_job_bytes(
            catalog,
            &resolve,
            &lease,
            &materialization,
            Some(1),
            &cancel
        )
        .await
        .is_err()
    );
    assert_eq!(
        crate::media::read_original_job_bytes(
            catalog,
            &resolve,
            &lease,
            &materialization,
            None,
            &cancel
        )
        .await
        .unwrap(),
        payload.as_slice()
    );
    assert!(
        catalog
            .hold_job_media(&lease, &materialization)
            .await
            .is_err()
    );
    let cancelled = full();
    let stopped = tokio_util::sync::CancellationToken::new();
    stopped.cancel();
    assert!(matches!(
        crate::media::read_original_job_bytes(
            catalog, &resolve, &lease, &cancelled, None, &stopped
        )
        .await,
        Err(Error::Cancelled)
    ));
    assert_eq!(
        crate::media::read_original_job_bytes(catalog, &resolve, &lease, &cancelled, None, &cancel)
            .await
            .unwrap(),
        payload.as_slice()
    );

    struct IncorrectBytes;
    #[async_trait]
    impl MediaBlobStore for IncorrectBytes {
        async fn ingest(
            &self,
            _: &MediaIncarnation,
            _: crate::media::MediaByteStream,
            _: Option<u64>,
        ) -> Result<MediaBlob, Error> {
            Err(conflict("unsupported test ingest"))
        }
        async fn read_range(
            &self,
            blob: &MediaBlob,
            _: std::ops::Range<u64>,
        ) -> Result<crate::media::MediaByteStream, Error> {
            Ok(Box::pin(stream::iter([Ok(vec![
                0;
                blob.byte_len() as usize
            ])])))
        }
        async fn delete_incarnation(&self, _: &MediaIncarnation) -> Result<(), Error> {
            Err(conflict("unsupported test delete"))
        }
    }
    let corrupt = full();
    assert!(
        crate::media::read_original_job_bytes(
            catalog,
            &Resolver(Arc::new(IncorrectBytes)),
            &lease,
            &corrupt,
            None,
            &cancel
        )
        .await
        .is_err()
    );
    assert!(catalog.hold_job_media(&lease, &corrupt).await.is_err());

    #[derive(Default)]
    struct RangeSink {
        bytes: Vec<u8>,
        chunks: usize,
        cancel_after_chunk: Option<tokio_util::sync::CancellationToken>,
    }
    #[async_trait]
    impl crate::media::MediaRangeSink for RangeSink {
        async fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), Error> {
            self.chunks += 1;
            self.bytes.extend_from_slice(chunk);
            if let Some(cancel) = &self.cancel_after_chunk {
                cancel.cancel();
            }
            Ok(())
        }
    }
    let range = (stride - 7)..(stride + 11);
    let partial = || {
        crate::media::MediaReadRequest::fresh(
            ticket.job_origin().unwrap().clone(),
            reference.clone(),
            range.start as u64..range.end as u64,
        )
        .unwrap()
    };
    let request_range = partial();
    let mut sink = RangeSink::default();
    let observation = crate::media::read_original_job_range_to(
        catalog,
        &resolve,
        &lease,
        &request_range,
        &mut sink,
        &cancel,
    )
    .await
    .unwrap();
    let expected = payload.get(range.clone()).unwrap();
    assert_eq!(&sink.bytes, expected);
    assert_eq!(sink.chunks, 2);
    assert_eq!(observation.bytes_read, expected.len() as u64);
    use sha2::Digest;
    assert_eq!(
        observation.sha256,
        format!("{:x}", sha2::Sha256::digest(expected))
    );
    assert!(
        catalog
            .hold_job_media(&lease, &request_range)
            .await
            .is_err()
    );

    // A backend can fragment a physical chunk arbitrarily. The consumer
    // still verifies whole chunks, never reading the unrelated third chunk.
    struct FragmentedRange(Vec<u8>);
    #[async_trait]
    impl MediaBlobStore for FragmentedRange {
        async fn ingest(
            &self,
            _: &MediaIncarnation,
            _: crate::media::MediaByteStream,
            _: Option<u64>,
        ) -> Result<MediaBlob, Error> {
            Err(conflict("unsupported test ingest"))
        }
        async fn read_range(
            &self,
            blob: &MediaBlob,
            requested: std::ops::Range<u64>,
        ) -> Result<crate::media::MediaByteStream, Error> {
            assert_eq!(requested, 0..2 * crate::media::MEDIA_INTEGRITY_CHUNK as u64);
            assert!(requested.end < blob.byte_len());
            let chunks = self
                .0
                .get(requested.start as usize..requested.end as usize)
                .unwrap()
                .chunks(65_521)
                .map(|bytes| Ok(bytes.to_vec()))
                .collect::<Vec<_>>();
            Ok(Box::pin(stream::iter(chunks)))
        }
        async fn delete_incarnation(&self, _: &MediaIncarnation) -> Result<(), Error> {
            Err(conflict("unsupported test delete"))
        }
    }
    let fragmented = partial();
    let fragmented_resolver = Resolver(Arc::new(FragmentedRange(payload.clone())));
    let mut sink = RangeSink::default();
    assert_eq!(
        crate::media::read_original_job_range_to(
            catalog,
            &fragmented_resolver,
            &lease,
            &fragmented,
            &mut sink,
            &cancel,
        )
        .await
        .unwrap(),
        observation
    );
    assert_eq!(sink.bytes, expected);
    assert_eq!(sink.chunks, 2);

    let wrong_range = crate::media::MediaReadRequest::fresh(
        ticket.job_origin().unwrap().clone(),
        reference.clone(),
        0..reference.byte_len().saturating_add(1),
    );
    assert!(wrong_range.is_err());

    // Cancellation at a completed chunk boundary releases this exact read,
    // while a hard-aborted in-flight backend future stays pinned.
    let interrupted = partial();
    let stop_range = tokio_util::sync::CancellationToken::new();
    let mut sink = RangeSink {
        cancel_after_chunk: Some(stop_range.clone()),
        ..Default::default()
    };
    assert!(matches!(
        crate::media::read_original_job_range_to(
            catalog,
            &resolve,
            &lease,
            &interrupted,
            &mut sink,
            &stop_range,
        )
        .await,
        Err(Error::Cancelled)
    ));
    assert_eq!(sink.chunks, 1);
    assert!(catalog.hold_job_media(&lease, &interrupted).await.is_err());

    struct InvalidRange(usize);
    #[async_trait]
    impl MediaBlobStore for InvalidRange {
        async fn ingest(
            &self,
            _: &MediaIncarnation,
            _: crate::media::MediaByteStream,
            _: Option<u64>,
        ) -> Result<MediaBlob, Error> {
            Err(conflict("unsupported test ingest"))
        }
        async fn read_range(
            &self,
            _: &MediaBlob,
            _: std::ops::Range<u64>,
        ) -> Result<crate::media::MediaByteStream, Error> {
            Ok(Box::pin(stream::iter([Ok(vec![0; self.0])])))
        }
        async fn delete_incarnation(&self, _: &MediaIncarnation) -> Result<(), Error> {
            Err(conflict("unsupported test delete"))
        }
    }
    for invalid_len in [0, 2 * stride - 1, 2 * stride, 2 * stride + 1] {
        let invalid_request = partial();
        let resolver = Resolver(Arc::new(InvalidRange(invalid_len)));
        let mut sink = RangeSink::default();
        assert!(
            crate::media::read_original_job_range_to(
                catalog,
                &resolver,
                &lease,
                &invalid_request,
                &mut sink,
                &cancel,
            )
            .await
            .is_err()
        );
        assert!(
            sink.bytes.is_empty(),
            "invalid physical bytes must not become evidence"
        );
        assert!(
            catalog
                .hold_job_media(&lease, &invalid_request)
                .await
                .is_err()
        );
    }

    struct PendingRange(Arc<tokio::sync::Notify>);
    #[async_trait]
    impl MediaBlobStore for PendingRange {
        async fn ingest(
            &self,
            _: &MediaIncarnation,
            _: crate::media::MediaByteStream,
            _: Option<u64>,
        ) -> Result<MediaBlob, Error> {
            Err(conflict("unsupported test ingest"))
        }
        async fn read_range(
            &self,
            _: &MediaBlob,
            _: std::ops::Range<u64>,
        ) -> Result<crate::media::MediaByteStream, Error> {
            let started = self.0.clone();
            Ok(Box::pin(stream::once(async move {
                started.notify_one();
                std::future::pending::<Result<Vec<u8>, Error>>().await
            })))
        }
        async fn delete_incarnation(&self, _: &MediaIncarnation) -> Result<(), Error> {
            Err(conflict("unsupported test delete"))
        }
    }
    let pending = partial();
    let started = Arc::new(tokio::sync::Notify::new());
    let resolver = Resolver(Arc::new(PendingRange(started.clone())));
    let mut sink = RangeSink::default();
    let mut reading = Box::pin(crate::media::read_original_job_range_to(
        catalog, &resolver, &lease, &pending, &mut sink, &cancel,
    ));
    tokio::select! {
        () = started.notified() => {},
        done = &mut reading => panic!("in-flight read unexpectedly completed: {done:?}"),
    }
    drop(reading);
    assert!(sink.bytes.is_empty());
    assert!(matches!(
        catalog.hold_job_media(&lease, &pending).await.unwrap(),
        AlreadyHeld
    ));

    // Lease release/staleness cannot retire the original reader. The new
    // owner cannot reuse its hold, and retiring the old reader cannot affect
    // a concurrently acquired hold for the new worker.
    catalog.release_lease(&lease).await.unwrap();
    assert!(catalog.hold_job_media(&lease, &request).await.is_err());
    let replacement = catalog
        .acquire_lease(
            accepted.submission.thread_key(),
            "reader-two".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert!(
        catalog
            .hold_job_media(&replacement, &request)
            .await
            .is_err()
    );
    let fresh = crate::media::MediaReadRequest::fresh(
        ticket.job_origin().unwrap().clone(),
        reference.clone(),
        0..3,
    )
    .unwrap();
    let Granted(second) = catalog.hold_job_media(&replacement, &fresh).await.unwrap() else {
        panic!("new reader")
    };
    catalog.finish_media_read(&grant).await.unwrap();
    catalog.finish_media_read(&grant).await.unwrap();
    assert!(matches!(
        catalog.hold_job_media(&replacement, &fresh).await.unwrap(),
        AlreadyHeld
    ));
    catalog.finish_media_read(&second).await.unwrap();
    assert!(
        catalog.hold_job_media(&replacement, &fresh).await.is_err(),
        "released hold never revives"
    );
    // Historical reads must independently prove a later, acknowledged
    // Running reader and an exact earlier Closed source in the same thread.
    let same_job = crate::media::HistoricalMediaReadRequest::fresh(
        run.clone(),
        thread.clone(),
        reference.clone(),
        0..3,
    )
    .unwrap();
    assert!(
        catalog
            .hold_historical_job_media(&replacement, &same_job)
            .await
            .is_err()
    );

    let fenced = catalog.fenced_state(&replacement).unwrap();
    let mut closed = fenced.load(replacement.key()).await.unwrap().unwrap();
    let original_rev = closed.revision;
    closed.revision += 1;
    closed.state.complete = true;
    closed.state.messages.push(crate::Message::UserParts {
        content: vec![InputPart::Media {
            reference: reference.clone(),
        }],
    });
    fenced
        .save(replacement.key(), Some(original_rev), closed.clone())
        .await
        .unwrap();
    let mut original_record = catalog.execution_record(&run).await.unwrap().unwrap();
    original_record.status = "completed".into();
    original_record.outcome = Some(crate::RunOutcome::Completed {
        output: "closed original".into(),
        state: closed.state.clone(),
    });
    catalog
        .finish_execution(&replacement, original_record)
        .await
        .unwrap();
    assert_eq!(
        catalog.execution_job(&run).await.unwrap().unwrap().status,
        crate::runtime_contract::JobStatus::Closed
    );
    catalog.release_lease(&replacement).await.unwrap();

    let later = format!("media-later-{}", MediaIncarnation::new().as_str());
    let next = catalog
        .enqueue_program_job(submit(&later, vec![]))
        .await
        .unwrap();
    let reader = catalog
        .acquire_lease(
            next.submission.thread_key(),
            "history-reader".into(),
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    let historic = crate::media::HistoricalMediaReadRequest::fresh(
        later.clone(),
        thread.clone(),
        reference.clone(),
        0..reference.byte_len(),
    )
    .unwrap();
    assert!(
        catalog
            .hold_historical_job_media(&reader, &historic)
            .await
            .is_err(),
        "queued reader"
    );
    let claimed = catalog
        .claim_queued_job(&reader, &later, &next.digest, true)
        .await
        .unwrap()
        .unwrap();
    catalog
        .begin_execution(
            &reader,
            crate::history::ExecutionRecord {
                submission: Some(next.digest.clone()),
                run_id: later.clone(),
                thread_id: thread.clone(),
                snapshot: next.submission.snapshot.clone(),
                composition: compiled.composition_identity().to_string(),
                status: "running".into(),
                outcome: None,
                error: None,
                model_failure: None,
            },
            false,
        )
        .await
        .unwrap();
    closed.state.complete = false;
    closed.state.execution_run_id = Some(later.clone());
    closed.state.input_progress.initial = Some(claimed.saved.proof().unwrap());
    let previous_rev = closed.revision;
    closed.revision += 1;
    catalog
        .fenced_state(&reader)
        .unwrap()
        .save(reader.key(), Some(previous_rev), closed)
        .await
        .unwrap();
    catalog
        .acknowledge_initial_job_input(&reader, &claimed.saved)
        .await
        .unwrap();
    let inherited_peer = crate::media::HistoricalMediaReadRequest::fresh(
        later.clone(),
        thread.clone(),
        root_peer_reference.clone(),
        0..1,
    )
    .unwrap();
    let crate::media::MediaReadAdmission::Granted(historic_peer_grant) = catalog
        .hold_context_media(&reader, &inherited_peer)
        .await
        .unwrap()
    else {
        panic!("later root turn inherited accepted child original");
    };
    assert_eq!(
        historic_peer_grant.blob().incarnation(),
        child_ticket.incarnation()
    );
    catalog
        .finish_media_read(&historic_peer_grant)
        .await
        .unwrap();
    assert!(
        catalog.hold_job_media(&reader, &fresh).await.is_err(),
        "old original-job receipt is not current"
    );
    assert!(
        catalog
            .hold_historical_job_media(&replacement, &historic)
            .await
            .is_err(),
        "stale lease"
    );
    let different_thread = crate::media::HistoricalMediaReadRequest::fresh(
        later.clone(),
        "foreign-thread".into(),
        reference.clone(),
        0..3,
    )
    .unwrap();
    assert!(
        catalog
            .hold_historical_job_media(&reader, &different_thread)
            .await
            .is_err()
    );
    let wrong_digest_equal =
        crate::media::HistoricalMediaReadRequest::fresh(later.clone(), thread.clone(), other, 0..3)
            .unwrap();
    assert!(
        catalog
            .hold_historical_job_media(&reader, &wrong_digest_equal)
            .await
            .is_err(),
        "same digest, uncommitted source"
    );
    let (one, two) = tokio::join!(
        catalog.hold_historical_job_media(&reader, &historic),
        catalog.hold_historical_job_media(&reader, &historic)
    );
    let held = match (one.unwrap(), two.unwrap()) {
        (Granted(held), AlreadyHeld) | (AlreadyHeld, Granted(held)) => held,
        unexpected => panic!("historical one-time hold: {unexpected:?}"),
    };
    assert_eq!(held.blob().incarnation(), ticket.incarnation());
    let mut altered = serde_json::to_value(&historic).unwrap();
    altered["start"] = serde_json::json!(1);
    assert!(
        catalog
            .hold_historical_job_media(&reader, &serde_json::from_value(altered).unwrap())
            .await
            .is_err()
    );
    catalog.finish_media_read(&held).await.unwrap();
    catalog.finish_media_read(&held).await.unwrap();
    assert!(
        catalog
            .hold_historical_job_media(&reader, &historic)
            .await
            .is_err()
    );
    let second = crate::media::HistoricalMediaReadRequest::fresh(
        later.clone(),
        thread.clone(),
        reference.clone(),
        0..reference.byte_len(),
    )
    .unwrap();
    assert_eq!(
        crate::media::read_historical_job_bytes(catalog, &resolve, &reader, &second, None, &cancel)
            .await
            .unwrap(),
        payload.as_slice()
    );
    assert!(
        catalog
            .hold_historical_job_media(&reader, &second)
            .await
            .is_err()
    );
    let part = crate::media::HistoricalMediaReadRequest::fresh(
        later,
        thread,
        reference.clone(),
        range.start as u64..range.end as u64,
    )
    .unwrap();
    let mut sink = RangeSink::default();
    let observation = crate::media::read_context_media_range_to(
        catalog, &resolve, &reader, &part, &mut sink, &cancel,
    )
    .await
    .unwrap();
    assert_eq!(sink.bytes, expected);
    assert_eq!(observation.bytes_read, expected.len() as u64);
    assert!(catalog.hold_context_media(&reader, &part).await.is_err());
    catalog.release_lease(&reader).await.unwrap();
    ticket
}

#[cfg(test)]
mod source_origin_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn original_job_ticket_preserves_legacy_wire_and_digest() {
        let original = JobMediaOrigin {
            run_id: "old-run".into(),
            thread_id: "old-thread".into(),
            attachment_index: 2,
        };
        let ticket = MediaStageTicket::fresh(
            "authority".into(),
            "store".into(),
            original.clone(),
            "image/png".into(),
        )
        .unwrap();
        let wire = serde_json::to_value(&ticket).unwrap();
        assert_eq!(wire["origin"], serde_json::to_value(original).unwrap());
        let legacy = json!({
            "authority":ticket.authority,
            "store":ticket.store,
            "incarnation":ticket.incarnation,
            "writer":ticket.writer,
            "reference_id":ticket.reference_id,
            "origin":{"run_id":"old-run","thread_id":"old-thread","attachment_index":2},
            "declared_mime":"image/png"
        });
        assert_eq!(wire, legacy);
        assert_eq!(
            crate::system::content_digest(&ticket).unwrap(),
            crate::system::content_digest(&legacy).unwrap()
        );
        assert_eq!(
            serde_json::from_value::<MediaStageTicket>(legacy).unwrap(),
            ticket
        );
    }

    #[test]
    fn mailbox_source_is_disjoint_and_invalid_mixed_shapes_fail_closed() {
        use crate::mailbox::{InputAddress, InputKind};
        let origin = MailboxMediaOrigin {
            address: InputAddress {
                root_run_id: "root".into(),
                run_id: "root".into(),
                thread_id: "thread".into(),
                agent: "main".into(),
            },
            input_id: "input".into(),
            kind: InputKind::Interject,
            attachment_index: 0,
        };
        let source = MediaSourceOrigin::Mailbox(origin.clone());
        let mut wire = serde_json::to_value(&source).unwrap();
        assert_eq!(
            serde_json::from_value::<MediaSourceOrigin>(wire.clone()).unwrap(),
            source
        );
        assert!(source.job().is_err());
        wire["run_id"] = json!("forged");
        assert!(serde_json::from_value::<MediaSourceOrigin>(wire).is_err());
        let mut origin = origin;
        origin.kind = InputKind::Tool;
        assert!(
            MediaStageTicket::fresh_source(
                "authority".into(),
                "store".into(),
                origin.into(),
                "image/png".into()
            )
            .is_err()
        );
    }
}
