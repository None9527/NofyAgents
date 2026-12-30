//! Unified in-process safety guard and pure core package for all Rhai engines.
//!
//! Enforces:
//! - A hard compound evaluation memory ceiling (16 MiB by default, separately\n//!   declared and input-scaled for model protocol adapters) across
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
pub mod json;

use rhai::packages::{
    ArithmeticPackage, BasicArrayPackage, BasicFnPackage, BasicIteratorPackage, BasicMapPackage,
    BasicMathPackage, BasicStringPackage, LogicPackage, MoreStringPackage, Package,
};
use rhai::{Array, Blob, Dynamic, Engine, EvalAltResult, FnPtr, ImmutableString, Map, Position};
use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Number, Value};
use std::fmt::Write as _;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

type ExclusiveRange = std::ops::Range<rhai::INT>;
type InclusiveRange = std::ops::RangeInclusive<rhai::INT>;

pub const MAX_EVAL_MEMORY_BYTES: usize = 16 * 1024 * 1024;
/// Larger, explicitly declared protocol-only ceiling; general script guards remain unchanged.
pub const MAX_MODEL_PROTOCOL_EVAL_MEMORY_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_SINGLE_STRING_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CALL_LEVELS: usize = 32;
pub const MAX_STRINGS_INTERNED: usize = 1024;
pub const MAX_JSON_DEPTH: usize = 64;
pub const MAX_JSON_NODES: usize = 65_536;

const MAX_MEASURE_DEPTH: usize = 128;
const LOW_WATER_BYTES: usize = 512 * 1024;
const LOW_WATER_VAR_STRIDE: usize = 4;
const DEEP_CLONE_CHARGE_THRESHOLD: usize = 512 * 1024;
const MEMORY_LIMIT_LABEL: &str = "Evaluation memory limit (16 MiB)";

rhai::def_package! {
    /// Explicit pure capability package: excludes blocking `sleep` (`LanguageCorePackage`)
    /// and ambient wall-clock `timestamp` (`BasicTimePackage`).
    PureCorePackage(lib) :
        ArithmeticPackage,
        BasicMathPackage,
        LogicPackage,
        BasicStringPackage,
        MoreStringPackage,
        BasicIteratorPackage,
        BasicArrayPackage,
        BasicMapPackage,
        BasicFnPackage
    {}
}

thread_local! {
    static PURE_CORE_PACKAGE: PureCorePackage = PureCorePackage::new();
}

/// Register the shared pure Rhai core package onto a raw engine.
pub fn register_pure_core(engine: &mut Engine) {
    PURE_CORE_PACKAGE.with(|package| {
        package.register_into_engine(engine);
    });
}

/// Compound live-scope + cumulative-allocation memory guard for one Rhai evaluation step.
pub struct MemoryGuard {
    limit: usize,
    max_map_key_bytes: AtomicUsize,
    alloc_bytes: AtomicUsize,
    last_alloc_snapshot: AtomicUsize,
    frame_bytes: [AtomicUsize; MAX_CALL_LEVELS + 1],
    high_level: AtomicUsize,
    last_level: AtomicUsize,
    last_total: AtomicUsize,
    var_ticks: AtomicUsize,
    exceeded: AtomicBool,
}

impl MemoryGuard {
    pub fn new(limit: usize) -> Arc<Self> {
        Self::with_bounded_limit(limit.min(MAX_EVAL_MEMORY_BYTES))
    }
    /// For model protocol adapters only, with their separately validated ceiling.
    pub fn for_model_protocol(limit: usize) -> Arc<Self> {
        Self::with_bounded_limit(limit.min(MAX_MODEL_PROTOCOL_EVAL_MEMORY_BYTES))
    }
    fn with_bounded_limit(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            max_map_key_bytes: AtomicUsize::new(MAX_SINGLE_STRING_BYTES),
            alloc_bytes: AtomicUsize::new(0),
            last_alloc_snapshot: AtomicUsize::new(0),
            frame_bytes: std::array::from_fn(|_| AtomicUsize::new(0)),
            high_level: AtomicUsize::new(0),
            last_level: AtomicUsize::new(0),
            last_total: AtomicUsize::new(0),
            var_ticks: AtomicUsize::new(0),
            exceeded: AtomicBool::new(false),
        })
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    pub fn is_exceeded(&self) -> bool {
        self.exceeded.load(Ordering::Relaxed)
    }

    pub fn allocated_bytes(&self) -> usize {
        self.alloc_bytes.load(Ordering::Relaxed)
    }

    /// Charge `bytes` against the cumulative single-evaluation allocation budget.
    /// Trips immediately and returns an uncatchable `ErrorDataTooLarge` on overflow.
    pub fn charge_alloc(&self, bytes: usize) -> Result<(), Box<EvalAltResult>> {
        if self.is_exceeded() {
            return Err(self.trip());
        }
        if bytes == 0 {
            return Ok(());
        }
        let prev = self.alloc_bytes.fetch_add(bytes, Ordering::Relaxed);
        let total = prev.saturating_add(bytes);
        if total > self.limit {
            return Err(self.trip());
        }
        Ok(())
    }

    /// Remaining cumulative allocation budget in bytes.
    pub fn remaining_alloc(&self) -> usize {
        let used = self.alloc_bytes.load(Ordering::Relaxed);
        self.limit.saturating_sub(used)
    }

    /// Remaining live-memory budget based on the latest scope snapshot and cumulative usage.
    fn remaining_live_budget(&self) -> usize {
        let used_alloc = self.alloc_bytes.load(Ordering::Relaxed);
        let used_live = self.last_total.load(Ordering::Relaxed);
        self.limit.saturating_sub(used_alloc.max(used_live))
    }

    pub fn trip(&self) -> Box<EvalAltResult> {
        self.exceeded.store(true, Ordering::Relaxed);
        Box::new(EvalAltResult::ErrorDataTooLarge(
            if self.limit == MAX_EVAL_MEMORY_BYTES {
                MEMORY_LIMIT_LABEL.into()
            } else {
                format!("Evaluation memory limit ({} bytes)", self.limit)
            },
            Position::NONE,
        ))
    }

    fn check_scope(
        &self,
        scope: &rhai::Scope<'_>,
        call_level: usize,
    ) -> Result<(), Box<EvalAltResult>> {
        if self.is_exceeded() {
            return Err(self.trip());
        }
        let level = call_level.min(MAX_CALL_LEVELS);
        let prev_high = self.high_level.load(Ordering::Relaxed);
        if prev_high > level {
            for slot in self
                .frame_bytes
                .get((level + 1)..=prev_high.min(MAX_CALL_LEVELS))
                .into_iter()
                .flatten()
            {
                slot.store(0, Ordering::Relaxed);
            }
            self.high_level.store(level, Ordering::Relaxed);
        } else if level > prev_high {
            self.high_level.store(level, Ordering::Relaxed);
        }

        let mut other_frames = 0usize;
        for slot in self.frame_bytes.get(..level).into_iter().flatten() {
            other_frames = other_frames.saturating_add(slot.load(Ordering::Relaxed));
            if other_frames > self.limit {
                return Err(self.trip());
            }
        }
        let remaining = self.limit - other_frames;

        let mut scope_bytes = 0usize;
        let max_map_key_bytes = self.max_map_key_bytes.load(Ordering::Relaxed);
        for (name, _, value) in scope.iter_raw() {
            scope_bytes = scope_bytes
                .saturating_add(name.len())
                .saturating_add(std::mem::size_of::<Dynamic>());
            if scope_bytes > remaining {
                return Err(self.trip());
            }
            if measure_dynamic(value, 0, &mut scope_bytes, remaining, max_map_key_bytes).is_err() {
                return Err(self.trip());
            }
        }

        // Charge any unmetered frame growth (e.g. `Expr::InterpolatedString`, `sub_string`,
        // `extract`, or engine-internal literals) into `alloc_bytes` without double-counting
        // already-metered operator/method allocations.
        let prev_frame = self
            .frame_bytes
            .get(level)
            .map_or(0, |slot| slot.swap(scope_bytes, Ordering::Relaxed));
        self.last_level.store(level, Ordering::Relaxed);
        let cur_alloc = self.alloc_bytes.load(Ordering::Relaxed);
        let prev_alloc = self.last_alloc_snapshot.swap(cur_alloc, Ordering::Relaxed);
        let alloc_delta = cur_alloc.saturating_sub(prev_alloc);
        let scope_growth = scope_bytes.saturating_sub(prev_frame);
        if scope_growth > alloc_delta {
            self.charge_alloc(scope_growth - alloc_delta)?;
            self.last_alloc_snapshot
                .store(self.alloc_bytes.load(Ordering::Relaxed), Ordering::Relaxed);
        }

        let total = other_frames.saturating_add(scope_bytes);
        self.last_total.store(total, Ordering::Relaxed);
        if total > self.limit {
            return Err(self.trip());
        }
        Ok(())
    }
}

fn is_scalar_or_range_variant(value: &Dynamic) -> bool {
    value.is::<u64>()
        || value.is::<u32>()
        || value.is::<u16>()
        || value.is::<u8>()
        || value.is::<i32>()
        || value.is::<i16>()
        || value.is::<i8>()
        || value.is::<f32>()
        || value.is::<usize>()
        || value.is::<isize>()
        || value.is::<ExclusiveRange>()
        || value.is::<InclusiveRange>()
}

/// Measure full logical byte footprint of a `Dynamic` (strings, blobs, arrays, map keys + values,
/// curried `FnPtr`s). Fails closed if a `Shared` closure capture is write-locked or if an unknown
/// heap-owning opaque variant is encountered.
/// Measure immutable state parked outside a reducer's active scope, so a
/// caller can reserve its footprint against the same compound memory cap.
pub fn resident_dynamic_bytes(value: &Dynamic) -> Result<usize, Box<EvalAltResult>> {
    let mut bytes = 0;
    measure_dynamic(
        value,
        0,
        &mut bytes,
        MAX_EVAL_MEMORY_BYTES,
        MAX_SINGLE_STRING_BYTES,
    )
    .map_err(|_| MemoryGuard::new(MAX_EVAL_MEMORY_BYTES).trip())?;
    Ok(bytes)
}

fn measure_dynamic(
    value: &Dynamic,
    depth: usize,
    acc: &mut usize,
    limit: usize,
    max_map_key_bytes: usize,
) -> Result<(), ()> {
    if depth > MAX_MEASURE_DEPTH {
        return Err(());
    }
    if value.is_shared() {
        let Some(locked) = value.read_lock::<Dynamic>() else {
            // Write-locked shared closure capture cannot be inspected safely; fail closed.
            return Err(());
        };
        return measure_dynamic(&locked, depth + 1, acc, limit, max_map_key_bytes);
    }
    if let Some(text) = value.read_lock::<ImmutableString>() {
        *acc = acc.saturating_add(text.len().saturating_add(24));
        return if *acc <= limit { Ok(()) } else { Err(()) };
    }
    if let Some(blob) = value.read_lock::<Blob>() {
        *acc = acc.saturating_add(blob.len().saturating_add(24));
        return if *acc <= limit { Ok(()) } else { Err(()) };
    }
    if let Some(array) = value.read_lock::<Array>() {
        let header =
            24usize.saturating_add(array.len().saturating_mul(std::mem::size_of::<Dynamic>()));
        *acc = acc.saturating_add(header);
        if *acc > limit {
            return Err(());
        }
        for item in array.iter() {
            measure_dynamic(item, depth + 1, acc, limit, max_map_key_bytes)?;
        }
        return Ok(());
    }
    if let Some(map) = value.read_lock::<Map>() {
        let entry_overhead = std::mem::size_of::<Dynamic>().saturating_add(32);
        let header = 48usize.saturating_add(map.len().saturating_mul(entry_overhead));
        *acc = acc.saturating_add(header);
        if *acc > limit {
            return Err(());
        }
        let mut map_key_bytes = 0usize;
        for (key, item) in map.iter() {
            map_key_bytes = map_key_bytes.saturating_add(key.len());
            if map_key_bytes > max_map_key_bytes {
                return Err(());
            }
            *acc = acc.saturating_add(key.len().saturating_add(24));
            if *acc > limit {
                return Err(());
            }
            measure_dynamic(item, depth + 1, acc, limit, max_map_key_bytes)?;
        }
        return Ok(());
    }
    if let Some(fn_ptr) = value.read_lock::<FnPtr>() {
        *acc = acc.saturating_add(fn_ptr.fn_name().len().saturating_add(32));
        if *acc > limit {
            return Err(());
        }
        for curried in fn_ptr.curry() {
            measure_dynamic(curried, depth + 1, acc, limit, max_map_key_bytes)?;
        }
        return Ok(());
    }
    if value.is_variant() {
        // Known O(1) fixed-size scalar & range variants (no heap buffer).
        if is_scalar_or_range_variant(value) {
            *acc = acc.saturating_add(32);
            return if *acc <= limit { Ok(()) } else { Err(()) };
        }
        // Fail closed on any unrecognized opaque heap variant (e.g., an unshadowed stream).
        return Err(());
    }
    Ok(())
}

/// Measure non-refcounted bytes that would be physically deep-copied if `value` is cloned by value
/// (`Array` element slots, `Map` entry tables and `SmartString` keys, `Blob` buffers, curried args).
/// Excludes `ImmutableString` payloads because `ImmutableString` is `Rc`-shared on clone.
fn measure_deep_clone_bytes(
    value: &Dynamic,
    depth: usize,
    acc: &mut usize,
    limit: usize,
) -> Result<(), ()> {
    if depth > MAX_MEASURE_DEPTH {
        return Err(());
    }
    if value.is_shared() {
        let Some(locked) = value.read_lock::<Dynamic>() else {
            return Err(());
        };
        return measure_deep_clone_bytes(&locked, depth + 1, acc, limit);
    }
    if let Some(blob) = value.read_lock::<Blob>() {
        *acc = acc.saturating_add(blob.len().saturating_add(24));
        return if *acc <= limit { Ok(()) } else { Err(()) };
    }
    if let Some(array) = value.read_lock::<Array>() {
        let header =
            24usize.saturating_add(array.len().saturating_mul(std::mem::size_of::<Dynamic>()));
        *acc = acc.saturating_add(header);
        if *acc > limit {
            return Err(());
        }
        for item in array.iter() {
            measure_deep_clone_bytes(item, depth + 1, acc, limit)?;
        }
        return Ok(());
    }
    if let Some(map) = value.read_lock::<Map>() {
        let entry_overhead = std::mem::size_of::<Dynamic>().saturating_add(32);
        let header = 48usize.saturating_add(map.len().saturating_mul(entry_overhead));
        *acc = acc.saturating_add(header);
        if *acc > limit {
            return Err(());
        }
        for (key, item) in map.iter() {
            // `SmartString` keys > 23 bytes are heap-allocated and deep-cloned on `Map::clone`.
            if key.len() > 23 {
                *acc = acc.saturating_add(key.len());
                if *acc > limit {
                    return Err(());
                }
            }
            measure_deep_clone_bytes(item, depth + 1, acc, limit)?;
        }
        return Ok(());
    }
    if let Some(fn_ptr) = value.read_lock::<FnPtr>() {
        for curried in fn_ptr.curry() {
            measure_deep_clone_bytes(curried, depth + 1, acc, limit)?;
        }
        return Ok(());
    }
    Ok(())
}

fn string_too_large() -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorDataTooLarge(
        "Length of string".into(),
        Position::NONE,
    ))
}

fn array_too_large() -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorDataTooLarge(
        "Size of array/BLOB".into(),
        Position::NONE,
    ))
}

fn map_too_large() -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorDataTooLarge(
        "Size of object map".into(),
        Position::NONE,
    ))
}

struct BoundedStringWriter<'a> {
    out: String,
    max_bytes: usize,
    guard: &'a MemoryGuard,
}

impl<'a> BoundedStringWriter<'a> {
    fn new(max_bytes: usize, guard: &'a MemoryGuard) -> Self {
        Self {
            out: String::new(),
            max_bytes: max_bytes.min(guard.remaining_alloc()),
            guard,
        }
    }

    fn push_str(&mut self, text: &str) -> Result<(), Box<EvalAltResult>> {
        let next = self
            .out
            .len()
            .checked_add(text.len())
            .filter(|n| *n <= self.max_bytes)
            .ok_or_else(|| {
                self.guard.exceeded.store(true, Ordering::Relaxed);
                string_too_large()
            })?;
        if next > self.out.capacity() {
            self.out
                .try_reserve(text.len())
                .map_err(|_| self.guard.trip())?;
        }
        self.out.push_str(text);
        Ok(())
    }

    fn push_char(&mut self, ch: char) -> Result<(), Box<EvalAltResult>> {
        let mut buf = [0u8; 4];
        self.push_str(ch.encode_utf8(&mut buf))
    }

    fn push_escaped_debug_str(&mut self, text: &str) -> Result<(), Box<EvalAltResult>> {
        self.push_char('"')?;
        for ch in text.chars() {
            for esc in ch.escape_debug() {
                self.push_char(esc)?;
            }
        }
        self.push_char('"')
    }

    fn push_escaped_json_str(&mut self, text: &str) -> Result<(), Box<EvalAltResult>> {
        self.push_char('"')?;
        for ch in text.chars() {
            match ch {
                '"' => self.push_str("\\\"")?,
                '\\' => self.push_str("\\\\")?,
                '\x08' => self.push_str("\\b")?,
                '\x0c' => self.push_str("\\f")?,
                '\n' => self.push_str("\\n")?,
                '\r' => self.push_str("\\r")?,
                '\t' => self.push_str("\\t")?,
                c if (c as u32) < 0x20 => {
                    let mut hex = String::new();
                    let _ = write!(hex, "\\u{:04x}", c as u32);
                    self.push_str(&hex)?;
                }
                c => self.push_char(c)?,
            }
        }
        self.push_char('"')
    }

    fn finish(self) -> Result<String, Box<EvalAltResult>> {
        self.guard.charge_alloc(self.out.len())?;
        Ok(self.out)
    }
}

fn format_dynamic_bounded(
    value: &Dynamic,
    debug: bool,
    depth: usize,
    writer: &mut BoundedStringWriter<'_>,
) -> Result<(), Box<EvalAltResult>> {
    if depth > MAX_MEASURE_DEPTH {
        return Err(writer.guard.trip());
    }
    if value.is_shared() {
        let Some(locked) = value.read_lock::<Dynamic>() else {
            return Err(writer.guard.trip());
        };
        return format_dynamic_bounded(&locked, debug, depth + 1, writer);
    }
    if value.is_unit() {
        return if debug { writer.push_str("()") } else { Ok(()) };
    }
    if let Ok(b) = value.as_bool() {
        return writer.push_str(if b { "true" } else { "false" });
    }
    if let Ok(n) = value.as_int() {
        return writer.push_str(&n.to_string());
    }
    if let Ok(f) = value.as_float() {
        return writer.push_str(&f.to_string());
    }
    if let Ok(ch) = value.as_char() {
        return if debug {
            writer.push_char('\'')?;
            for esc in ch.escape_debug() {
                writer.push_char(esc)?;
            }
            writer.push_char('\'')
        } else {
            writer.push_char(ch)
        };
    }
    if let Some(s) = value.read_lock::<ImmutableString>() {
        return if debug {
            writer.push_escaped_debug_str(s.as_str())
        } else {
            writer.push_str(s.as_str())
        };
    }
    if let Some(blob) = value.read_lock::<Blob>() {
        writer.push_str("[")?;
        for (idx, byte) in blob.iter().enumerate() {
            if idx > 0 {
                writer.push_str(", ")?;
            }
            writer.push_str(&byte.to_string())?;
        }
        return writer.push_str("]");
    }
    if let Some(array) = value.read_lock::<Array>() {
        writer.push_str("[")?;
        for (idx, item) in array.iter().enumerate() {
            if idx > 0 {
                writer.push_str(", ")?;
            }
            format_dynamic_bounded(item, true, depth + 1, writer)?;
        }
        return writer.push_str("]");
    }
    if let Some(map) = value.read_lock::<Map>() {
        writer.push_str("#{")?;
        for (idx, (key, item)) in map.iter().enumerate() {
            if idx > 0 {
                writer.push_str(", ")?;
            }
            writer.push_escaped_debug_str(key.as_str())?;
            writer.push_str(": ")?;
            format_dynamic_bounded(item, true, depth + 1, writer)?;
        }
        return writer.push_str("}");
    }
    if let Some(fn_ptr) = value.read_lock::<FnPtr>() {
        writer.push_str("Fn(")?;
        writer.push_str(fn_ptr.fn_name())?;
        return writer.push_str(")");
    }
    if let Some(v) = value.read_lock::<u64>() {
        return writer.push_str(&v.to_string());
    }
    if let Some(v) = value.read_lock::<u32>() {
        return writer.push_str(&v.to_string());
    }
    if let Some(v) = value.read_lock::<i32>() {
        return writer.push_str(&v.to_string());
    }
    if let Some(v) = value.read_lock::<f32>() {
        return writer.push_str(&v.to_string());
    }
    writer.push_str(value.type_name())
}

fn format_json_bounded(
    value: &Dynamic,
    depth: usize,
    writer: &mut BoundedStringWriter<'_>,
) -> Result<(), Box<EvalAltResult>> {
    if depth > MAX_MEASURE_DEPTH {
        return Err(writer.guard.trip());
    }
    if value.is_shared() {
        let Some(locked) = value.read_lock::<Dynamic>() else {
            return Err(writer.guard.trip());
        };
        return format_json_bounded(&locked, depth + 1, writer);
    }
    if value.is_unit() {
        return writer.push_str("null");
    }
    if let Ok(b) = value.as_bool() {
        return writer.push_str(if b { "true" } else { "false" });
    }
    if let Ok(n) = value.as_int() {
        return writer.push_str(&n.to_string());
    }
    if let Ok(f) = value.as_float() {
        return if f.is_finite() {
            writer.push_str(&f.to_string())
        } else {
            writer.push_str("null")
        };
    }
    if let Ok(ch) = value.as_char() {
        let mut buf = [0u8; 4];
        return writer.push_escaped_json_str(ch.encode_utf8(&mut buf));
    }
    if let Some(s) = value.read_lock::<ImmutableString>() {
        return writer.push_escaped_json_str(s.as_str());
    }
    if let Some(array) = value.read_lock::<Array>() {
        writer.push_char('[')?;
        for (idx, item) in array.iter().enumerate() {
            if idx > 0 {
                writer.push_char(',')?;
            }
            format_json_bounded(item, depth + 1, writer)?;
        }
        return writer.push_char(']');
    }
    if let Some(map) = value.read_lock::<Map>() {
        writer.push_char('{')?;
        for (idx, (key, item)) in map.iter().enumerate() {
            if idx > 0 {
                writer.push_char(',')?;
            }
            writer.push_escaped_json_str(key.as_str())?;
            writer.push_char(':')?;
            format_json_bounded(item, depth + 1, writer)?;
        }
        return writer.push_char('}');
    }
    if let Some(v) = value.read_lock::<u64>() {
        return writer.push_str(&v.to_string());
    }
    writer.push_str("null")
}

fn bounded_replace(
    source: &str,
    find: &str,
    replacement: &str,
    max_string_bytes: usize,
    guard: &MemoryGuard,
) -> Result<String, Box<EvalAltResult>> {
    if source.is_empty() {
        return Ok(String::new());
    }
    let mut writer = BoundedStringWriter::new(max_string_bytes, guard);
    if find.is_empty() {
        writer.push_str(replacement)?;
        for ch in source.chars() {
            writer.push_char(ch)?;
            writer.push_str(replacement)?;
        }
    } else {
        let mut last = 0usize;
        for (start, matched) in source.match_indices(find) {
            writer.push_str(&source[last..start])?;
            writer.push_str(replacement)?;
            last = start + matched.len();
        }
        writer.push_str(&source[last..])?;
    }
    writer.finish()
}

fn bounded_case_convert(
    source: &str,
    upper: bool,
    max_string_bytes: usize,
    guard: &MemoryGuard,
) -> Result<String, Box<EvalAltResult>> {
    let mut writer = BoundedStringWriter::new(max_string_bytes, guard);
    for ch in source.chars() {
        if upper {
            for mapped in ch.to_uppercase() {
                writer.push_char(mapped)?;
            }
        } else {
            for mapped in ch.to_lowercase() {
                writer.push_char(mapped)?;
            }
        }
    }
    writer.finish()
}

fn bounded_chars_slice(
    string: &str,
    from: i64,
    len: i64,
    max_array_size: usize,
    guard: &MemoryGuard,
) -> Result<Array, Box<EvalAltResult>> {
    if len <= 0 {
        return Ok(Array::new());
    }
    let take_len = usize::try_from(len).unwrap_or(usize::MAX);
    let skip_len = if from >= 0 {
        usize::try_from(from).unwrap_or(usize::MAX)
    } else {
        let abs_from = usize::try_from(from.unsigned_abs()).unwrap_or(usize::MAX);
        string.chars().count().saturating_sub(abs_from)
    };
    let mut out = Array::new();
    for ch in string.chars().skip(skip_len).take(take_len) {
        if out.len() >= max_array_size {
            guard.exceeded.store(true, Ordering::Relaxed);
            return Err(array_too_large());
        }
        out.push(Dynamic::from_char(ch));
    }
    guard.charge_alloc(out.len().saturating_mul(std::mem::size_of::<Dynamic>()))?;
    Ok(out)
}

fn bounded_collect_split<'a>(
    iter: impl Iterator<Item = &'a str>,
    max_array_size: usize,
    max_string_bytes: usize,
    guard: &MemoryGuard,
) -> Result<Array, Box<EvalAltResult>> {
    let mut parts = Array::new();
    let mut total_str_bytes = 0usize;
    let remaining_alloc = guard.remaining_alloc();
    for item in iter {
        if parts.len() >= max_array_size {
            guard.exceeded.store(true, Ordering::Relaxed);
            return Err(array_too_large());
        }
        total_str_bytes = total_str_bytes
            .checked_add(item.len())
            .filter(|n| *n <= max_string_bytes && *n <= remaining_alloc)
            .ok_or_else(|| {
                guard.exceeded.store(true, Ordering::Relaxed);
                string_too_large()
            })?;
        parts.push(Dynamic::from(item.to_owned()));
    }
    guard.charge_alloc(
        total_str_bytes.saturating_add(parts.len().saturating_mul(std::mem::size_of::<Dynamic>())),
    )?;
    Ok(parts)
}

fn checked_string_concat(
    lhs: &str,
    rhs: &str,
    max_string_bytes: usize,
    guard: &MemoryGuard,
) -> Result<ImmutableString, Box<EvalAltResult>> {
    let final_len = lhs
        .len()
        .checked_add(rhs.len())
        .filter(|n| *n <= max_string_bytes)
        .ok_or_else(|| {
            guard.exceeded.store(true, Ordering::Relaxed);
            string_too_large()
        })?;
    guard.charge_alloc(final_len)?;
    let mut out = String::new();
    out.try_reserve(final_len).map_err(|_| guard.trip())?;
    out.push_str(lhs);
    out.push_str(rhs);
    Ok(out.into())
}

fn checked_string_append(
    target: &mut ImmutableString,
    suffix: &str,
    max_string_bytes: usize,
    guard: &MemoryGuard,
) -> Result<(), Box<EvalAltResult>> {
    if suffix.is_empty() {
        return Ok(());
    }
    let final_len = target
        .len()
        .checked_add(suffix.len())
        .filter(|n| *n <= max_string_bytes)
        .ok_or_else(|| {
            guard.exceeded.store(true, Ordering::Relaxed);
            string_too_large()
        })?;
    // Charge delta bytes added (prevents O(N^2) false positives on small streaming appends
    // while accurately charging O(N) total bytes for exponential doubling `s += s`).
    guard.charge_alloc(suffix.len())?;
    if target.is_empty() {
        *target = suffix.into();
        return Ok(());
    }
    let mut out = String::new();
    out.try_reserve(final_len).map_err(|_| guard.trip())?;
    out.push_str(target.as_str());
    out.push_str(suffix);
    *target = out.into();
    Ok(())
}

/// Install compound memory checks (`on_def_var`, `on_var`), cumulative allocation metering
/// (`set_fast_operators(false)` + operator/method overrides), `CharsStream` elimination,
/// and bounded interning on `engine`.
pub fn install(
    engine: &mut Engine,
    max_string_bytes: usize,
    max_array_size: usize,
    max_map_size: usize,
    guard: Arc<MemoryGuard>,
) {
    let max_string_bytes = max_string_bytes.min(MAX_SINGLE_STRING_BYTES);
    guard
        .max_map_key_bytes
        .store(max_string_bytes, Ordering::Relaxed);
    engine
        .set_fast_operators(false)
        .set_max_string_size(max_string_bytes)
        .set_max_array_size(max_array_size)
        .set_max_map_size(max_map_size)
        .set_max_strings_interned(MAX_STRINGS_INTERNED);

    install_chars_overrides(engine, max_array_size, &guard);
    install_string_op_overrides(engine, max_string_bytes, max_array_size, &guard);
    install_string_method_overrides(engine, max_string_bytes, max_array_size, &guard);
    install_format_overrides(engine, max_string_bytes, &guard);
    install_array_overrides(
        engine,
        max_string_bytes,
        max_array_size,
        max_map_size,
        &guard,
    );
    install_map_overrides(
        engine,
        max_string_bytes,
        max_array_size,
        max_map_size,
        &guard,
    );

    // Variable definition & access hooks enforce the 16 MiB compound scope + call-stack budget
    // and charge deep-cloned non-refcounted structures (e.g. Maps with large keys).
    let def_guard = guard.clone();
    #[allow(deprecated)]
    engine.on_def_var(move |is_runtime, _info, context| {
        if !is_runtime {
            return Ok(true);
        }
        def_guard.check_scope(context.scope(), context.call_level())?;
        Ok(true)
    });

    #[allow(deprecated)]
    engine.on_var(move |name, _index, context| {
        if guard.is_exceeded() {
            return Err(guard.trip());
        }
        // Charge large non-refcounted structures (like Maps with huge SmartString keys) on read
        // so passing them repeatedly by value (`sink(big_map, big_map, ...)`) cannot bypass 16 MiB.
        if let Some((_, _, value)) = context
            .scope()
            .iter_raw()
            .filter(|(var_name, _, _)| *var_name == name)
            .last()
        {
            let mut deep = 0usize;
            if measure_deep_clone_bytes(value, 0, &mut deep, guard.limit).is_err() {
                return Err(guard.trip());
            }
            if deep >= DEEP_CLONE_CHARGE_THRESHOLD {
                guard.charge_alloc(deep)?;
            }
        }
        let last = guard.last_total.load(Ordering::Relaxed);
        let level_changed =
            context.call_level().min(MAX_CALL_LEVELS) != guard.last_level.load(Ordering::Relaxed);
        let should_check = if level_changed || last >= LOW_WATER_BYTES {
            true
        } else {
            guard
                .var_ticks
                .fetch_add(1, Ordering::Relaxed)
                .is_multiple_of(LOW_WATER_VAR_STRIDE)
        };
        if should_check {
            guard.check_scope(context.scope(), context.call_level())?;
        }
        Ok(None)
    });
}

fn install_chars_overrides(engine: &mut Engine, max_array_size: usize, guard: &Arc<MemoryGuard>) {
    // Completely shadow Rhai's `BasicIteratorPackage` `CharsStream` overloads + property getter.
    let g = guard.clone();
    engine.register_fn(
        "chars",
        move |string: &str| -> Result<Array, Box<EvalAltResult>> {
            bounded_chars_slice(string, 0, i64::MAX, max_array_size, &g)
        },
    );
    let g = guard.clone();
    engine.register_get(
        "chars",
        move |string: &mut ImmutableString| -> Result<Array, Box<EvalAltResult>> {
            bounded_chars_slice(string.as_str(), 0, i64::MAX, max_array_size, &g)
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "chars",
        move |string: &str, start: i64| -> Result<Array, Box<EvalAltResult>> {
            bounded_chars_slice(string, start, i64::MAX, max_array_size, &g)
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "chars",
        move |string: &str, start: i64, len: i64| -> Result<Array, Box<EvalAltResult>> {
            bounded_chars_slice(string, start, len, max_array_size, &g)
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "chars",
        move |string: &str, range: ExclusiveRange| -> Result<Array, Box<EvalAltResult>> {
            let from = range.start.max(0);
            let to = range.end.max(from);
            bounded_chars_slice(string, from, to.saturating_sub(from), max_array_size, &g)
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "chars",
        move |string: &str, range: InclusiveRange| -> Result<Array, Box<EvalAltResult>> {
            let from = (*range.start()).max(0);
            let to = (*range.end()).max(from.saturating_sub(1)).min(i64::MAX - 1);
            let len = to.saturating_sub(from).saturating_add(1);
            bounded_chars_slice(string, from, len, max_array_size, &g)
        },
    );
}

fn install_string_op_overrides(
    engine: &mut Engine,
    max_string_bytes: usize,
    max_array_size: usize,
    guard: &Arc<MemoryGuard>,
) {
    let g = guard.clone();
    engine.register_fn(
        "+",
        move |lhs: &str, rhs: &str| -> Result<ImmutableString, Box<EvalAltResult>> {
            checked_string_concat(lhs, rhs, max_string_bytes, &g)
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "+",
        move |lhs: &str, rhs: char| -> Result<ImmutableString, Box<EvalAltResult>> {
            let mut buf = [0u8; 4];
            checked_string_concat(lhs, rhs.encode_utf8(&mut buf), max_string_bytes, &g)
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "+",
        move |lhs: char, rhs: &str| -> Result<ImmutableString, Box<EvalAltResult>> {
            let mut buf = [0u8; 4];
            checked_string_concat(lhs.encode_utf8(&mut buf), rhs, max_string_bytes, &g)
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "+",
        move |lhs: ImmutableString, rhs: Dynamic| -> Result<ImmutableString, Box<EvalAltResult>> {
            let mut writer = BoundedStringWriter::new(max_string_bytes, &g);
            writer.push_str(lhs.as_str())?;
            format_dynamic_bounded(&rhs, false, 0, &mut writer)?;
            Ok(writer.finish()?.into())
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "+",
        move |lhs: Dynamic, rhs: ImmutableString| -> Result<ImmutableString, Box<EvalAltResult>> {
            let mut writer = BoundedStringWriter::new(max_string_bytes, &g);
            format_dynamic_bounded(&lhs, false, 0, &mut writer)?;
            writer.push_str(rhs.as_str())?;
            Ok(writer.finish()?.into())
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "+",
        move |lhs: ImmutableString, rhs: Blob| -> Result<ImmutableString, Box<EvalAltResult>> {
            let suffix = String::from_utf8_lossy(&rhs);
            checked_string_concat(lhs.as_str(), &suffix, max_string_bytes, &g)
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "+",
        move |lhs: Blob, rhs: &str| -> Result<ImmutableString, Box<EvalAltResult>> {
            let prefix = String::from_utf8_lossy(&lhs);
            checked_string_concat(&prefix, rhs, max_string_bytes, &g)
        },
    );

    for op in ["+=", "append"] {
        let g = guard.clone();
        engine.register_fn(
            op,
            move |lhs: &mut ImmutableString,
                  rhs: ImmutableString|
                  -> Result<(), Box<EvalAltResult>> {
                checked_string_append(lhs, rhs.as_str(), max_string_bytes, &g)
            },
        );
        let g = guard.clone();
        engine.register_fn(
            op,
            move |lhs: &mut ImmutableString, rhs: char| -> Result<(), Box<EvalAltResult>> {
                let mut buf = [0u8; 4];
                checked_string_append(lhs, rhs.encode_utf8(&mut buf), max_string_bytes, &g)
            },
        );
        let g = guard.clone();
        engine.register_fn(
            op,
            move |lhs: &mut ImmutableString, rhs: Dynamic| -> Result<(), Box<EvalAltResult>> {
                let remaining = max_string_bytes.saturating_sub(lhs.len());
                let mut writer = BoundedStringWriter::new(remaining, &g);
                format_dynamic_bounded(&rhs, false, 0, &mut writer)?;
                let formatted = writer.out;
                checked_string_append(lhs, &formatted, max_string_bytes, &g)
            },
        );
        let g = guard.clone();
        engine.register_fn(
            op,
            move |lhs: &mut ImmutableString, rhs: Blob| -> Result<(), Box<EvalAltResult>> {
                let suffix = String::from_utf8_lossy(&rhs);
                checked_string_append(lhs, &suffix, max_string_bytes, &g)
            },
        );
    }

    let g = guard.clone();
    engine.register_fn(
        "to_blob",
        move |string: &str| -> Result<Blob, Box<EvalAltResult>> {
            if string.len() > max_array_size {
                g.exceeded.store(true, Ordering::Relaxed);
                return Err(array_too_large());
            }
            g.charge_alloc(string.len())?;
            Ok(string.as_bytes().to_vec())
        },
    );
}

fn install_string_method_overrides(
    engine: &mut Engine,
    max_string_bytes: usize,
    max_array_size: usize,
    guard: &Arc<MemoryGuard>,
) {
    // All 4 `replace` overloads (including `(char, char)`).
    let g = guard.clone();
    engine.register_fn(
        "replace",
        move |string: &mut ImmutableString,
              find: &str,
              sub: &str|
              -> Result<(), Box<EvalAltResult>> {
            if string.is_empty() {
                return Ok(());
            }
            *string = bounded_replace(string.as_str(), find, sub, max_string_bytes, &g)?.into();
            Ok(())
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "replace",
        move |string: &mut ImmutableString,
              find: char,
              sub: &str|
              -> Result<(), Box<EvalAltResult>> {
            if string.is_empty() {
                return Ok(());
            }
            let mut buf = [0u8; 4];
            let find_str = find.encode_utf8(&mut buf);
            *string = bounded_replace(string.as_str(), find_str, sub, max_string_bytes, &g)?.into();
            Ok(())
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "replace",
        move |string: &mut ImmutableString,
              find: &str,
              sub: char|
              -> Result<(), Box<EvalAltResult>> {
            if string.is_empty() {
                return Ok(());
            }
            let mut buf = [0u8; 4];
            let sub_str = sub.encode_utf8(&mut buf);
            *string = bounded_replace(string.as_str(), find, sub_str, max_string_bytes, &g)?.into();
            Ok(())
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "replace",
        move |string: &mut ImmutableString,
              find: char,
              sub: char|
              -> Result<(), Box<EvalAltResult>> {
            if string.is_empty() {
                return Ok(());
            }
            let mut fbuf = [0u8; 4];
            let mut sbuf = [0u8; 4];
            let replaced = bounded_replace(
                string.as_str(),
                find.encode_utf8(&mut fbuf),
                sub.encode_utf8(&mut sbuf),
                max_string_bytes,
                &g,
            )?;
            *string = replaced.into();
            Ok(())
        },
    );

    // Case conversion overrides (blocks Unicode 3x expansion like `'ΐ'` 2B -> 6B).
    let g = guard.clone();
    engine.register_fn(
        "to_upper",
        move |string: ImmutableString| -> Result<ImmutableString, Box<EvalAltResult>> {
            Ok(bounded_case_convert(string.as_str(), true, max_string_bytes, &g)?.into())
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "make_upper",
        move |string: &mut ImmutableString| -> Result<(), Box<EvalAltResult>> {
            *string = bounded_case_convert(string.as_str(), true, max_string_bytes, &g)?.into();
            Ok(())
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "to_lower",
        move |string: ImmutableString| -> Result<ImmutableString, Box<EvalAltResult>> {
            Ok(bounded_case_convert(string.as_str(), false, max_string_bytes, &g)?.into())
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "make_lower",
        move |string: &mut ImmutableString| -> Result<(), Box<EvalAltResult>> {
            *string = bounded_case_convert(string.as_str(), false, max_string_bytes, &g)?.into();
            Ok(())
        },
    );

    // Pre-checked UTF-8 byte-bounded string `pad` overrides.
    let g = guard.clone();
    engine.register_fn(
        "pad",
        move |string: &mut ImmutableString,
              len: i64,
              character: char|
              -> Result<(), Box<EvalAltResult>> {
            if len <= 0 {
                return Ok(());
            }
            let target = usize::try_from(len).map_err(|_| {
                g.exceeded.store(true, Ordering::Relaxed);
                string_too_large()
            })?;
            let orig_chars = string.chars().count();
            if target <= orig_chars {
                return Ok(());
            }
            let add_chars = target - orig_chars;
            let add_bytes = add_chars.checked_mul(character.len_utf8()).ok_or_else(|| {
                g.exceeded.store(true, Ordering::Relaxed);
                string_too_large()
            })?;
            let final_bytes = string
                .len()
                .checked_add(add_bytes)
                .filter(|n| *n <= max_string_bytes)
                .ok_or_else(|| {
                    g.exceeded.store(true, Ordering::Relaxed);
                    string_too_large()
                })?;
            g.charge_alloc(final_bytes)?;
            let mut out = String::new();
            out.try_reserve(final_bytes).map_err(|_| g.trip())?;
            out.push_str(string.as_str());
            for _ in 0..add_chars {
                out.push(character);
            }
            *string = out.into();
            Ok(())
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "pad",
        move |string: &mut ImmutableString,
              len: i64,
              padding: &str|
              -> Result<(), Box<EvalAltResult>> {
            if len <= 0 || padding.is_empty() {
                return Ok(());
            }
            let target = usize::try_from(len).map_err(|_| {
                g.exceeded.store(true, Ordering::Relaxed);
                string_too_large()
            })?;
            let mut chars_len = string.chars().count();
            if target <= chars_len {
                return Ok(());
            }
            let pad_chars = padding.chars().count();
            if pad_chars == 0 {
                return Ok(());
            }
            let mut writer = BoundedStringWriter::new(max_string_bytes, &g);
            writer.push_str(string.as_str())?;
            while chars_len < target {
                if chars_len + pad_chars <= target {
                    writer.push_str(padding)?;
                    chars_len += pad_chars;
                } else {
                    for ch in padding.chars().take(target - chars_len) {
                        writer.push_char(ch)?;
                        chars_len += 1;
                    }
                }
            }
            *string = writer.finish()?.into();
            Ok(())
        },
    );

    // Pre-checked string `to_chars` / `split` / `split_rev` overrides.
    let g = guard.clone();
    engine.register_fn(
        "to_chars",
        move |string: &str| -> Result<Array, Box<EvalAltResult>> {
            bounded_chars_slice(string, 0, i64::MAX, max_array_size, &g)
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "split",
        move |string: &mut ImmutableString| -> Result<Array, Box<EvalAltResult>> {
            if string.is_empty() {
                return Ok(vec![string.clone().into()]);
            }
            bounded_collect_split(
                string.split_whitespace(),
                max_array_size,
                max_string_bytes,
                &g,
            )
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "split",
        move |string: &mut ImmutableString, delimiter: &str| -> Result<Array, Box<EvalAltResult>> {
            if string.is_empty() || (!delimiter.is_empty() && !string.contains(delimiter)) {
                return Ok(vec![string.clone().into()]);
            }
            bounded_collect_split(
                string.split(delimiter),
                max_array_size,
                max_string_bytes,
                &g,
            )
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "split",
        move |string: &mut ImmutableString,
              delimiter: &str,
              segments: i64|
              -> Result<Array, Box<EvalAltResult>> {
            if segments <= 1
                || string.is_empty()
                || (!delimiter.is_empty() && !string.contains(delimiter))
            {
                return Ok(vec![string.clone().into()]);
            }
            let segments = usize::try_from(segments).unwrap_or(usize::MAX);
            bounded_collect_split(
                string.splitn(segments, delimiter),
                max_array_size,
                max_string_bytes,
                &g,
            )
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "split",
        move |string: &mut ImmutableString, delimiter: char| -> Result<Array, Box<EvalAltResult>> {
            if string.is_empty() || !string.contains(delimiter) {
                return Ok(vec![string.clone().into()]);
            }
            bounded_collect_split(
                string.split(delimiter),
                max_array_size,
                max_string_bytes,
                &g,
            )
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "split",
        move |string: &mut ImmutableString,
              delimiter: char,
              segments: i64|
              -> Result<Array, Box<EvalAltResult>> {
            if segments <= 1 || string.is_empty() || !string.contains(delimiter) {
                return Ok(vec![string.clone().into()]);
            }
            let segments = usize::try_from(segments).unwrap_or(usize::MAX);
            bounded_collect_split(
                string.splitn(segments, delimiter),
                max_array_size,
                max_string_bytes,
                &g,
            )
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "split_rev",
        move |string: &mut ImmutableString, delimiter: &str| -> Result<Array, Box<EvalAltResult>> {
            if string.is_empty() || (!delimiter.is_empty() && !string.contains(delimiter)) {
                return Ok(vec![string.clone().into()]);
            }
            bounded_collect_split(
                string.rsplit(delimiter),
                max_array_size,
                max_string_bytes,
                &g,
            )
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "split_rev",
        move |string: &mut ImmutableString,
              delimiter: &str,
              segments: i64|
              -> Result<Array, Box<EvalAltResult>> {
            if segments <= 1
                || string.is_empty()
                || (!delimiter.is_empty() && !string.contains(delimiter))
            {
                return Ok(vec![string.clone().into()]);
            }
            let segments = usize::try_from(segments).unwrap_or(usize::MAX);
            bounded_collect_split(
                string.rsplitn(segments, delimiter),
                max_array_size,
                max_string_bytes,
                &g,
            )
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "split_rev",
        move |string: &mut ImmutableString, delimiter: char| -> Result<Array, Box<EvalAltResult>> {
            if string.is_empty() || !string.contains(delimiter) {
                return Ok(vec![string.clone().into()]);
            }
            bounded_collect_split(
                string.rsplit(delimiter),
                max_array_size,
                max_string_bytes,
                &g,
            )
        },
    );
    let g = guard.clone();
    engine.register_fn(
        "split_rev",
        move |string: &mut ImmutableString,
              delimiter: char,
              segments: i64|
              -> Result<Array, Box<EvalAltResult>> {
            if segments <= 1 || string.is_empty() || !string.contains(delimiter) {
                return Ok(vec![string.clone().into()]);
            }
            let segments = usize::try_from(segments).unwrap_or(usize::MAX);
            bounded_collect_split(
                string.rsplitn(segments, delimiter),
                max_array_size,
                max_string_bytes,
                &g,
            )
        },
    );
}

fn install_format_overrides(
    engine: &mut Engine,
    max_string_bytes: usize,
    guard: &Arc<MemoryGuard>,
) {
    // Bounded formatting overrides prevent 6x control-char expansion (`'\x7f'` -> `"\u{7f}"`)
    // and unbounded `to_debug`/`to_string`/`to_json` on large Maps/Arrays/Strings.
    for name in ["debug", "to_debug"] {
        let g = guard.clone();
        engine.register_fn(
            name,
            move |string: &str| -> Result<ImmutableString, Box<EvalAltResult>> {
                let mut writer = BoundedStringWriter::new(max_string_bytes, &g);
                writer.push_escaped_debug_str(string)?;
                Ok(writer.finish()?.into())
            },
        );
        let g = guard.clone();
        engine.register_fn(
            name,
            move |array: &mut Array| -> Result<ImmutableString, Box<EvalAltResult>> {
                let mut writer = BoundedStringWriter::new(max_string_bytes, &g);
                writer.push_str("[")?;
                for (idx, item) in array.iter().enumerate() {
                    if idx > 0 {
                        writer.push_str(", ")?;
                    }
                    format_dynamic_bounded(item, true, 0, &mut writer)?;
                }
                writer.push_str("]")?;
                Ok(writer.finish()?.into())
            },
        );
        let g = guard.clone();
        engine.register_fn(
            name,
            move |map: &mut Map| -> Result<ImmutableString, Box<EvalAltResult>> {
                let mut writer = BoundedStringWriter::new(max_string_bytes, &g);
                writer.push_str("#{")?;
                for (idx, (key, item)) in map.iter().enumerate() {
                    if idx > 0 {
                        writer.push_str(", ")?;
                    }
                    writer.push_escaped_debug_str(key.as_str())?;
                    writer.push_str(": ")?;
                    format_dynamic_bounded(item, true, 0, &mut writer)?;
                }
                writer.push_str("}")?;
                Ok(writer.finish()?.into())
            },
        );
        let g = guard.clone();
        engine.register_fn(
            name,
            move |value: &mut Dynamic| -> Result<ImmutableString, Box<EvalAltResult>> {
                let mut writer = BoundedStringWriter::new(max_string_bytes, &g);
                format_dynamic_bounded(value, true, 0, &mut writer)?;
                Ok(writer.finish()?.into())
            },
        );
    }

    for name in ["print", "to_string"] {
        let g = guard.clone();
        engine.register_fn(
            name,
            move |array: &mut Array| -> Result<ImmutableString, Box<EvalAltResult>> {
                let mut writer = BoundedStringWriter::new(max_string_bytes, &g);
                writer.push_str("[")?;
                for (idx, item) in array.iter().enumerate() {
                    if idx > 0 {
                        writer.push_str(", ")?;
                    }
                    format_dynamic_bounded(item, true, 0, &mut writer)?;
                }
                writer.push_str("]")?;
                Ok(writer.finish()?.into())
            },
        );
        let g = guard.clone();
        engine.register_fn(
            name,
            move |map: &mut Map| -> Result<ImmutableString, Box<EvalAltResult>> {
                let mut writer = BoundedStringWriter::new(max_string_bytes, &g);
                writer.push_str("#{")?;
                for (idx, (key, item)) in map.iter().enumerate() {
                    if idx > 0 {
                        writer.push_str(", ")?;
                    }
                    writer.push_escaped_debug_str(key.as_str())?;
                    writer.push_str(": ")?;
                    format_dynamic_bounded(item, true, 0, &mut writer)?;
                }
                writer.push_str("}")?;
                Ok(writer.finish()?.into())
            },
        );
        let g = guard.clone();
        engine.register_fn(
            name,
            move |value: &mut Dynamic| -> Result<ImmutableString, Box<EvalAltResult>> {
                let mut writer = BoundedStringWriter::new(max_string_bytes, &g);
                format_dynamic_bounded(value, false, 0, &mut writer)?;
                Ok(writer.finish()?.into())
            },
        );
    }
}

fn install_array_overrides(
    engine: &mut Engine,
    max_string_bytes: usize,
    max_array_size: usize,
    max_map_size: usize,
    guard: &Arc<MemoryGuard>,
) {
    // Overflow-safe, compound-memory-bounded Array `pad` override.
    let g = guard.clone();
    engine.register_fn(
        "pad",
        move |array: &mut Array, len: i64, item: Dynamic| -> Result<(), Box<EvalAltResult>> {
            let Ok(target) = usize::try_from(len) else {
                return Ok(());
            };
            if target <= array.len() {
                return Ok(());
            }
            if target > max_array_size {
                g.exceeded.store(true, Ordering::Relaxed);
                return Err(array_too_large());
            }
            let add = target - array.len();
            let max_map_key_bytes = g.max_map_key_bytes.load(Ordering::Relaxed);
            let mut item_bytes = std::mem::size_of::<Dynamic>();
            if measure_dynamic(&item, 0, &mut item_bytes, g.limit, max_map_key_bytes).is_err() {
                return Err(g.trip());
            }
            let mut cur_bytes = 0usize;
            for elem in array.iter() {
                cur_bytes = cur_bytes.saturating_add(std::mem::size_of::<Dynamic>());
                if measure_dynamic(elem, 0, &mut cur_bytes, g.limit, max_map_key_bytes).is_err() {
                    return Err(g.trip());
                }
            }
            let add_bytes = item_bytes.checked_mul(add).ok_or_else(|| g.trip())?;
            let remaining = g.remaining_live_budget();
            if add_bytes > remaining || cur_bytes.checked_add(add_bytes).is_none_or(|n| n > g.limit)
            {
                return Err(g.trip());
            }
            let (cur_a, cur_m, cur_s) = count_container_elements(array, 0);
            let (item_a, item_m, item_s) = count_value_elements(&item, 0);
            if cur_a
                .checked_add(add)
                .and_then(|v| {
                    item_a
                        .checked_mul(add)
                        .and_then(|extra| v.checked_add(extra))
                })
                .is_none_or(|n| n > max_array_size)
            {
                g.exceeded.store(true, Ordering::Relaxed);
                return Err(array_too_large());
            }
            if item_m
                .checked_mul(add)
                .and_then(|extra| cur_m.checked_add(extra))
                .is_none_or(|n| n > max_map_size)
            {
                g.exceeded.store(true, Ordering::Relaxed);
                return Err(map_too_large());
            }
            if item_s
                .checked_mul(add)
                .and_then(|extra| cur_s.checked_add(extra))
                .is_none_or(|n| n > max_string_bytes)
            {
                g.exceeded.store(true, Ordering::Relaxed);
                return Err(string_too_large());
            }
            g.charge_alloc(add_bytes)?;
            array.try_reserve(add).map_err(|_| g.trip())?;
            array.resize(target, item);
            Ok(())
        },
    );

    let g = guard.clone();
    engine.register_fn(
        "push",
        move |array: &mut Array, item: Dynamic| -> Result<(), Box<EvalAltResult>> {
            if array.len() >= max_array_size {
                g.exceeded.store(true, Ordering::Relaxed);
                return Err(array_too_large());
            }
            let mut item_bytes = std::mem::size_of::<Dynamic>();
            if measure_dynamic(
                &item,
                0,
                &mut item_bytes,
                g.limit,
                g.max_map_key_bytes.load(Ordering::Relaxed),
            )
            .is_err()
            {
                return Err(g.trip());
            }
            g.charge_alloc(std::mem::size_of::<Dynamic>())?;
            array.push(item);
            Ok(())
        },
    );

    let g = guard.clone();
    engine.register_fn(
        "insert",
        move |array: &mut Array, index: i64, item: Dynamic| -> Result<(), Box<EvalAltResult>> {
            if array.len() >= max_array_size {
                g.exceeded.store(true, Ordering::Relaxed);
                return Err(array_too_large());
            }
            let mut item_bytes = std::mem::size_of::<Dynamic>();
            if measure_dynamic(
                &item,
                0,
                &mut item_bytes,
                g.limit,
                g.max_map_key_bytes.load(Ordering::Relaxed),
            )
            .is_err()
            {
                return Err(g.trip());
            }
            g.charge_alloc(std::mem::size_of::<Dynamic>())?;
            let pos = if index <= 0 {
                0
            } else {
                usize::try_from(index)
                    .unwrap_or(array.len())
                    .min(array.len())
            };
            array.insert(pos, item);
            Ok(())
        },
    );

    let g = guard.clone();
    engine.register_fn(
        "+",
        move |mut lhs: Array, rhs: Array| -> Result<Array, Box<EvalAltResult>> {
            let new_len = lhs
                .len()
                .checked_add(rhs.len())
                .filter(|n| *n <= max_array_size)
                .ok_or_else(|| {
                    g.exceeded.store(true, Ordering::Relaxed);
                    array_too_large()
                })?;
            let mut extra = new_len.saturating_mul(std::mem::size_of::<Dynamic>());
            for elem in &rhs {
                if measure_deep_clone_bytes(elem, 0, &mut extra, g.limit).is_err() {
                    return Err(g.trip());
                }
            }
            g.charge_alloc(extra)?;
            lhs.try_reserve(rhs.len()).map_err(|_| g.trip())?;
            lhs.extend(rhs);
            Ok(lhs)
        },
    );

    for op in ["+=", "append"] {
        let g = guard.clone();
        engine.register_fn(
            op,
            move |lhs: &mut Array, rhs: Array| -> Result<(), Box<EvalAltResult>> {
                if rhs.is_empty() {
                    return Ok(());
                }
                if lhs
                    .len()
                    .checked_add(rhs.len())
                    .is_none_or(|n| n > max_array_size)
                {
                    g.exceeded.store(true, Ordering::Relaxed);
                    return Err(array_too_large());
                }
                let mut extra = rhs.len().saturating_mul(std::mem::size_of::<Dynamic>());
                for elem in &rhs {
                    if measure_deep_clone_bytes(elem, 0, &mut extra, g.limit).is_err() {
                        return Err(g.trip());
                    }
                }
                g.charge_alloc(extra)?;
                lhs.try_reserve(rhs.len()).map_err(|_| g.trip())?;
                lhs.extend(rhs);
                Ok(())
            },
        );
    }
}

fn install_map_overrides(
    engine: &mut Engine,
    max_string_bytes: usize,
    max_array_size: usize,
    max_map_size: usize,
    guard: &Arc<MemoryGuard>,
) {
    let g = guard.clone();
    engine.register_fn(
        "to_json",
        move |map: &mut Map| -> Result<String, Box<EvalAltResult>> {
            let mut writer = BoundedStringWriter::new(max_string_bytes, &g);
            writer.push_char('{')?;
            for (idx, (key, item)) in map.iter().enumerate() {
                if idx > 0 {
                    writer.push_char(',')?;
                }
                writer.push_escaped_json_str(key.as_str())?;
                writer.push_char(':')?;
                format_json_bounded(item, 0, &mut writer)?;
            }
            writer.push_char('}')?;
            writer.finish()
        },
    );

    let g = guard.clone();
    engine.register_fn(
        "keys",
        move |map: &mut Map| -> Result<Array, Box<EvalAltResult>> {
            if map.len() > max_array_size {
                g.exceeded.store(true, Ordering::Relaxed);
                return Err(array_too_large());
            }
            let mut total_key_bytes = 0usize;
            for key in map.keys() {
                total_key_bytes = total_key_bytes
                    .checked_add(key.len())
                    .filter(|n| *n <= max_string_bytes)
                    .ok_or_else(|| {
                        g.exceeded.store(true, Ordering::Relaxed);
                        string_too_large()
                    })?;
            }
            let alloc = total_key_bytes
                .saturating_add(map.len().saturating_mul(std::mem::size_of::<Dynamic>()));
            if alloc > g.remaining_live_budget() {
                return Err(g.trip());
            }
            g.charge_alloc(alloc)?;
            let mut out = Array::new();
            out.try_reserve(map.len()).map_err(|_| g.trip())?;
            for key in map.keys() {
                out.push(Dynamic::from(key.as_str().to_owned()));
            }
            Ok(out)
        },
    );

    let g = guard.clone();
    engine.register_fn(
        "values",
        move |map: &mut Map| -> Result<Array, Box<EvalAltResult>> {
            if map.len() > max_array_size {
                g.exceeded.store(true, Ordering::Relaxed);
                return Err(array_too_large());
            }
            let mut alloc = map.len().saturating_mul(std::mem::size_of::<Dynamic>());
            for value in map.values() {
                if measure_deep_clone_bytes(value, 0, &mut alloc, g.limit).is_err() {
                    return Err(g.trip());
                }
            }
            if alloc > g.remaining_live_budget() {
                return Err(g.trip());
            }
            g.charge_alloc(alloc)?;
            let mut out = Array::new();
            out.try_reserve(map.len()).map_err(|_| g.trip())?;
            for value in map.values() {
                out.push(value.clone());
            }
            Ok(out)
        },
    );

    let g = guard.clone();
    engine.register_fn(
        "+",
        move |mut lhs: Map, rhs: Map| -> Result<Map, Box<EvalAltResult>> {
            let mut alloc = rhs
                .len()
                .saturating_mul(std::mem::size_of::<Dynamic>().saturating_add(32));
            for (k, v) in &rhs {
                alloc = alloc.saturating_add(k.len());
                if measure_deep_clone_bytes(v, 0, &mut alloc, g.limit).is_err() {
                    return Err(g.trip());
                }
            }
            g.charge_alloc(alloc)?;
            for (k, v) in rhs {
                lhs.insert(k, v);
                if lhs.len() > max_map_size {
                    g.exceeded.store(true, Ordering::Relaxed);
                    return Err(map_too_large());
                }
            }
            Ok(lhs)
        },
    );

    for op in ["+=", "mixin"] {
        let g = guard.clone();
        engine.register_fn(
            op,
            move |lhs: &mut Map, rhs: Map| -> Result<(), Box<EvalAltResult>> {
                let mut alloc = rhs
                    .len()
                    .saturating_mul(std::mem::size_of::<Dynamic>().saturating_add(32));
                for (k, v) in &rhs {
                    alloc = alloc.saturating_add(k.len());
                    if measure_deep_clone_bytes(v, 0, &mut alloc, g.limit).is_err() {
                        return Err(g.trip());
                    }
                }
                g.charge_alloc(alloc)?;
                for (k, v) in rhs {
                    lhs.insert(k, v);
                    if lhs.len() > max_map_size {
                        g.exceeded.store(true, Ordering::Relaxed);
                        return Err(map_too_large());
                    }
                }
                Ok(())
            },
        );
    }

    let g = guard.clone();
    engine.register_fn(
        "fill_with",
        move |lhs: &mut Map, rhs: Map| -> Result<(), Box<EvalAltResult>> {
            let mut alloc = 0usize;
            for (k, v) in &rhs {
                if !lhs.contains_key(k.as_str()) {
                    alloc = alloc
                        .saturating_add(k.len())
                        .saturating_add(std::mem::size_of::<Dynamic>().saturating_add(32));
                    if measure_deep_clone_bytes(v, 0, &mut alloc, g.limit).is_err() {
                        return Err(g.trip());
                    }
                }
            }
            g.charge_alloc(alloc)?;
            for (k, v) in rhs {
                if !lhs.contains_key(k.as_str()) {
                    lhs.insert(k, v);
                    if lhs.len() > max_map_size {
                        g.exceeded.store(true, Ordering::Relaxed);
                        return Err(map_too_large());
                    }
                }
            }
            Ok(())
        },
    );
}

fn count_container_elements(array: &Array, depth: usize) -> (usize, usize, usize) {
    if depth > MAX_MEASURE_DEPTH {
        return (usize::MAX, usize::MAX, usize::MAX);
    }
    let (mut a, mut m, mut s) = (0usize, 0usize, 0usize);
    for item in array {
        a = a.saturating_add(1);
        let (ia, im, is) = count_value_elements(item, depth + 1);
        a = a.saturating_add(ia);
        m = m.saturating_add(im);
        s = s.saturating_add(is);
    }
    (a, m, s)
}

fn count_value_elements(value: &Dynamic, depth: usize) -> (usize, usize, usize) {
    if depth > MAX_MEASURE_DEPTH {
        return (usize::MAX, usize::MAX, usize::MAX);
    }
    if value.is_shared() {
        let Some(locked) = value.read_lock::<Dynamic>() else {
            return (usize::MAX, usize::MAX, usize::MAX);
        };
        return count_value_elements(&locked, depth + 1);
    }
    if let Some(text) = value.read_lock::<ImmutableString>() {
        return (0, 0, text.len());
    }
    if let Some(blob) = value.read_lock::<Blob>() {
        return (blob.len(), 0, 0);
    }
    if let Some(array) = value.read_lock::<Array>() {
        return count_container_elements(&array, depth + 1);
    }
    if let Some(map) = value.read_lock::<Map>() {
        let (mut a, mut m, mut s) = (0usize, 0usize, 0usize);
        for (k, v) in map.iter() {
            m = m.saturating_add(1);
            s = s.saturating_add(k.len());
            let (va, vm, vs) = count_value_elements(v, depth + 1);
            a = a.saturating_add(va);
            m = m.saturating_add(vm);
            s = s.saturating_add(vs);
        }
        return (a, m, s);
    }
    if value.is_variant() && !is_scalar_or_range_variant(value) {
        return (usize::MAX, usize::MAX, usize::MAX);
    }
    (0, 0, 0)
}

/// Error returned by [`parse_bounded_json`] and [`parse_bounded_json_objects`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedJsonError {
    pub message: String,
    pub line: u64,
    pub column: u64,
    pub is_limit: bool,
}

const JSON_LIMIT_MARKER: &str = "JSON memory/node/depth limit exceeded";

struct JsonParseBudget<'a> {
    nodes: usize,
    max_nodes: usize,
    bytes: usize,
    max_bytes: usize,
    guard: Option<&'a MemoryGuard>,
    hit_limit: bool,
}

impl<'a> JsonParseBudget<'a> {
    fn new(max_bytes: usize, max_nodes: usize, guard: Option<&'a MemoryGuard>) -> Self {
        let capped_bytes = match guard {
            Some(g) => max_bytes.min(g.remaining_alloc()),
            None => max_bytes.min(MAX_EVAL_MEMORY_BYTES),
        };
        Self {
            nodes: 0,
            max_nodes: max_nodes.min(MAX_JSON_NODES),
            bytes: 0,
            max_bytes: capped_bytes,
            guard,
            hit_limit: false,
        }
    }

    fn charge_node<E: serde::de::Error>(&mut self, extra_bytes: usize) -> Result<(), E> {
        self.nodes = self.nodes.saturating_add(1);
        let cost = extra_bytes.saturating_add(std::mem::size_of::<Value>());
        self.bytes = self.bytes.saturating_add(cost);
        if self.nodes > self.max_nodes || self.bytes > self.max_bytes {
            self.hit_limit = true;
            if let Some(guard) = self.guard {
                let _ = guard.trip();
            }
            return Err(E::custom(JSON_LIMIT_MARKER));
        }
        if let Some(guard) = self.guard
            && guard.charge_alloc(cost).is_err()
        {
            self.hit_limit = true;
            return Err(E::custom(JSON_LIMIT_MARKER));
        }
        Ok(())
    }

    fn charge_bytes<E: serde::de::Error>(&mut self, extra_bytes: usize) -> Result<(), E> {
        self.bytes = self.bytes.saturating_add(extra_bytes);
        if self.bytes > self.max_bytes {
            self.hit_limit = true;
            if let Some(guard) = self.guard {
                let _ = guard.trip();
            }
            return Err(E::custom(JSON_LIMIT_MARKER));
        }
        if let Some(guard) = self.guard
            && guard.charge_alloc(extra_bytes).is_err()
        {
            self.hit_limit = true;
            return Err(E::custom(JSON_LIMIT_MARKER));
        }
        Ok(())
    }
}

struct BoundedKeySeed<'a, 'b> {
    budget: &'b mut JsonParseBudget<'a>,
}

impl<'de> DeserializeSeed<'de> for BoundedKeySeed<'_, '_> {
    type Value = String;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct KeyVisitor<'a, 'b>(&'b mut JsonParseBudget<'a>);
        impl<'de> Visitor<'de> for KeyVisitor<'_, '_> {
            type Value = String;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON object key")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                self.0.charge_bytes(v.len().saturating_add(24))?;
                Ok(v.to_owned())
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                self.0.charge_bytes(v.len().saturating_add(24))?;
                Ok(v)
            }
        }
        deserializer.deserialize_string(KeyVisitor(self.budget))
    }
}

struct BoundedJsonSeed<'a, 'b> {
    depth: usize,
    budget: &'b mut JsonParseBudget<'a>,
}

impl<'de> DeserializeSeed<'de> for BoundedJsonSeed<'_, '_> {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if self.depth > MAX_JSON_DEPTH {
            self.budget.hit_limit = true;
            if let Some(guard) = self.budget.guard {
                let _ = guard.trip();
            }
            return Err(serde::de::Error::custom(JSON_LIMIT_MARKER));
        }
        deserializer.deserialize_any(BoundedJsonVisitor {
            depth: self.depth,
            budget: self.budget,
        })
    }
}

struct BoundedJsonVisitor<'a, 'b> {
    depth: usize,
    budget: &'b mut JsonParseBudget<'a>,
}

impl<'de> Visitor<'de> for BoundedJsonVisitor<'_, '_> {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("any bounded JSON value")
    }

    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<Self::Value, E> {
        self.budget.charge_node(0)?;
        Ok(Value::Bool(v))
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
        self.budget.charge_node(0)?;
        Ok(Value::Number(Number::from(v)))
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
        self.budget.charge_node(0)?;
        Ok(Value::Number(Number::from(v)))
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
        self.budget.charge_node(0)?;
        Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite JSON float"))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        self.budget.charge_node(0)?;
        Ok(Value::Null)
    }

    fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        self.budget.charge_node(0)?;
        Ok(Value::Null)
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
        self.budget.charge_node(v.len())?;
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
        self.budget.charge_node(v.len())?;
        Ok(Value::String(v))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        self.budget.charge_node(24)?;
        let mut out = Vec::new();
        while let Some(elem) = seq.next_element_seed(BoundedJsonSeed {
            depth: self.depth + 1,
            budget: self.budget,
        })? {
            out.push(elem);
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        self.budget.charge_node(48)?;
        let mut out = serde_json::Map::new();
        while let Some(key) = map.next_key_seed(BoundedKeySeed {
            budget: self.budget,
        })? {
            let value = map.next_value_seed(BoundedJsonSeed {
                depth: self.depth + 1,
                budget: self.budget,
            })?;
            out.insert(key, value);
        }
        Ok(Value::Object(out))
    }
}

/// Streaming bounded JSON parser: enforces byte, node, and nesting-depth caps during
/// deserialization (preventing unbounded `serde_json::Value` DOM peaks such as `[0,0,...]`).
pub fn parse_bounded_json(
    text: &str,
    max_bytes: usize,
    max_nodes: usize,
    guard: Option<&MemoryGuard>,
) -> Result<Value, BoundedJsonError> {
    if text.len() > max_bytes {
        return Err(BoundedJsonError {
            message: "JSON byte limit exceeded".into(),
            line: 1,
            column: 1,
            is_limit: true,
        });
    }
    let mut budget = JsonParseBudget::new(max_bytes, max_nodes, guard);
    let mut de = serde_json::Deserializer::from_str(text);
    let value = BoundedJsonSeed {
        depth: 0,
        budget: &mut budget,
    }
    .deserialize(&mut de)
    .map_err(|err| BoundedJsonError {
        message: if budget.hit_limit {
            JSON_LIMIT_MARKER.into()
        } else {
            err.to_string()
        },
        line: err.line() as u64,
        column: err.column() as u64,
        is_limit: budget.hit_limit,
    })?;
    de.end().map_err(|err| BoundedJsonError {
        message: err.to_string(),
        line: err.line() as u64,
        column: err.column() as u64,
        is_limit: false,
    })?;
    Ok(value)
}

/// Parse up to `max_items` concatenated top-level JSON objects under a shared node/byte budget.
pub fn parse_bounded_json_objects(
    text: &str,
    max_bytes: usize,
    max_nodes: usize,
    max_items: usize,
    guard: Option<&MemoryGuard>,
) -> Vec<Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > max_bytes || !trimmed.starts_with('{') {
        return Vec::new();
    }
    let mut budget = JsonParseBudget::new(max_bytes, max_nodes, guard);
    let mut objects = Vec::new();
    let mut de = serde_json::Deserializer::from_str(trimmed);
    loop {
        if objects.len() >= max_items {
            return Vec::new();
        }
        let Ok(Value::Object(map)) = BoundedJsonSeed {
            depth: 0,
            budget: &mut budget,
        }
        .deserialize(&mut de) else {
            return Vec::new();
        };
        objects.push(Value::Object(map));
        if de.end().is_ok() {
            break;
        }
    }
    if objects.len() >= 2 {
        objects
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rhai::OptimizationLevel;

    fn guarded_engine() -> (Engine, Arc<MemoryGuard>) {
        let mut engine = Engine::new_raw();
        register_pure_core(&mut engine);
        engine
            .set_optimization_level(OptimizationLevel::None)
            .set_max_operations(5_000_000)
            .set_max_call_levels(MAX_CALL_LEVELS)
            .set_max_expr_depths(64, 32)
            .set_max_variables(256)
            .set_max_functions(128)
            .set_max_modules(0);
        let guard = MemoryGuard::new(MAX_EVAL_MEMORY_BYTES);
        install(
            &mut engine,
            MAX_SINGLE_STRING_BYTES,
            4096,
            4096,
            guard.clone(),
        );
        let progress_guard = guard.clone();
        engine.on_progress(move |_| {
            if progress_guard.is_exceeded() {
                Some(Dynamic::from("memory_limit"))
            } else {
                None
            }
        });
        (engine, guard)
    }

    fn assert_memory_blocked(label: &str, script: &str) {
        let (engine, guard) = guarded_engine();
        let err = engine.eval::<Dynamic>(script).unwrap_err();
        let is_mem = guard.is_exceeded()
            || matches!(
                *err,
                EvalAltResult::ErrorDataTooLarge(..) | EvalAltResult::ErrorTerminated(..)
            );
        assert!(is_mem, "{label}: expected memory limit, got: {err}");
    }

    #[test]
    fn chars_stream_bypass_pocs_are_shadowed_and_blocked() {
        // Legitimate bounded `.chars()` and `.chars` property still iterate cleanly.
        let (engine, _) = guarded_engine();
        let out: String = engine
            .eval(r#"let out = ""; for ch in "abc".chars() { out += ch; } out"#)
            .unwrap();
        assert_eq!(out, "abc");
        let prop: Array = engine.eval(r#""xy".chars"#).unwrap();
        assert_eq!(prop.len(), 2);
        let sliced: Array = engine.eval(r#""abcdef".chars(1..4)"#).unwrap();
        assert_eq!(sliced.len(), 3);

        // PoC 1: `a.pad(4096, s.chars())` on a 1 MiB string.
        assert_memory_blocked(
            "chars_stream_pad",
            r#"let s = "x"; for i in 0..20 { s += s; } let a = []; a.pad(4096, s.chars()); a"#,
        );
        // PoC 2: `for i in 0..4000 { a.push(s.chars()); }`.
        assert_memory_blocked(
            "chars_stream_push_loop",
            r#"let s = "x"; for i in 0..20 { s += s; } let a = []; for i in 0..4000 { a.push(s.chars()); } a"#,
        );
        // PoC 3: property getter `s.chars` on >4096-char string.
        assert_memory_blocked(
            "chars_property_getter",
            r#"let s = "x"; for i in 0..14 { s += s; } s.chars"#,
        );
    }

    #[test]
    fn chained_frames_arg_stack_and_write_locked_shared_cannot_bypass_16_mib() {
        // PoC 2(a): chained frames `let a = big(); f2()` never reading `a` via `on_var`.
        let mut frames = String::from(
            "fn big() { let s = \"x\"; for i in 0..21 { s += s; } s }\nfn f0() { 1 }\n",
        );
        for i in 1..=12 {
            frames.push_str(&format!("fn f{i}() {{ let a = big(); f{}() }}\n", i - 1));
        }
        frames.push_str("f12()");
        assert_memory_blocked("chained_unreferenced_frames", &frames);

        // PoC 2(b): argument-stack temporaries `sink(big(), big(), ...)` never entering Scope.
        assert_memory_blocked(
            "arg_stack_temporaries",
            r#"
            fn big() { let s = "x"; for i in 0..21 { s += s; } s }
            fn sink(a, b, c, d, e, f, g, h, i) { 1 }
            sink(big(), big(), big(), big(), big(), big(), big(), big(), big())
            "#,
        );

        // PoC 2(b2): large Map with huge SmartString keys passed repeatedly by value.
        assert_memory_blocked(
            "large_map_clone_args",
            r#"
            let k = "x"; for i in 0..16 { k += k; }
            let m = #{};
            for i in 0..120 { m[k + i] = 1; }
            fn sink(a, b, c, d) { 1 }
            sink(m, m, m, m)
            "#,
        );

        // PoC 2(c): write-locked Shared closure variable during `for_each` fails closed.
        assert_memory_blocked(
            "write_locked_shared_closure_capture",
            r#"
            let a = [1, 2, 3, 4, 5, 6, 7, 8];
            a.for_each(|x| {
                if false { let _unused = a; }
                let t = x;
                let u = t;
                let v = u;
                let w = v;
            });
            a
            "#,
        );
        // PoC 2(c2): in-place element mutation inside `for_each` hits cumulative 16 MiB cap.
        assert_memory_blocked(
            "write_locked_shared_inplace_alloc",
            r#"
            fn big() { let s = "x"; for i in 0..21 { s += s; } s }
            let a = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10];
            a.for_each(|| { this = big(); });
            a
            "#,
        );

        // Normal closure capturing an accumulator (NOT the receiver of `for_each`) still works!
        let (engine, _) = guarded_engine();
        let sum: i64 = engine
            .eval(
                r#"
                let total = 0;
                let items = [1, 2, 3, 4];
                items.for_each(|| { total += this; });
                total
                "#,
            )
            .unwrap();
        assert_eq!(sum, 10);
    }

    #[test]
    fn stdlib_amplifiers_replace_char_case_format_json_keys_and_pad_are_bounded() {
        // 6(a): `replace(char, char)` 4x UTF-8 expansion (`'a'` -> `'😀'`).
        assert_memory_blocked(
            "replace_char_char_4x",
            r#"let s = "a"; for i in 0..21 { s += s; } s.replace('a', '😀'); s"#,
        );

        // 6(b): `to_debug` on 4 MiB `'\x7f'` string (6x escape expansion -> 24 MiB).
        assert_memory_blocked(
            "string_to_debug_6x",
            "let s = \"\\x7f\"; for i in 0..20 { s += s; } s.to_debug()",
        );

        // 6(b): `map.to_json()` / `map.to_debug()` / `map.keys()` on large keys.
        assert_memory_blocked(
            "map_to_json_large_keys",
            "let k = \"\\x7f\"; for i in 0..15 { k += k; } let m = #{}; for i in 0..100 { m[k + i] = 1; } m.to_json()",
        );
        assert_memory_blocked(
            "map_keys_peak",
            "let k = \"x\"; for i in 0..16 { k += k; } let m = #{}; for i in 0..160 { m[k + i] = 1; } m.keys()",
        );

        // 6(c): `to_upper` / `make_upper` 3x Unicode expansion (`'ΐ'` 2B -> 6B).
        assert_memory_blocked(
            "to_upper_3x_expansion",
            r#"let s = "ΐ"; for i in 0..20 { s += s; } s.to_upper()"#,
        );
        assert_memory_blocked(
            "make_upper_3x_expansion",
            r#"let s = "ΐ"; for i in 0..20 { s += s; } s.make_upper(); s"#,
        );

        // 6(d): `array.pad` respects cumulative budget alongside existing variables.
        assert_memory_blocked(
            "array_pad_compound_budget",
            r#"
            let s = "x"; for i in 0..21 { s += s; }
            let t = s + "1";
            let u = s + "2";
            let v = s + "3";
            let a = [];
            a.pad(4096, s);
            a
            "#,
        );
    }

    #[test]
    fn bounded_json_parser_stops_before_unbounded_dom_allocation() {
        // 200,000-element `[0,0,...]` JSON array is only ~400 KiB of text but would allocate
        // 200,000 Value nodes (~4.8 MiB+); bounded parser stops at MAX_JSON_NODES = 65,536.
        let mut payload = String::with_capacity(450_000);
        payload.push('[');
        for i in 0..200_000 {
            if i > 0 {
                payload.push(',');
            }
            payload.push('0');
        }
        payload.push(']');
        let guard = MemoryGuard::new(MAX_EVAL_MEMORY_BYTES);
        let err = parse_bounded_json(&payload, 16 * 1024 * 1024, MAX_JSON_NODES, Some(&guard))
            .unwrap_err();
        assert!(err.is_limit, "{err:?}");
        assert!(guard.is_exceeded());

        // Deep nesting (> 64) stops mid-stream.
        let nested = format!("{}{}", "[".repeat(100), "]".repeat(100));
        let err = parse_bounded_json(&nested, 1024 * 1024, MAX_JSON_NODES, None).unwrap_err();
        assert!(err.is_limit, "{err:?}");

        // Valid JSON parses losslessly.
        let ok = parse_bounded_json(r#"{"a":[1,true,"hi",null]}"#, 1024, 1024, None).unwrap();
        assert_eq!(ok["a"][2], "hi");
    }

    #[test]
    fn interpolated_string_bypass_pocs_are_charged_and_blocked() {
        // Round-2 PoC 1(a): recursive arg-stack temporaries built with `${s}${s}`.
        assert_memory_blocked(
            "interpolated_string_arg_stack_recursion",
            r#"
            fn big() { let s = "x"; for i in 0..22 { s = `${s}${s}`; } s }
            fn sink(a, b, c, d, e, f, g, h, i) { 1 }
            fn r(n) {
                if n == 0 { 0 }
                else { sink(big(), big(), big(), big(), big(), big(), big(), big(), r(n - 1)) }
            }
            r(20)
            "#,
        );

        // Round-2 PoC 1(b): chained frames `let a = big(); f2()` using `${s}${s}`.
        let mut frames = String::from(
            "fn big() { let s = \"x\"; for i in 0..22 { s = `${s}${s}`; } s }\nfn f0() { 1 }\n",
        );
        for i in 1..=12 {
            frames.push_str(&format!("fn f{i}() {{ let a = big(); f{}() }}\n", i - 1));
        }
        frames.push_str("f12()");
        assert_memory_blocked("interpolated_string_chained_frames", &frames);
    }

    #[test]
    fn large_legitimate_array_index_loop_does_not_false_positive_and_map_keys_stay_bounded() {
        let mut engine = Engine::new_raw();
        register_pure_core(&mut engine);
        engine
            .set_optimization_level(OptimizationLevel::None)
            .set_max_operations(5_000_000)
            .set_max_call_levels(MAX_CALL_LEVELS)
            .set_max_expr_depths(64, 32)
            .set_max_variables(256)
            .set_max_functions(128)
            .set_max_modules(0);
        let guard = MemoryGuard::new(MAX_EVAL_MEMORY_BYTES);
        install(
            &mut engine,
            MAX_SINGLE_STRING_BYTES,
            16_384,
            4096,
            guard.clone(),
        );
        let progress_guard = guard.clone();
        engine.on_progress(move |_| {
            if progress_guard.is_exceeded() {
                Some(Dynamic::from("memory_limit"))
            } else {
                None
            }
        });

        let items: Array = (0..5000_i64).map(Dynamic::from_int).collect();
        let mut args = Map::new();
        args.insert("items".into(), Dynamic::from_array(items));
        let mut scope = rhai::Scope::new();
        scope.push_dynamic("args", Dynamic::from_map(args));

        let sum: i64 = engine
            .eval_with_scope(
                &mut scope,
                "let total = 0; for i in 0..500 { total += args.items[i]; } total",
            )
            .unwrap();
        assert_eq!(sum, (0..500_i64).sum::<i64>());

        // Single Map exceeding `max_string_bytes` (4 MiB) of keys is rejected cleanly.
        assert_memory_blocked(
            "single_map_key_cap",
            r#"
            let k = "x"; for i in 0..16 { k += k; }
            let m = #{};
            for i in 0..80 { m[k + i] = 1; }
            m
            "#,
        );
    }
}
