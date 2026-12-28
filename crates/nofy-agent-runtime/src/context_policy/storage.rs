//! Lossless durable checkpoint encoding for already-admitted context projections.
//! Archive records live in the same checkpoint authority, are immutable and
//! scoped by the owning checkpoint key/composition, and are not model-visible.
use super::StoredContextSource;
use crate::{Checkpoint, Error, Message, RunState, identity, system};
use serde_json::json;

// Avoid a companion row for small notes; this is a storage optimization,
// never an execution budget or a context policy decision.
const MIN_SOURCE_BYTES: usize = 4096;

fn invalid(reason: &str) -> Error {
    Error::Checkpoint(format!("invalid context source archive: {reason}"))
}
fn range(refs: &StoredContextSource) -> std::ops::Range<usize> {
    refs.start..refs.end
}
pub(crate) fn source_key(owner: &str, composition: &str, source: &StoredContextSource) -> String {
    identity::key_hash(
        "context-source-v1",
        &[
            owner,
            composition,
            &source.source_digest,
            &source.start.to_string(),
            &source.end.to_string(),
        ],
    )
}
fn metadata(owner: &str, source: &StoredContextSource) -> serde_json::Value {
    json!({"kind":"context-source-v1","owner":identity::key_hash_hex("context-source-owner", &[owner]),
        "start":source.start,"end":source.end,"source_digest":source.source_digest})
}
fn placeholder(
    message: &Message,
    source: &StoredContextSource,
    index: usize,
) -> Result<Message, Error> {
    match message {
        Message::Assistant { tool_calls, .. } => Ok(Message::Assistant {
            content: format!(
                "[Archived context source {} at {}]",
                source.source_digest, index
            ),
            tool_calls: tool_calls.clone(),
        }),
        Message::Tool {
            call_id, is_error, ..
        } => Ok(Message::Tool {
            call_id: call_id.clone(),
            is_error: *is_error,
            content: json!({"$nofy_context_source":source.source_digest,"index":index}),
        }),
        _ => Err(invalid("non-projectable source message")),
    }
}

/// Prepare the encoded root and immutable companion records. Save all records
/// in the existing authority before publishing the encoded root revision.
pub(crate) fn pack(
    owner: &str,
    mut checkpoint: Checkpoint,
) -> Result<(Checkpoint, Vec<(String, Checkpoint)>), Error> {
    if !checkpoint
        .state
        .context_progress
        .stored_context_sources
        .is_empty()
    {
        return Err(invalid(
            "logical checkpoint contains storage-only references",
        ));
    }
    let mut records = Vec::new();
    let projections = checkpoint.state.context_progress.active_projections.clone();
    let mut previous_end = 0;
    for projection in projections {
        projection.validate(&checkpoint.state)?;
        if projection.start < previous_end {
            return Err(invalid("overlapping projections"));
        }
        previous_end = projection.end;
        let messages = checkpoint
            .state
            .messages
            .get(projection.start..projection.end)
            .ok_or_else(|| invalid("invalid projection storage range"))?;
        let size = serde_json::to_vec(messages)
            .map_err(|e| invalid(&e.to_string()))?
            .len();
        if size < MIN_SOURCE_BYTES {
            continue;
        }
        let source = StoredContextSource {
            start: projection.start,
            end: projection.end,
            source_digest: projection.source_digest.clone(),
        };
        let replacements = messages
            .iter()
            .enumerate()
            .map(|(i, message)| placeholder(message, &source, source.start + i))
            .collect::<Result<Vec<_>, _>>()?;
        // Never externalize a range that will not actually reduce root size.
        if serde_json::to_vec(&replacements)
            .map_err(|e| invalid(&e.to_string()))?
            .len()
            >= size
        {
            continue;
        }
        let archived = Checkpoint {
            version: 1,
            revision: 1,
            composition: checkpoint.composition.clone(),
            state: RunState {
                messages: messages.to_vec(),
                data: metadata(owner, &source),
                ..Default::default()
            },
        };
        let key = source_key(owner, &checkpoint.composition, &source);
        checkpoint
            .state
            .messages
            .splice(range(&source), replacements);
        checkpoint
            .state
            .context_progress
            .stored_context_sources
            .push(source);
        records.push((key, archived));
    }
    Ok((checkpoint, records))
}

/// Validate the encoded reference manifest before any storage lookup. Keys
/// are derived internally, never accepted from a model or arbitrary record ID.
pub(crate) fn sources(
    owner: &str,
    checkpoint: &Checkpoint,
) -> Result<Vec<(StoredContextSource, String)>, Error> {
    let mut previous_end = 0;
    let mut result = Vec::new();
    for source in &checkpoint.state.context_progress.stored_context_sources {
        if source.start < previous_end
            || source.start >= source.end
            || source.end > checkpoint.state.messages.len()
            || !checkpoint
                .state
                .context_progress
                .active_projections
                .iter()
                .any(|p| {
                    p.start == source.start
                        && p.end == source.end
                        && p.source_digest == source.source_digest
                })
        {
            return Err(invalid("source reference outside certified projection"));
        }
        previous_end = source.end;
        result.push((
            source.clone(),
            source_key(owner, &checkpoint.composition, source),
        ));
    }
    Ok(result)
}

/// Unforgeable within the public API. Storage constructs a proof only after
/// validating row identity, exact source digest and original placeholders.
pub(crate) struct RestoredSource(StoredContextSource);

pub(crate) fn restore_source(
    owner: &str,
    checkpoint: &mut Checkpoint,
    source: &StoredContextSource,
    archived: Checkpoint,
) -> Result<RestoredSource, Error> {
    if archived.version != 1
        || archived.revision != 1
        || archived.composition != checkpoint.composition
        || archived.state.data != metadata(owner, source)
        || archived.state.messages.len() != source.end - source.start
        || !archived.state.context_progress.is_empty()
        || system::content_digest(&archived.state.messages)? != source.source_digest
    {
        return Err(invalid("archive identity or source digest changed"));
    }
    let expected = archived
        .state
        .messages
        .iter()
        .enumerate()
        .map(|(i, m)| placeholder(m, source, source.start + i))
        .collect::<Result<Vec<_>, _>>()?;
    if checkpoint.state.messages.get(range(source)) != Some(expected.as_slice()) {
        return Err(invalid("archived source placeholder changed"));
    }
    checkpoint
        .state
        .messages
        .splice(range(source), archived.state.messages);
    Ok(RestoredSource(source.clone()))
}
pub(crate) fn finish_restore(
    mut checkpoint: Checkpoint,
    proofs: Vec<RestoredSource>,
) -> Result<Checkpoint, Error> {
    // Each reference must have been restored by this transaction before
    // avoiding a redundant digest of exactly the same immutable data.
    let manifest = &checkpoint.state.context_progress.stored_context_sources;
    if manifest.len() != proofs.len()
        || manifest.iter().zip(&proofs).any(|(stored, proof)| {
            stored.start != proof.0.start
                || stored.end != proof.0.end
                || stored.source_digest != proof.0.source_digest
        })
    {
        return Err(invalid(
            "context archive restoration proof missing or mismatched",
        ));
    }
    checkpoint
        .state
        .context_progress
        .stored_context_sources
        .clear();
    for projection in &checkpoint.state.context_progress.active_projections {
        if proofs.iter().any(|proof| {
            proof.0.start == projection.start
                && proof.0.end == projection.end
                && proof.0.source_digest == projection.source_digest
        }) {
            projection.validate_shape(&checkpoint.state)?;
        } else {
            projection.validate(&checkpoint.state)?;
        }
    }
    Ok(checkpoint)
}

/// Exact serialized equality proves content without parsing and hashing both
/// trees. Older serializers or insertion orders fall back to canonical identity.
pub(crate) fn verify_immutable_payload(
    revision: u64,
    stored: &str,
    expected: &Checkpoint,
    expected_payload: &str,
) -> Result<(), Error> {
    if revision != expected.revision {
        return Err(invalid("archive revision changed"));
    }
    if stored == expected_payload {
        return Ok(());
    }
    let decoded: Checkpoint =
        serde_json::from_str(stored).map_err(|_| invalid("archive payload malformed"))?;
    if decoded.revision != revision {
        return Err(invalid("archive revision changed"));
    }
    verify_immutable(&decoded, expected)
}
pub(crate) fn verify_immutable(existing: &Checkpoint, expected: &Checkpoint) -> Result<(), Error> {
    if system::content_digest(existing)? != system::content_digest(expected)? {
        return Err(invalid("immutable archive record changed"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_policy::{ActiveContextProjection, ContextUpdate};
    fn original() -> Checkpoint {
        let messages = vec![
            Message::System {
                content: "system".into(),
            },
            Message::User {
                content: "goal".into(),
            },
            Message::Assistant {
                content: "".into(),
                tool_calls: vec![crate::ToolCall {
                    id: "tool-call".into(),
                    name: "read".into(),
                    arguments: json!({}),
                }],
            },
            Message::Tool {
                call_id: "tool-call".into(),
                content: json!({"tool_id":"read","value":{"secret":"HIDDEN"},"model_output":[{"type":"text","text":"evidence".repeat(1500)}]}),
                is_error: false,
            },
        ];
        let mut state = RunState {
            messages,
            ..Default::default()
        };
        state.hook_progress.input_start_index = Some(1);
        let mut update = state.messages.clone();
        update[3] = Message::Tool {
            call_id: "tool-call".into(),
            content: json!("short note"),
            is_error: false,
        };
        let projection = ActiveContextProjection::from_update(
            &state,
            &ContextUpdate {
                messages: update,
                retained_from: 4,
                retained_at: 4,
                input_tokens: 0,
                output_tokens: 0,
                metadata: json!({}),
            },
        )
        .unwrap();
        projection.install(&mut state);
        Checkpoint {
            version: 1,
            revision: 3,
            composition: "composition".into(),
            state,
        }
    }

    /// Profile real SQLite checkpoint transactions without provider calls.
    /// This is diagnostic rather than a CI timing threshold. A fixed-size
    /// tail change must preserve the entire logical transcript on every load.
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    #[ignore = "manual storage amplification profile"]
    async fn checkpoint_archive_scaling_profile() {
        use crate::{Checkpointer, durable::SqliteStore};
        use std::time::Instant;

        for count in [8usize, 32, 64] {
            let mut all = original();
            for i in 1..count {
                let call = format!("tool-{i}");
                all.state.messages.push(Message::Assistant {
                    content: "".into(),
                    tool_calls: vec![crate::ToolCall {
                        id: call.clone(),
                        name: "read".into(),
                        arguments: json!({}),
                    }],
                });
                let start = all.state.messages.len();
                all.state.messages.push(Message::Tool {
                    call_id: call.clone(),
                    content: json!({"text":"evidence".repeat(2000)}),
                    is_error: false,
                });
                let end = all.state.messages.len();
                let mut messages = all.state.messages.clone();
                *messages.get_mut(start).unwrap() = Message::Tool {
                    call_id: call,
                    content: json!("short summary"),
                    is_error: false,
                };
                ActiveContextProjection::from_update(
                    &all.state,
                    &ContextUpdate {
                        messages,
                        retained_from: end,
                        retained_at: end,
                        input_tokens: 0,
                        output_tokens: 0,
                        metadata: json!({}),
                    },
                )
                .unwrap()
                .install(&mut all.state);
            }
            for mode in ["raw", "archive", "segmented"] {
                let archive = mode != "raw";
                let mut cp = all.clone();
                if !archive {
                    cp.state.context_progress.active_projections.clear();
                }
                if mode == "segmented" {
                    cp.state.complete = true;
                }
                cp.revision = 1;
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("profile.sqlite");
                let store = SqliteStore::open(&path).unwrap();
                let owner = "profile";
                let encode_start = Instant::now();
                let (root_bytes, archive_bytes, record_count) = if mode == "segmented" {
                    // Profile the canonical v3 writer, not the read-only v2
                    // migration fixture. Derive the expected physical records
                    // from the same plan and native codec before the DB write.
                    use crate::context_policy::{history_catalog, history_segments};
                    let mut plan = history_segments::plan_catalog(owner, cp.clone(), None).unwrap();
                    let mut head = plan.root.history_catalog_head.clone().unwrap();
                    let mut previous = None;
                    let mut archive_bytes = 0;
                    let mut blobs = std::collections::BTreeSet::new();
                    let count = plan.chunks.len();
                    assert!(count > 0);
                    for chunk in &plan.chunks {
                        let proofs = plan.chunk_proofs(head.visible_end(), chunk.len()).unwrap();
                        let (blob, node, next) =
                            history_catalog::append(&head, previous.as_ref(), chunk, proofs)
                                .unwrap();
                        archive_bytes += node.bytes.len();
                        if blobs.insert(blob.id) {
                            archive_bytes += blob.bytes.len();
                        }
                        previous = Some(node);
                        head = next;
                    }
                    assert_eq!(blobs.len(), count);
                    assert_eq!(head.visible_end(), cp.state.messages.len() as u64);
                    plan.finish(head).unwrap();
                    (
                        serde_json::to_vec(&plan.root).unwrap().len(),
                        archive_bytes,
                        count,
                    )
                } else {
                    let (root, records) = pack(owner, cp.clone()).unwrap();
                    (
                        serde_json::to_vec(&root).unwrap().len(),
                        records
                            .iter()
                            .map(|(_, r)| serde_json::to_vec(r).unwrap().len())
                            .sum(),
                        records.len(),
                    )
                };
                let pack_us = encode_start.elapsed().as_micros();
                if mode != "segmented" {
                    assert_eq!(record_count, if archive { count } else { 0 });
                }
                let start = Instant::now();
                store.save(owner, None, cp.clone()).await.unwrap();
                let initial_save_us = start.elapsed().as_micros();
                let mut write_us = Vec::new();
                let mut read_us = Vec::new();
                for rev in 2..=6u64 {
                    cp.revision = rev;
                    cp.state.control_sequence = rev;
                    let start = Instant::now();
                    store.save(owner, Some(rev - 1), cp.clone()).await.unwrap();
                    write_us.push(start.elapsed().as_micros());
                    let start = Instant::now();
                    let restored = store.load(owner).await.unwrap().unwrap();
                    read_us.push(start.elapsed().as_micros());
                    assert_eq!(
                        system::content_digest(&restored).unwrap(),
                        system::content_digest(&cp).unwrap()
                    );
                }
                let db = rusqlite::Connection::open(&path).unwrap();
                let physical_root:u64=db.query_row("SELECT length(CAST(payload AS BLOB)) FROM agent_runtime_checkpoints WHERE key=?1",[owner],|r|r.get(0)).unwrap();
                let (companion_count,companion_bytes):(u64,u64)=db.query_row("SELECT count(*),coalesce(sum(length(CAST(payload AS BLOB))),0) FROM agent_runtime_checkpoints WHERE key<>?1",[owner],|r|Ok((r.get(0)?,r.get(1)?))).unwrap();
                let (companion_count, companion_bytes) = if mode == "segmented" {
                    assert_eq!(companion_count, 0, "v3 must not write legacy companions");
                    let (nodes, node_bytes): (u64, u64) = db.query_row(
                        "SELECT count(*),coalesce(sum(length(CAST(payload AS BLOB))),0) FROM agent_runtime_history_nodes_v1",
                        [], |r| Ok((r.get(0)?, r.get(1)?)),
                    ).unwrap();
                    let (blobs, blob_bytes, messages): (u64, u64, u64) = db.query_row(
                        "SELECT count(*),coalesce(sum(length(CAST(payload AS BLOB))),0),coalesce(sum(message_count),0) FROM agent_runtime_history_blobs_v1",
                        [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    ).unwrap();
                    let (revision, visible_end): (u64, u64) = db.query_row(
                        "SELECT revision,visible_end FROM agent_runtime_history_roots_v1 WHERE checkpoint_key=?1",
                        [owner], |r| Ok((r.get(0)?, r.get(1)?)),
                    ).unwrap();
                    assert_eq!(nodes as usize, record_count);
                    assert_eq!(blobs, nodes);
                    assert_eq!(messages, cp.state.messages.len() as u64);
                    assert_eq!(visible_end, messages);
                    assert_eq!(revision, cp.revision);
                    assert_eq!((node_bytes + blob_bytes) as usize, archive_bytes);
                    (nodes, node_bytes + blob_bytes)
                } else {
                    assert_eq!(companion_count as usize, record_count);
                    (companion_count, companion_bytes)
                };
                write_us.sort_unstable();
                read_us.sort_unstable();
                println!(
                    "checkpoint_io {}",
                    json!({"scopes":count,"mode":mode,"archive":archive,"logical_bytes":serde_json::to_vec(&cp).unwrap().len(),
                    "pack_us":pack_us,"encoded_root_bytes":root_bytes,"encoded_archive_bytes":archive_bytes,
                    "initial_save_us":initial_save_us,"median_resave_us":write_us[2],"median_load_us":read_us[2],
                    "stored_root_bytes":physical_root,"stored_companion_count":companion_count,"stored_companion_bytes":companion_bytes})
                );
            }
        }
    }
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sealed_projection_certificate_does_not_accept_changed_source_or_summary() {
        use crate::{Checkpointer, durable::SqliteStore};
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(&dir.path().join("certified.sqlite")).unwrap();
        let mut cp = original();
        cp.revision = 1;
        cp.state.complete = true;
        cp.state.messages.push(Message::Assistant {
            content: "closed evidence".repeat(7000),
            tool_calls: vec![],
        });
        store.save("certified", None, cp.clone()).await.unwrap();
        assert_eq!(
            system::content_digest(&store.load("certified").await.unwrap().unwrap()).unwrap(),
            system::content_digest(&cp).unwrap()
        );

        cp.revision = 2;
        let mut wrong = cp.clone();
        wrong
            .state
            .context_progress
            .active_projections
            .first_mut()
            .unwrap()
            .source_digest = "0".repeat(64);
        assert!(store.save("certified", Some(1), wrong).await.is_err());
        let mut wrong = cp.clone();
        wrong
            .state
            .context_progress
            .active_projections
            .first_mut()
            .unwrap()
            .summary = Message::User {
            content: "invalid summary".into(),
        };
        assert!(store.save("certified", Some(1), wrong).await.is_err());
        let mut wrong = cp.clone();
        *wrong.state.messages.get_mut(3).unwrap() = Message::Tool {
            call_id: "tool-call".into(),
            content: json!("changed raw source"),
            is_error: false,
        };
        assert!(store.save("certified", Some(1), wrong).await.is_err());
        store.save("certified", Some(1), cp.clone()).await.unwrap();
        assert_eq!(
            system::content_digest(&store.load("certified").await.unwrap().unwrap()).unwrap(),
            system::content_digest(&cp).unwrap()
        );
    }
    #[test]
    fn scoped_archive_roundtrip_and_corruption_fails_closed() {
        let logical = original();
        let (encoded, records) = pack("thread", logical.clone()).unwrap();
        assert_eq!(records.len(), 1);
        assert!(
            serde_json::to_vec(&encoded).unwrap().len() * 3
                < serde_json::to_vec(&logical).unwrap().len()
        );
        assert!(!serde_json::to_string(&encoded).unwrap().contains("HIDDEN"));
        let refs = sources("thread", &encoded).unwrap();
        assert_eq!(refs[0].1, records[0].0);
        assert_ne!(sources("other", &encoded).unwrap()[0].1, records[0].0);
        let mut wrong = encoded.clone();
        assert!(restore_source("other", &mut wrong, &refs[0].0, records[0].1.clone()).is_err());
        let mut wrong = encoded.clone();
        wrong.state.messages[3] = Message::Tool {
            call_id: "forged".into(),
            content: json!({}),
            is_error: false,
        };
        assert!(restore_source("thread", &mut wrong, &refs[0].0, records[0].1.clone()).is_err());
        assert!(finish_restore(encoded.clone(), Vec::new()).is_err());
        let archive = &records[0].1;
        let exact = serde_json::to_string(archive).unwrap();
        let pretty = serde_json::to_string_pretty(archive).unwrap();
        verify_immutable_payload(1, &exact, archive, &exact).unwrap();
        verify_immutable_payload(1, &pretty, archive, &exact).unwrap();
        assert!(verify_immutable_payload(2, &exact, archive, &exact).is_err());
        let wrong = exact.replace("HIDDEN", "CHANGED");
        assert!(verify_immutable_payload(1, &wrong, archive, &exact).is_err());
        let mut restored = encoded;
        let proof =
            restore_source("thread", &mut restored, &refs[0].0, records[0].1.clone()).unwrap();
        let restored = finish_restore(restored, vec![proof]).unwrap();
        assert_eq!(
            system::content_digest(&restored).unwrap(),
            system::content_digest(&logical).unwrap()
        );
        assert!(
            restored
                .state
                .context_progress
                .stored_context_sources
                .is_empty()
        );
    }
    #[cfg(feature = "sqlite")]
    #[tokio::test]
    async fn sqlite_authority_archives_once_and_reopens_logical_source_fail_closed() {
        use crate::{Checkpointer, durable::SqliteStore};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.sqlite");
        let mut logical = original();
        logical.revision = 1;
        let expected = system::content_digest(&logical).unwrap();
        let store = SqliteStore::open(&path).unwrap();
        store.save("thread", None, logical.clone()).await.unwrap();
        assert_eq!(
            system::content_digest(&store.load("thread").await.unwrap().unwrap()).unwrap(),
            expected
        );
        {
            let db = rusqlite::Connection::open(&path).unwrap();
            let stored: String = db
                .query_row(
                    "SELECT payload FROM agent_runtime_checkpoints WHERE key='thread'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let stored: Checkpoint = serde_json::from_str(&stored).unwrap();
            assert_eq!(
                stored.state.context_progress.stored_context_sources.len(),
                1
            );
            assert!(
                serde_json::to_vec(&stored).unwrap().len() * 3
                    < serde_json::to_vec(&logical).unwrap().len()
            );
            let count:u64=db.query_row("SELECT COUNT(*) FROM agent_runtime_checkpoints WHERE key LIKE 'context-source-v1:%'",[],|row|row.get(0)).unwrap();
            assert_eq!(count, 1);
        }
        logical.revision = 2;
        store
            .save("thread", Some(1), logical.clone())
            .await
            .unwrap();
        drop(store);
        let copy = dir.path().join("archive-copy.sqlite");
        let snapshot = crate::durable::transport::inspect_snapshot(&path).unwrap();
        let copied = crate::durable::transport::copy_snapshot(&path, &copy, &snapshot).unwrap();
        assert_eq!(snapshot, copied);
        let copied_store = SqliteStore::open(&copy).unwrap();
        assert_eq!(
            system::content_digest(&copied_store.load("thread").await.unwrap().unwrap()).unwrap(),
            system::content_digest(&logical).unwrap()
        );
        drop(copied_store);
        let reopened = SqliteStore::open(&path).unwrap();
        assert_eq!(
            system::content_digest(&reopened.load("thread").await.unwrap().unwrap()).unwrap(),
            system::content_digest(&logical).unwrap()
        );
        {
            let db = rusqlite::Connection::open(&path).unwrap();
            let count:u64=db.query_row("SELECT COUNT(*) FROM agent_runtime_checkpoints WHERE key LIKE 'context-source-v1:%'",[],|row|row.get(0)).unwrap();
            assert_eq!(count, 1, "immutable archive is not repeated");
            db.execute(
                "DELETE FROM agent_runtime_checkpoints WHERE key LIKE 'context-source-v1:%'",
                [],
            )
            .unwrap();
        }
        assert!(
            reopened.load("thread").await.is_err(),
            "missing source cannot be served as a summary"
        );
    }
    #[cfg(feature = "network-storage")]
    async fn network_authority_roundtrip(url: &str) {
        use crate::{Checkpointer, network_storage::NetworkRuntimeCore};
        let key = format!("context-archive-fixture/{}", uuid::Uuid::new_v4());
        let mut logical = original();
        logical.revision = 1;
        let store = NetworkRuntimeCore::connect(url).await.unwrap();
        let (_, records) = pack(&key, logical.clone()).unwrap();
        store.save(&key, None, logical.clone()).await.unwrap();
        assert_eq!(
            system::content_digest(&store.load(&key).await.unwrap().unwrap()).unwrap(),
            system::content_digest(&logical).unwrap()
        );
        let archived = store.load(&records[0].0).await.unwrap().unwrap();
        verify_immutable(&archived, &records[0].1).unwrap();
        logical.revision = 2;
        store.save(&key, Some(1), logical.clone()).await.unwrap();
        drop(store);
        let reopened = NetworkRuntimeCore::connect(url).await.unwrap();
        assert_eq!(
            system::content_digest(&reopened.load(&key).await.unwrap().unwrap()).unwrap(),
            system::content_digest(&logical).unwrap()
        );
        verify_immutable(
            &reopened.load(&records[0].0).await.unwrap().unwrap(),
            &records[0].1,
        )
        .unwrap();
    }
    #[cfg(feature = "network-storage")]
    #[tokio::test]
    #[ignore = "requires dedicated PostgreSQL test database"]
    async fn postgres_context_source_archive_roundtrip() {
        network_authority_roundtrip(
            &std::env::var("NOFY_TEST_RUNTIME_POSTGRES_URL").expect("dedicated PostgreSQL fixture"),
        )
        .await;
    }
    #[cfg(feature = "network-storage")]
    #[tokio::test]
    #[ignore = "requires dedicated MySQL test database"]
    async fn mysql_context_source_archive_roundtrip() {
        network_authority_roundtrip(
            &std::env::var("NOFY_TEST_RUNTIME_MYSQL_URL").expect("dedicated MySQL fixture"),
        )
        .await;
    }
}
