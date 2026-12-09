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

/// Collision-free, infallible SHA-256 hex digest over `tag` and length-prefixed `parts`.
pub(crate) fn key_hash_hex(tag: &str, parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hasher.update((tag.len() as u64).to_be_bytes());
    hasher.update(tag.as_bytes());
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    format!("{:x}", hasher.finalize())
}

/// Collision-free, infallible scalar key digest: `{tag}:{sha256_hex}`.
pub(crate) fn key_hash(tag: &str, parts: &[&str]) -> String {
    format!("{tag}:{}", key_hash_hex(tag, parts))
}

pub(crate) fn child_id(
    _context: &RunContext,
    parent_thread: &str,
    parent_run: &str,
    sequence: Option<u64>,
    call_id: &str,
) -> String {
    let seq = sequence.map_or_else(|| "none".to_string(), |n| format!("some:{n}"));
    key_hash("child-hash-v2", &[parent_thread, parent_run, &seq, call_id])
}
