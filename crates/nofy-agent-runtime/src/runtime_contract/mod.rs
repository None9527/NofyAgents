//! Backend-neutral persisted and wire contracts for supervised execution.
//! These are data and commands, not grants to execute them. The authority must
//! verify the original request, lease, release and durable receipt atomically.
mod approval;
mod authority_handle;
mod budget;
mod execution;
mod hook_effects;
mod job_mutations;
mod mutations;
mod queries;
mod recovery;
mod session;
mod session_mutations;
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) mod session_title;
mod submission;
mod work;

pub use approval::*;
pub use authority_handle::*;
pub use budget::*;
pub use execution::*;
pub use hook_effects::*;
pub use job_mutations::*;
pub use mutations::*;
pub use queries::*;
pub use recovery::*;
pub use session::*;
pub use session_mutations::*;
pub use submission::*;
pub use work::*;

/// One transactional runtime authority, shared by Supervisor and Host.
/// SQL adapters implement this once and issue a single fenced state.
pub trait RuntimeAuthorityPort:
    crate::lease::LeaseAuthority<Proof = crate::lease::Lease, State: FencedHookEffects>
    + RunLifecycle
    + JobLifecycle
    + WorkLifecycle
    + SessionLifecycle
    + ApprovalLifecycle
    + BudgetLifecycle
    + RecoveryLifecycle
    + RuntimeQueries
    + crate::Checkpointer
    + crate::governance::BudgetStore
    + crate::mailbox::MailboxSender
    + RuntimeNotifications
{
    /// Optional media catalog bound to this same authority, not a separate routing layer.
    fn media_catalog(&self) -> Option<&dyn crate::media::MediaCatalog> {
        None
    }
    /// Observation timestamps are not authoritative lease expiry time.
    fn event_clock(&self) -> std::sync::Arc<dyn crate::lease::Clock>;
    /// Only definite retryable renew failures (not fence loss) return true.
    fn retryable_renew_error(&self, _error: &crate::Error) -> bool {
        false
    }
}

/// Notification counters are only wake-up hints. Consumers must reread the
/// committed authority and handle polling after disconnect.
pub trait RuntimeNotifications: Send + Sync {
    fn observe_workspace(&self) -> tokio::sync::watch::Receiver<crate::events::WorkspaceChanges>;
    fn watch_run(&self, run: &str) -> Result<tokio::sync::watch::Receiver<u64>, crate::Error>;
}

/// Cloneable ownership is required by the shared worker; the underlying
/// object-safe port can be erased once at Host assembly.
pub trait RuntimeAuthority: RuntimeAuthorityPort + Clone + 'static {}
impl<A: RuntimeAuthorityPort + Clone + 'static> RuntimeAuthority for A {}

// Stable compatibility names for session public callers.
pub use session::{PolicySelection as SessionPolicySelection, SessionError as SessionCommandError};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn portable_command_contract_preserves_legacy_wire_semantics() {
        for value in [
            json!({"kind":"metadata"}),
            json!({"kind":"metadata","display_name":null}),
            json!({"kind":"metadata","display_name":"Renamed"}),
            json!({"kind":"set_pin_mode","pin_mode":{"mode":"follow_active"}}),
        ] {
            let command: SessionChange = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(serde_json::to_value(command).unwrap(), value);
        }
        assert_eq!(
            serde_json::to_value(JobStatus::Waiting).unwrap(),
            json!("waiting")
        );
        let mode: ApprovalMode = serde_json::from_value(json!("guarded")).unwrap();
        assert_eq!(serde_json::to_value(mode).unwrap(), json!("auto"));
        let command = RunControlCommand::ResumeChildCancel(ChildCancelResumeCommand {
            command_id: "command".into(),
            address: crate::mailbox::InputAddress {
                root_run_id: "root".into(),
                run_id: "child".into(),
                thread_id: "thread".into(),
                agent: "worker".into(),
            },
            through: 7,
        });
        let encoded = serde_json::to_value(command).unwrap();
        assert_eq!(encoded["kind"], "resume_child_cancel");
        assert_eq!(encoded["command"]["through"], 7);
        let decoded: RunControlCommand = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), encoded);
    }
}

#[cfg(all(test, any(feature = "sqlite", feature = "network-storage")))]
mod controlled_tests;
