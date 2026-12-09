//! Hashed scope identities. Every composition update and child run folds its
//! identity into a fixed-length SHA-256 digest (`HashedV2`).
use crate::{Error, RunContext};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdentityScheme {
    /// Folds every composition update as well as its initial definition.
    #[default]
    HashedV2,
}

pub(crate) fn composition(_scheme: Option<IdentityScheme>, identity: String) -> String {
    format!(
        "composition-hash-v2:{:x}",
        Sha256::digest(identity.as_bytes())
    )
}

pub(crate) fn extend(_scheme: Option<IdentityScheme>, identity: String) -> String {
    composition(Some(IdentityScheme::HashedV2), identity)
}

pub(crate) fn bind(
    _context: &mut RunContext,
    _explicit: Option<IdentityScheme>,
) -> Result<(), Error> {
    Ok(())
}

pub(crate) fn child_id(
    _context: &RunContext,
    parent_thread: &str,
    parent_run: &str,
    sequence: Option<u64>,
    call_id: &str,
) -> String {
    let identity = serde_json::to_vec(&(parent_thread, parent_run, sequence, call_id))
        .expect("scope identity contains strings and an integer");
    format!("child-hash-v2:{:x}", Sha256::digest(identity))
}
