//! Durable pre-publication protocol. Only trusted Host/SDK code owns these
//! tickets. A stage is not a source reference, model-visible object, or
//! authority to physically delete storage; that requires separate reachability
//! and writer/read fences in the owning Runtime transaction.
use super::{MediaBlob, MediaIncarnation};
use crate::Error;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

fn conflict(message: &str) -> Error {
    Error::Checkpoint(format!("media stage: {message}"))
}

/// Exact origin reserved before ingest. It is checked against the actual
/// committed ProgramSubmission, never used on its own to authorize a read.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobMediaOrigin {
    pub run_id: String,
    pub thread_id: String,
    /// Position within PendingInterjection.attachments, not framed text.
    pub attachment_index: u64,
}

impl JobMediaOrigin {
    pub(super) fn validate(&self) -> Result<(), Error> {
        if [&self.run_id, &self.thread_id]
            .into_iter()
            .any(|id| id.trim().is_empty() || id.len() > 4096)
        {
            return Err(conflict("invalid job origin identity"));
        }
        Ok(())
    }
}

/// Model-facing reference metadata: no physical locator, writer ticket, or
/// storage path. Possession of the opaque id/digest does not grant access.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaReference {
    id: String,
    declared_mime: String,
    sha256: String,
    byte_len: u64,
}

fn valid_mime(value: &str) -> bool {
    let Some((kind, subtype)) = value.split_once('/') else {
        return false;
    };
    value.len() <= 256
        && [kind, subtype].into_iter().all(|token| {
            !token.is_empty()
                && token
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&b))
        })
}
impl MediaReference {
    /// Export exact metadata without granting original-byte access.
    pub fn descriptor(&self) -> nofy_tool::runtime::MediaReferenceDescriptor {
        nofy_tool::runtime::MediaReferenceDescriptor {
            id: self.id.clone(),
            declared_mime: self.declared_mime.clone(),
            sha256: self.sha256.clone(),
            byte_len: self.byte_len,
        }
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn declared_mime(&self) -> &str {
        &self.declared_mime
    }
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
    pub fn byte_len(&self) -> u64 {
        self.byte_len
    }
    pub fn validate(&self) -> Result<(), Error> {
        MediaIncarnation::parse(self.id.clone())?;
        if !valid_mime(&self.declared_mime)
            || !super::canonical_digest(&self.sha256)
            || self.byte_len == 0
        {
            return Err(conflict("invalid reference metadata"));
        }
        Ok(())
    }
}

/// Generated before any byte I/O. Retrying an admission after lost ACK must
/// submit the same ticket, never accidentally allocate a second incarnation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaStageTicket {
    authority: String,
    store: String,
    incarnation: MediaIncarnation,
    writer: MediaIncarnation,
    reference_id: String,
    origin: JobMediaOrigin,
    declared_mime: String,
}

impl MediaStageTicket {
    pub fn fresh(
        authority: String,
        store: String,
        origin: JobMediaOrigin,
        declared_mime: String,
    ) -> Result<Self, Error> {
        let ticket = Self {
            authority,
            store,
            incarnation: MediaIncarnation::new(),
            writer: MediaIncarnation::new(),
            reference_id: MediaIncarnation::new().as_str().to_owned(),
            origin,
            declared_mime,
        };
        ticket.validate()?;
        Ok(ticket)
    }

    pub fn authority(&self) -> &str {
        &self.authority
    }
    pub fn store(&self) -> &str {
        &self.store
    }
    pub fn incarnation(&self) -> &MediaIncarnation {
        &self.incarnation
    }

    pub fn reference_id(&self) -> &str {
        &self.reference_id
    }
    pub fn origin(&self) -> &JobMediaOrigin {
        &self.origin
    }
    pub fn validate(&self) -> Result<(), Error> {
        self.origin.validate()?;
        MediaIncarnation::parse(self.reference_id.clone())?;
        self.incarnation.validate()?;
        self.writer.validate()?;
        if self.authority.is_empty()
            || self.authority.len() > 16384
            || self.store.is_empty()
            || self.store.len() > 1024
            || self.authority.chars().any(char::is_control)
            || self.store.chars().any(char::is_control)
            || self.writer == self.incarnation
            || self.reference_id == self.incarnation.as_str()
            || self.reference_id == self.writer.as_str()
            || !valid_mime(&self.declared_mime)
        {
            return Err(conflict("invalid authority/store/writer identity"));
        }
        Ok(())
    }
}

/// Reserved and verified are *not* visible to agents. Abandoned retains the
/// non-reusable identity, and forbids any later writer acknowledgement; it is
/// not by itself a physical deletion permit.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum MediaStageState {
    Reserved,
    Verified {
        blob: MediaBlob,
    },
    Reachable {
        blob: MediaBlob,
    },
    Abandoned {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verified: Option<MediaBlob>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaStage {
    ticket: MediaStageTicket,
    state: MediaStageState,
}

impl MediaStage {
    pub fn ticket(&self) -> &MediaStageTicket {
        &self.ticket
    }
    pub fn state(&self) -> &MediaStageState {
        &self.state
    }

    /// A trusted producer can construct the descriptor from a confirmed
    /// original, but it becomes reachable only in the owning job admission.
    pub fn reference(&self) -> Result<MediaReference, Error> {
        let blob = match &self.state {
            MediaStageState::Verified { blob } | MediaStageState::Reachable { blob } => blob,
            _ => return Err(conflict("stage has no publishable reference")),
        };
        self.validate_for(&self.ticket)?;
        let reference = MediaReference {
            id: self.ticket.reference_id.clone(),
            declared_mime: self.ticket.declared_mime.clone(),
            sha256: blob.sha256().to_owned(),
            byte_len: blob.byte_len(),
        };
        reference.validate()?;
        Ok(reference)
    }

    // Only the existing Runtime admission transaction may invoke this.
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn publish_job(
        mut self,
        authority: &str,
        origin: &JobMediaOrigin,
        reference: &MediaReference,
        allow_publish: bool,
    ) -> Result<Self, Error> {
        if self.ticket.authority() != authority
            || self.ticket.origin() != origin
            || &self.reference()? != reference
        {
            return Err(conflict(
                "media source or reference does not match admitted job",
            ));
        }
        match &self.state {
            MediaStageState::Reachable { .. } => Ok(self),
            MediaStageState::Verified { blob } if allow_publish => {
                self.state = MediaStageState::Reachable { blob: blob.clone() };
                Ok(self)
            }
            _ => Err(conflict(
                "media reference not committed by original admission",
            )),
        }
    }

    pub fn validate_for(&self, ticket: &MediaStageTicket) -> Result<(), Error> {
        ticket.validate()?;
        if &self.ticket != ticket {
            return Err(conflict("original reservation identity differs"));
        }
        if let MediaStageState::Verified { blob }
        | MediaStageState::Reachable { blob }
        | MediaStageState::Abandoned {
            verified: Some(blob),
        } = &self.state
        {
            blob.validate()?;
            if blob.incarnation() != ticket.incarnation() {
                return Err(conflict("verified receipt incarnation mismatch"));
            }
        }
        Ok(())
    }
}

/// Media descriptors carried by one concrete job admission. The caller uses
/// the real submission fields and original attachment order, not a requested
/// scope supplied by an Agent.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn job_media_references(
    submission: &crate::runtime_contract::ProgramSubmission,
) -> Result<Vec<(JobMediaOrigin, &MediaReference)>, Error> {
    let mut references = Vec::new();
    if let Some(input) = &submission.input {
        for (index, attachment) in input.attachments.iter().enumerate() {
            if let crate::InputPart::Media { reference } = attachment {
                reference.validate()?;
                references.push((
                    JobMediaOrigin {
                        run_id: submission.run_id.clone(),
                        thread_id: submission.thread_id.clone(),
                        attachment_index: u64::try_from(index)
                            .map_err(|_| conflict("attachment index overflow"))?,
                    },
                    reference,
                ));
            }
        }
    }
    Ok(references)
}

/// Shared transition semantics drive the real SQLite and network authority
/// adapters. Adapters lock/CAS the exact original row in the parent transaction.
#[derive(Clone, Debug)]
pub enum MediaStageCommand {
    Reserve,
    Verify(MediaBlob),
    Abandon,
}

impl MediaStageCommand {
    pub fn apply(
        self,
        ticket: &MediaStageTicket,
        previous: Option<MediaStage>,
    ) -> Result<MediaStage, Error> {
        ticket.validate()?;
        let Some(mut current) = previous else {
            return match self {
                Self::Reserve => Ok(MediaStage {
                    ticket: ticket.clone(),
                    state: MediaStageState::Reserved,
                }),
                _ => Err(conflict("original reservation missing")),
            };
        };
        current.validate_for(ticket)?;
        match (self, &current.state) {
            (Self::Reserve, _) => {}
            (Self::Verify(blob), MediaStageState::Reserved) => {
                blob.validate()?;
                if blob.incarnation() != ticket.incarnation() {
                    return Err(conflict("receipt is for another incarnation"));
                }
                current.state = MediaStageState::Verified { blob };
            }
            (
                Self::Verify(blob),
                MediaStageState::Verified { blob: original }
                | MediaStageState::Reachable { blob: original },
            ) if &blob == original => {}
            (Self::Verify(_), _) => {
                return Err(conflict(
                    "cannot replace or revive verified/abandoned stage",
                ));
            }
            (Self::Abandon, MediaStageState::Reserved) => {
                current.state = MediaStageState::Abandoned { verified: None };
            }
            (Self::Abandon, MediaStageState::Verified { blob }) => {
                current.state = MediaStageState::Abandoned {
                    verified: Some(blob.clone()),
                };
            }
            (Self::Abandon, MediaStageState::Abandoned { .. }) => {}
            (Self::Abandon, MediaStageState::Reachable { .. }) => {
                return Err(conflict("reachable source cannot be abandoned"));
            }
        }
        Ok(current)
    }
}

/// Optional durable staging capability of a RuntimeAuthority. No model tool
/// receives this port. Later source admission can atomically make a verified
/// object reachable, and GC must additionally protect physical writer liveness.
#[async_trait]
pub trait MediaStageCatalog: Send + Sync {
    async fn mutate_media_stage(
        &self,
        ticket: &MediaStageTicket,
        command: MediaStageCommand,
    ) -> Result<MediaStage, Error>;
    async fn media_stage(&self, ticket: &MediaStageTicket) -> Result<Option<MediaStage>, Error>;
}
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
    ticket
}

/// Exercise the real queue admission rather than a stand-alone state mock.
#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
pub(crate) async fn publication_contract<
    A: crate::runtime_contract::RuntimeAuthority + MediaStageCatalog + super::JobMediaReadCatalog,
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
    let mut descriptors = Vec::new();
    for stage in [&ticket, &wrong_position] {
        catalog
            .mutate_media_stage(stage, MediaStageCommand::Reserve)
            .await
            .unwrap();
        let blob = store
            .ingest(
                stage.incarnation(),
                Box::pin(stream::iter([Ok(b"raw evidence".to_vec())])),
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
    let request =
        super::MediaReadRequest::fresh(ticket.origin().clone(), reference.clone(), 4..12).unwrap();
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

    let mut wrong_origin = ticket.origin().clone();
    wrong_origin.attachment_index = 1;
    let wrong_request =
        super::MediaReadRequest::fresh(wrong_origin, reference.clone(), 4..12).unwrap();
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
    let wrong_reference =
        super::MediaReadRequest::fresh(ticket.origin().clone(), other.clone(), 4..12).unwrap();
    assert!(
        catalog
            .hold_job_media(&lease, &wrong_reference)
            .await
            .is_err(),
        "equal bytes are not permission"
    );
    use super::MediaReadAdmission::{AlreadyHeld, Granted};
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
    impl super::MediaStoreResolver for Resolver {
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
        super::MediaReadRequest::fresh(
            ticket.origin().clone(),
            reference.clone(),
            0..reference.byte_len(),
        )
        .unwrap()
    };
    let materialization = full();
    assert!(
        super::read_original_job_bytes(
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
        super::read_original_job_bytes(catalog, &resolve, &lease, &materialization, None, &cancel)
            .await
            .unwrap(),
        b"raw evidence"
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
        super::read_original_job_bytes(catalog, &resolve, &lease, &cancelled, None, &stopped).await,
        Err(Error::Cancelled)
    ));
    assert_eq!(
        super::read_original_job_bytes(catalog, &resolve, &lease, &cancelled, None, &cancel)
            .await
            .unwrap(),
        b"raw evidence"
    );

    struct IncorrectBytes;
    #[async_trait]
    impl MediaBlobStore for IncorrectBytes {
        async fn ingest(
            &self,
            _: &MediaIncarnation,
            _: super::MediaByteStream,
            _: Option<u64>,
        ) -> Result<MediaBlob, Error> {
            Err(conflict("unsupported test ingest"))
        }
        async fn read_range(
            &self,
            _: &MediaBlob,
            _: std::ops::Range<u64>,
        ) -> Result<super::MediaByteStream, Error> {
            Ok(Box::pin(stream::iter([Ok(b"bad evidence".to_vec())])))
        }
        async fn delete_incarnation(&self, _: &MediaIncarnation) -> Result<(), Error> {
            Err(conflict("unsupported test delete"))
        }
    }
    let corrupt = full();
    assert!(
        super::read_original_job_bytes(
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
    let fresh =
        super::MediaReadRequest::fresh(ticket.origin().clone(), reference.clone(), 0..3).unwrap();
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
    let same_job = super::HistoricalMediaReadRequest::fresh(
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
    let historic = super::HistoricalMediaReadRequest::fresh(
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
    let different_thread = super::HistoricalMediaReadRequest::fresh(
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
        super::HistoricalMediaReadRequest::fresh(later.clone(), thread.clone(), other, 0..3)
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
    let second = super::HistoricalMediaReadRequest::fresh(
        later,
        thread,
        reference.clone(),
        0..reference.byte_len(),
    )
    .unwrap();
    assert_eq!(
        super::read_historical_job_bytes(catalog, &resolve, &reader, &second, None, &cancel)
            .await
            .unwrap(),
        b"raw evidence"
    );
    assert!(
        catalog
            .hold_historical_job_media(&reader, &second)
            .await
            .is_err()
    );
    catalog.release_lease(&reader).await.unwrap();
    ticket
}
