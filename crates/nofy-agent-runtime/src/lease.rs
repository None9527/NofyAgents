//! Durable lease and fenced execution state contracts, independent of SQL.
//! A proof is not permission on its own: every operation must verify it against
//! the same authority in the transaction that observes or mutates durable state.
use crate::{Checkpointer, Error, governance::BudgetStore, mailbox::InputInbox};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}
pub struct SystemClock;
impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(i64::MAX as u128) as u64
    }
}

#[derive(Clone, Debug)]
pub struct Lease {
    authority: String,
    pub(crate) key: String,
    pub(crate) owner: String,
    pub(crate) fence: i64,
}
impl Lease {
    /// Construct a proof after the backend has atomically acquired ownership.
    /// The receiving backend must still validate the persisted owner/fence/expiry.
    pub fn issued(
        authority: String,
        key: String,
        owner: String,
        fence: i64,
    ) -> Result<Self, Error> {
        if authority.is_empty() || key.is_empty() || owner.is_empty() || fence <= 0 {
            return Err(Error::Checkpoint("invalid lease proof".into()));
        }
        Ok(Self {
            authority,
            key,
            owner,
            fence,
        })
    }
    pub fn authority(&self) -> &str {
        &self.authority
    }
    pub fn key(&self) -> &str {
        &self.key
    }
    pub fn owner(&self) -> &str {
        &self.owner
    }
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn checkpoint_epoch(&self) -> crate::state::CheckpointEpoch {
        crate::state::CheckpointEpoch {
            scope: crate::identity::key_hash("checkpoint-owner-v1", &[&self.authority, &self.key]),
            generation: self.fence,
        }
    }
    pub fn fence(&self) -> i64 {
        self.fence
    }
}

/// All three capabilities must be issued by the same authority, under the same
/// lease. This is not a promise of atomicity across separate method calls;
/// compound control-plane mutations need their own transactional commands.
#[async_trait::async_trait]
pub trait LeaseAuthority: Send + Sync {
    type Proof: Clone + Send + Sync + 'static;
    type State: Checkpointer + InputInbox + BudgetStore + Clone + 'static;
    fn authority_identity(&self) -> &str;
    async fn acquire_lease(
        &self,
        key: String,
        owner: String,
        ttl: Duration,
    ) -> Result<Self::Proof, Error>;
    async fn renew_lease(&self, lease: &Self::Proof, ttl: Duration) -> Result<(), Error>;
    async fn release_lease(&self, lease: &Self::Proof) -> Result<(), Error>;
    fn fenced_state(&self, lease: &Self::Proof) -> Result<Self::State, Error>;
}
