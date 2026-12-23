//! Shared typed retention coverage and decoder. Storage adapters own the
//! snapshot, source ordering and proof of inherited auxiliary state.
use crate::{Error, registry::ModuleDefinition};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
pub(crate) mod decode;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetentionLimits {
    pub max_rows: u64,
    pub max_bytes: u64,
    pub timeout_ms: u64,
}
impl Default for RetentionLimits {
    fn default() -> Self {
        Self {
            max_rows: 100_000,
            max_bytes: 256 * 1024 * 1024,
            timeout_ms: 2000,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct RetentionOrigin {
    pub kind: String,
    pub key: String,
    pub slot: String,
}
#[derive(Clone, Debug, Serialize)]
pub struct RetentionCoverage {
    pub rows: u64,
    pub bytes: u64,
    pub fingerprint: String,
    pub opaque_compositions: u64,
    pub decoded_compositions: u64,
    pub covered_compositions: u64,
    pub opaque_samples: Vec<RetentionOrigin>,
}
pub struct RetentionInspection<T> {
    pub value: T,
    pub coverage: RetentionCoverage,
}
pub(crate) struct Scan {
    pub(crate) coverage: RetentionCoverage,
    pub(crate) hash: Sha256,
    pub(crate) start: std::time::Instant,
    pub(crate) limits: RetentionLimits,
    pub(crate) unbounded: bool,
    pub(crate) known_compositions: std::collections::BTreeMap<String, Vec<ModuleDefinition>>,
    pub(crate) produced_compositions: std::collections::BTreeSet<String>,
}
impl Scan {
    pub(crate) fn new(limits: RetentionLimits) -> Self {
        Self {
            coverage: RetentionCoverage {
                rows: 0,
                bytes: 0,
                fingerprint: String::new(),
                opaque_compositions: 0,
                decoded_compositions: 0,
                covered_compositions: 0,
                opaque_samples: Vec::new(),
            },
            hash: Sha256::new(),
            start: std::time::Instant::now(),
            limits,
            unbounded: false,
            known_compositions: Default::default(),
            produced_compositions: Default::default(),
        }
    }
    pub(crate) fn check(&self) -> Result<(), Error> {
        if self.unbounded {
            return Ok(());
        }
        if self.coverage.rows > self.limits.max_rows
            || self.coverage.bytes > self.limits.max_bytes
            || self.start.elapsed().as_millis() > u128::from(self.limits.timeout_ms)
        {
            return Err(failure("retention inspection exceeded its limits"));
        }
        Ok(())
    }
    fn opaque(&mut self, origin: RetentionOrigin) {
        self.coverage.opaque_compositions += 1;
        if self.coverage.opaque_samples.len() < 16 {
            self.coverage.opaque_samples.push(origin);
        }
    }
}
pub(crate) fn failure(message: &str) -> Error {
    Error::Checkpoint(message.into())
}
pub(crate) fn account(scan: &mut Scan, size: u64, key_bytes: usize) -> Result<(), Error> {
    scan.check()?;
    let bytes = size.saturating_add(key_bytes as u64);
    if size > 64 * 1024 * 1024
        || !scan.unbounded
            && (scan.coverage.rows >= scan.limits.max_rows
                || scan.coverage.bytes.saturating_add(bytes) > scan.limits.max_bytes)
    {
        return Err(failure("retention row/count/byte limit exceeded"));
    }
    scan.coverage.rows += 1;
    scan.coverage.bytes += bytes;
    Ok(())
}
