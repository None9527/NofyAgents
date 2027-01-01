//! Local catalog binding and renewable native scheduler ownership. The local
//! sentinel records only durable logical identity, never connection secrets.
use super::*;
use nofy_agent_runtime::{
    admission::CommitAdmission,
    network_storage::{NativeScheduler, NetworkRuntimeCore},
};
use serde::{Deserialize, Serialize};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;

const PROTOCOL: &str = "nofy.network-runtime-binding/v1";
const TTL: Duration = Duration::from_secs(30);

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    protocol: String,
    deployment: String,
    initial_endpoint: String,
    authority: Option<String>,
}
pub(crate) struct LocalBinding {
    root: PathBuf,
    value: Binding,
    _physical: nofy_fs::storage::OwnedFileLock,
}
impl LocalBinding {
    pub(crate) fn prepare(state: &Path, url: &str) -> Result<Self> {
        for name in [
            "runtime.sqlite",
            "runtime.sqlite-wal",
            "runtime.sqlite-shm",
            "loader/runtime-history/authority.json",
        ] {
            if state
                .join(name)
                .try_exists()
                .map_err(storage::unavailable)?
            {
                return Err(HostError::Invalid(
                    "existing SQLite runtime cannot be implicitly replaced by network storage"
                        .into(),
                ));
            }
        }
        let parsed = url::Url::parse(url)
            .map_err(|_| HostError::Invalid("invalid native runtime database URL".into()))?;
        let scheme = match parsed.scheme() {
            "postgres" | "postgresql" => "postgres",
            "mysql" => "mysql",
            _ => {
                return Err(HostError::Invalid(
                    "native runtime requires PostgreSQL or MySQL".into(),
                ));
            }
        };
        let host = parsed
            .host_str()
            .ok_or_else(|| HostError::Invalid("native runtime database host missing".into()))?;
        if parsed.path().trim_matches('/').is_empty() {
            return Err(HostError::Invalid(
                "native runtime requires an explicitly named database".into(),
            ));
        }
        let port = parsed
            .port()
            .unwrap_or(if scheme == "mysql" { 3306 } else { 5432 });
        let endpoint =
            storage::hash(format!("{scheme}|{host}|{port}|{}", parsed.path()).as_bytes());
        let loader = storage::directory(&state.join("loader"))?;
        let root = storage::directory(&loader.join("network-runtime"))?;
        let path = root.join("host.lock");
        storage::atomic(&path, b"", 0o600, false)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true);
        let file = nofy_fs::path::open_no_follow(&options, &path).map_err(storage::unavailable)?;
        fs2::FileExt::try_lock_exclusive(&file)
            .map_err(|_| HostError::Control(nofy_agent_runtime::control::ControlError::Busy))?;
        let path = root.join("binding.json");
        let value = if path.try_exists().map_err(storage::unavailable)? {
            let v: Binding =
                serde_json::from_slice(&storage::read(&path, 8192)?).map_err(|_| {
                    HostError::Unavailable("native runtime binding metadata unreadable".into())
                })?;
            if v.protocol != PROTOCOL
                || uuid::Uuid::parse_str(&v.deployment).is_err()
                || v.initial_endpoint.len() != 64
                || v.authority
                    .as_ref()
                    .is_some_and(|id| !id.starts_with("nofy-runtime/"))
                || v.authority.is_none() && v.initial_endpoint != endpoint
            {
                return Err(HostError::Invalid(
                    "native runtime deployment binding changed".into(),
                ));
            }
            v
        } else {
            let v = Binding {
                protocol: PROTOCOL.into(),
                deployment: uuid::Uuid::new_v4().to_string(),
                initial_endpoint: endpoint,
                authority: None,
            };
            storage::atomic(
                &path,
                &serde_json::to_vec(&v).map_err(storage::unavailable)?,
                0o600,
                false,
            )?;
            v
        };
        Ok(Self {
            root,
            value,
            _physical: nofy_fs::storage::OwnedFileLock::from_locked_file(file),
        })
    }
    fn complete(&mut self, authority: &str) -> Result<()> {
        if let Some(expected) = &self.value.authority {
            if expected != authority {
                return Err(HostError::Invalid(
                    "native runtime authority changed".into(),
                ));
            }
            return Ok(());
        }
        self.value.authority = Some(authority.to_owned());
        storage::atomic(
            &self.root.join("binding.json"),
            &serde_json::to_vec(&self.value).map_err(storage::unavailable)?,
            0o600,
            true,
        )
    }
}

pub(crate) struct NetworkOwner {
    pub(crate) core: NetworkRuntimeCore,
    scheduler: NativeScheduler,
    local: LocalBinding,
    alive: AtomicBool,
    degraded: AtomicBool,
    heartbeat_stop: CancellationToken,
}
impl NetworkOwner {
    pub(crate) async fn open(
        mut local: LocalBinding,
        url: &str,
        policy: Arc<dyn CommitAdmission>,
        loader: Loader,
    ) -> Result<Arc<Self>> {
        let base = match &local.value.authority {
            Some(expected) => {
                NetworkRuntimeCore::reopen_managed(
                    url,
                    local.value.deployment.clone(),
                    policy,
                    expected,
                )
                .await?
            }
            None => {
                NetworkRuntimeCore::connect_managed(url, local.value.deployment.clone(), policy)
                    .await?
            }
        };
        // Acquire the database generation before any Host performs durable
        // execution. A copied catalog cannot obtain a second active scheduler.
        let issued_after = tokio::time::Instant::now();
        let (core, scheduler) = base.activate_scheduler(TTL).await?;
        let authority = core.authority_identity().to_owned();
        let initialized = tokio::task::spawn_blocking(move || -> Result<LocalBinding> {
            local.complete(&authority)?;
            Ok(local)
        })
        .await
        .map_err(storage::unavailable)?;
        let local = match initialized {
            Ok(local) => local,
            Err(error) => {
                let _ = scheduler.release().await;
                return Err(error);
            }
        };
        let owner = Arc::new(Self {
            core,
            scheduler,
            local,
            alive: AtomicBool::new(true),
            degraded: AtomicBool::new(false),
            heartbeat_stop: CancellationToken::new(),
        });
        let weak = Arc::downgrade(&owner);
        let stop = owner.heartbeat_stop.clone();
        tokio::spawn(async move {
            let mut confirmed_after = issued_after;
            let mut delay = Duration::from_secs(8);
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {}
                }
                let Some(owner) = weak.upgrade() else { break };
                let attempt_started = tokio::time::Instant::now();
                // Use the start of the last *confirmed* renewal as a
                // conservative lower bound on the lease's expiry. No
                // unconfirmed acknowledgement may extend that window.
                let safe_deadline = confirmed_after + TTL;
                let renewed = if attempt_started >= safe_deadline {
                    None
                } else {
                    tokio::select! {
                        _ = stop.cancelled() => break,
                        result = tokio::time::timeout_at(safe_deadline, owner.scheduler.renew()) => result.ok()
                    }
                };
                match renewed {
                    Some(Ok(())) => {
                        confirmed_after = attempt_started;
                        owner.degraded.store(false, Ordering::Release);
                        delay = Duration::from_secs(8);
                    }
                    Some(Err(error)) if heartbeat_can_recover(&error) => {
                        // Temporarily pause new admission while attempting
                        // to renew the *same* proof. Existing storage
                        // writes still require independent DB fence checks.
                        if !owner.degraded.swap(true, Ordering::AcqRel) {
                            eprintln!(
                                "native scheduler renewal unconfirmed; admission paused: {error}"
                            );
                        }
                        delay = Duration::from_secs(1);
                    }
                    failure => {
                        if let Some(Err(error)) = failure {
                            eprintln!("native scheduler renewal cannot continue: {error}");
                        } else {
                            eprintln!(
                                "native scheduler renewal proof expired or cannot be confirmed"
                            );
                        }
                        owner.alive.store(false, Ordering::Release);
                        owner.heartbeat_stop.cancel();
                        break;
                    }
                }
            }
        });
        owner.recover_retirement(loader).await?;
        Ok(owner)
    }
    pub(crate) fn healthy(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.degraded.load(Ordering::Acquire)
    }
    pub(crate) fn can_recover(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }
    pub(crate) async fn close(&self) -> Result<()> {
        self.heartbeat_stop.cancel();
        self.alive.store(false, Ordering::Release);
        self.scheduler.release().await?;
        Ok(())
    }
}
fn heartbeat_can_recover(error: &nofy_agent_runtime::Error) -> bool {
    use nofy_agent_runtime::{Error, StorageFailureKind};
    error.transient_storage_failure()
        || matches!(error, Error::Storage(failure) if failure.kind == StorageFailureKind::CommitUnknown)
}

impl Drop for NetworkOwner {
    fn drop(&mut self) {
        self.heartbeat_stop.cancel();
        if self.alive.swap(false, Ordering::AcqRel)
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let lease = self.scheduler.clone();
            handle.spawn(async move {
                let _ = lease.release().await;
            });
        }
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct RetirementIntent {
    protocol: String,
    token: String,
    command: super::unload::UnloadCommand,
}
impl RetirementIntent {
    fn read(root: &Path) -> Result<Option<Self>> {
        let path = root.join("retirement.json");
        if !path.try_exists().map_err(storage::unavailable)? {
            return Ok(None);
        }
        let v: Self =
            serde_json::from_slice(&storage::read(&path, 65536)?).map_err(storage::unavailable)?;
        if v.protocol != "nofy.network-retirement/v1" || uuid::Uuid::parse_str(&v.token).is_err() {
            return Err(HostError::Unavailable(
                "native retirement intent invalid".into(),
            ));
        }
        v.command.validate()?;
        Ok(Some(v))
    }
    fn persist(root: &Path, command: super::unload::UnloadCommand) -> Result<Self> {
        if let Some(intent) = Self::read(root)? {
            if intent.command != command {
                return Err(HostError::Control(
                    nofy_agent_runtime::control::ControlError::Busy,
                ));
            }
            return Ok(intent);
        }
        let intent = Self {
            protocol: "nofy.network-retirement/v1".into(),
            token: uuid::Uuid::new_v4().to_string(),
            command,
        };
        storage::atomic(
            &root.join("retirement.json"),
            &serde_json::to_vec(&intent).map_err(storage::unavailable)?,
            0o600,
            false,
        )?;
        Ok(intent)
    }
    fn clear(&self, root: &Path) -> Result<()> {
        if Self::read(root)?.as_ref() != Some(self) {
            return Err(HostError::Unavailable(
                "native retirement intent changed".into(),
            ));
        }
        std::fs::remove_file(root.join("retirement.json")).map_err(storage::unavailable)?;
        nofy_fs::durable::sync_directory(root).map_err(storage::unavailable)?;
        Ok(())
    }
}
impl NetworkOwner {
    async fn recover_retirement(&self, loader: Loader) -> Result<()> {
        let root = self.local.root.clone();
        let intent = tokio::task::spawn_blocking(move || RetirementIntent::read(&root))
            .await
            .map_err(storage::unavailable)??;
        let pending = self.core.pending_retirement().await?;
        let expected = intent.as_ref().map(|i| i.token.as_str());
        let actual = pending.as_ref().map(|p| p.token());
        // A local physical journal is resumable only under its exact durable
        // database token. Foreign maintenance must never authorize deletion.
        let desired = intent.clone();
        let allowed = expected.is_some() && expected == actual;
        if expected.is_some() && actual.is_some() && !allowed {
            return Err(HostError::Unavailable(
                "native retirement token belongs to another command".into(),
            ));
        }
        let recover = loader.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let status = recover.unload.status()?;
            if let Some(receipt) = status.pending.as_ref()
                && (!allowed
                    || desired
                        .as_ref()
                        .is_none_or(|i| i.command != receipt.command))
            {
                return Err(HostError::Unavailable(
                    "unmatched native retirement journal; refuse physical recovery".into(),
                ));
            }
            recover.recover_objects()
        })
        .await
        .map_err(storage::unavailable)??;
        if let Some(intent) = intent {
            if actual.is_some() && !allowed {
                return Err(HostError::Unavailable(
                    "native retirement token belongs to another command".into(),
                ));
            }
            // Either no physical mutation began, or the matching durable local
            // journal has completed. An ack-lost release is safe to read back.
            if !self.finish_retirement_if_settled(&loader, &intent).await? {
                return Err(HostError::Unavailable(
                    "native retirement recovery did not settle its journal".into(),
                ));
            }
        }
        Ok(())
    }
    pub(super) async fn prepare_retirement(
        &self,
        command: super::unload::UnloadCommand,
    ) -> Result<RetirementIntent> {
        let root = self.local.root.clone();
        let existing = tokio::task::spawn_blocking({
            let root = root.clone();
            move || RetirementIntent::read(&root)
        })
        .await
        .map_err(storage::unavailable)??;
        if existing.is_none() && self.core.pending_retirement().await?.is_some() {
            return Err(HostError::Control(
                nofy_agent_runtime::control::ControlError::Busy,
            ));
        }
        let intent = tokio::task::spawn_blocking(move || RetirementIntent::persist(&root, command))
            .await
            .map_err(storage::unavailable)??;
        self.core.begin_retirement_with_token(&intent.token).await?;
        Ok(intent)
    }
    pub(super) async fn finish_retirement_if_settled(
        &self,
        loader: &Loader,
        intent: &RetirementIntent,
    ) -> Result<bool> {
        let store = loader.unload.clone();
        let status = tokio::task::spawn_blocking(move || store.status())
            .await
            .map_err(storage::unavailable)??;
        if status.pending.is_some() || status.admission_blocked {
            return Ok(false);
        }
        if let Some(pending) = self.core.pending_retirement().await? {
            if pending.token() != intent.token {
                return Err(HostError::Unavailable(
                    "native retirement token changed".into(),
                ));
            }
            self.core.finish_retirement(&pending).await?;
        }
        let root = self.local.root.clone();
        let intent = intent.clone();
        tokio::task::spawn_blocking(move || intent.clear(&root))
            .await
            .map_err(storage::unavailable)??;
        Ok(true)
    }
}

#[cfg(test)]
mod heartbeat_error_tests {
    use super::*;
    use nofy_agent_runtime::{StorageFailure, StorageFailureKind as Kind, StoragePhase};
    #[test]
    fn only_same_proof_transient_or_missing_ack_is_eligible_for_renewal() {
        for (kind, expected) in [
            (Kind::Busy, true),
            (Kind::Unavailable, true),
            (Kind::CommitUnknown, true),
            (Kind::Fault, false),
            (Kind::FenceLost, false),
            (Kind::Conflict, false),
            (Kind::PlacementReadOnly, false),
        ] {
            let fault =
                StorageFailure::new(kind, StoragePhase::Operation, "network", "fixture").into();
            assert_eq!(heartbeat_can_recover(&fault), expected);
        }
    }
}
