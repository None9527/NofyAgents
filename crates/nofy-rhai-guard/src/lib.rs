//! Unified in-process safety guard and pure core package for all Rhai engines.
//!
//! Enforces:
//! - A hard compound evaluation memory ceiling (16 MiB by default, separately
//!   declared and input-scaled for model protocol adapters) across
//!   both cumulative heap allocations and live variables/containers/call frames.
//! - Fail-closed accounting for write-locked shared closure captures (`Union::Shared`) and
//!   large non-refcounted container clones (`Map` keys / nested containers) during `on_var`.
//! - Complete shadowing of Rhai's `CharsStream` (`string.chars()` and `string.chars` getter)
//!   with bounded, metered `Array<char>` results so zero unmetered heap containers exist.
//! - `set_fast_operators(false)` plus pre-checked, allocation-metered overrides for all
//!   heap-growing string, array, map, and formatting primitives (`+`, `+=`, `append`,
//!   `replace`, `pad`, `to_upper`/`make_upper`, `to_lower`/`make_lower`, `to_chars`,
//!   `split`, `split_rev`, `to_blob`, `to_json`, `to_debug`/`debug`, `to_string`/`print`,
//!   `keys`, `values`, `push`, `insert`, `mixin`, `fill_with`).
//! - Streaming `serde::de::DeserializeSeed` bounded JSON parser that rejects oversized
//!   node counts, nesting depth, and accumulated bytes before allocating a full DOM.
pub mod ast_cache;
pub mod bounded_json;
mod container_overrides;
pub mod json;
mod limits;
mod memory;
mod pure_core;
mod string_overrides;
#[cfg(test)]
mod tests;

pub use crate::bounded_json::{
    BoundedJsonError, MAX_EVAL_MEMORY_BYTES, MAX_JSON_DEPTH, MAX_JSON_NODES,
    MAX_MODEL_PROTOCOL_EVAL_MEMORY_BYTES, MAX_SINGLE_STRING_BYTES,
};
pub use crate::limits::install;
pub use crate::memory::{
    MemoryGuard, parse_bounded_json, parse_bounded_json_objects, resident_dynamic_bytes,
};
pub use crate::pure_core::register_pure_core;

pub(crate) type ExclusiveRange = std::ops::Range<rhai::INT>;
pub(crate) type InclusiveRange = std::ops::RangeInclusive<rhai::INT>;

pub const MAX_CALL_LEVELS: usize = 32;
pub const MAX_STRINGS_INTERNED: usize = 1024;
