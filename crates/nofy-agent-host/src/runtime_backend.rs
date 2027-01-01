//! Selection and maintenance stay separate from the erased execution authority.
#[cfg(feature = "network-runtime-storage")]
use crate::HostError;
use crate::{Result, loader};
use nofy_agent_runtime::{
    durable::SqliteStore,
    registry::ModuleDefinition,
    retention_contract::{RetentionInspection, RetentionLimits, RetentionOrigin},
    runtime_contract::RuntimeHandle,
};
use std::sync::Arc;

#[derive(Default)]
pub(crate) enum RuntimeSelection {
    #[default]
    Sqlite,
    #[cfg(feature = "network-runtime-storage")]
    Network(zeroize::Zeroizing<String>),
}

pub(crate) enum PreparedStorage {
    Ready(RuntimeBackend),
    #[cfg(feature = "network-runtime-storage")]
    Network {
        local: loader::network_runtime::LocalBinding,
        url: zeroize::Zeroizing<String>,
    },
}
#[derive(Clone)]
pub(crate) enum RuntimeBackend {
    Sqlite {
        store: SqliteStore,
        history: Arc<loader::runtime_history::Control>,
    },
    #[cfg(feature = "network-runtime-storage")]
    Network(Arc<loader::network_runtime::NetworkOwner>),
}

/// Shared execution lifetime guard, not a second store or lease authority.
#[derive(Clone)]
pub struct RuntimeExecutionGuard {
    _inner: Guard,
}
#[derive(Clone)]
enum Guard {
    Sqlite {
        _lease: Arc<loader::runtime_history::HistoryLease>,
    },
    #[cfg(feature = "network-runtime-storage")]
    Network {
        _owner: Arc<loader::network_runtime::NetworkOwner>,
    },
}

impl RuntimeBackend {
    pub(crate) fn handle(&self) -> RuntimeHandle {
        match self {
            Self::Sqlite { store, .. } => RuntimeHandle::erase(store.clone()),
            #[cfg(feature = "network-runtime-storage")]
            Self::Network(owner) => RuntimeHandle::erase(owner.core.clone()),
        }
    }
    pub(crate) fn sqlite(&self) -> Result<&SqliteStore> {
        match self {
            Self::Sqlite { store, .. } => Ok(store),
            #[cfg(feature = "network-runtime-storage")]
            Self::Network(_) => Err(HostError::Invalid(
                "selected runtime does not have a SQLite storage file".into(),
            )),
        }
    }
    pub(crate) fn history(&self) -> Result<&Arc<loader::runtime_history::Control>> {
        match self {
            Self::Sqlite{history,..}=>Ok(history),
            #[cfg(feature="network-runtime-storage")]
            Self::Network(_)=>Err(HostError::Invalid("SQLite file placement and transfer are unsupported for the selected native runtime".into())),
        }
    }
    pub(crate) fn execution(&self) -> Result<Option<RuntimeExecutionGuard>> {
        match self {
            Self::Sqlite { history, .. } => {
                Ok(history.execution()?.map(|lease| RuntimeExecutionGuard {
                    _inner: Guard::Sqlite { _lease: lease },
                }))
            }
            #[cfg(feature = "network-runtime-storage")]
            Self::Network(owner) => {
                if !owner.can_recover() {
                    return Err(HostError::Unavailable(
                        "native runtime scheduler ownership cannot be established".into(),
                    ));
                }
                if !owner.healthy() {
                    // Renewal is temporarily unconfirmed; wait for the
                    // original lease to recover rather than admit new work.
                    return Ok(None);
                }
                Ok(Some(RuntimeExecutionGuard {
                    _inner: Guard::Network {
                        _owner: owner.clone(),
                    },
                }))
            }
        }
    }
    /// Only new work admissions are gated here. Read-only inspection and
    /// explicit recovery controls keep consulting the authoritative store.
    pub(crate) fn require_admission(&self) -> Result<()> {
        #[cfg(feature = "network-runtime-storage")]
        if let Self::Network(owner) = self
            && !owner.healthy()
        {
            return Err(HostError::Unavailable(
                "native runtime scheduler unavailable; new admission paused".into(),
            ));
        }
        Ok(())
    }
    pub(crate) async fn inspect_retained_modules<T: Send + 'static>(
        &self,
        limits: RetentionLimits,
        initial: T,
        visit: impl FnMut(
            &mut T,
            &RetentionOrigin,
            &[&ModuleDefinition],
        ) -> std::result::Result<(), nofy_agent_runtime::Error>
        + Send
        + 'static,
    ) -> std::result::Result<RetentionInspection<T>, nofy_agent_runtime::Error> {
        match self {
            Self::Sqlite { store, .. } => {
                store.inspect_retained_modules(limits, initial, visit).await
            }
            #[cfg(feature = "network-runtime-storage")]
            Self::Network(owner) => {
                owner
                    .core
                    .inspect_retained_modules(limits, initial, visit)
                    .await
            }
        }
    }
    pub(crate) fn register_managed_sqlite_files(
        &self,
        files: Vec<std::path::PathBuf>,
    ) -> Result<()> {
        match self {
            Self::Sqlite { history, .. } => history.register_managed_sqlite_files(files),
            #[cfg(feature = "network-runtime-storage")]
            Self::Network(_) => Ok(()), // private extension files are not native runtime placement targets
        }
    }
    pub(crate) async fn close(&self) -> Result<()> {
        match self {
            Self::Sqlite { .. } => Ok(()),
            #[cfg(feature = "network-runtime-storage")]
            Self::Network(owner) => owner.close().await,
        }
    }
    pub(crate) fn native(&self) -> bool {
        match self {
            Self::Sqlite { .. } => false,
            #[cfg(feature = "network-runtime-storage")]
            Self::Network(_) => true,
        }
    }
}
