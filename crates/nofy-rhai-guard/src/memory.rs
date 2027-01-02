use crate::bounded_json::{
    BoundedJsonError, MAX_EVAL_MEMORY_BYTES, MAX_MODEL_PROTOCOL_EVAL_MEMORY_BYTES,
    MAX_SINGLE_STRING_BYTES,
};
use crate::{ExclusiveRange, InclusiveRange, MAX_CALL_LEVELS};
use rhai::{Array, Blob, Dynamic, EvalAltResult, FnPtr, ImmutableString, Map, Position};
use serde_json::Value;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

pub(crate) const MAX_MEASURE_DEPTH: usize = 128;
pub(crate) const LOW_WATER_BYTES: usize = 512 * 1024;
pub(crate) const LOW_WATER_VAR_STRIDE: usize = 4;
pub(crate) const DEEP_CLONE_CHARGE_THRESHOLD: usize = 512 * 1024;
const MEMORY_LIMIT_LABEL: &str = "Evaluation memory limit (16 MiB)";

/// Compound live-scope + cumulative-allocation memory guard for one Rhai evaluation step.
pub struct MemoryGuard {
    pub(crate) limit: usize,
    pub(crate) max_map_key_bytes: AtomicUsize,
    alloc_bytes: AtomicUsize,
    last_alloc_snapshot: AtomicUsize,
    frame_bytes: [AtomicUsize; MAX_CALL_LEVELS + 1],
    high_level: AtomicUsize,
    pub(crate) last_level: AtomicUsize,
    pub(crate) last_total: AtomicUsize,
    pub(crate) var_ticks: AtomicUsize,
    pub(crate) exceeded: AtomicBool,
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
    pub(crate) fn remaining_live_budget(&self) -> usize {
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

    pub(crate) fn check_scope(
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

pub(crate) fn is_scalar_or_range_variant(value: &Dynamic) -> bool {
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

pub(crate) fn measure_dynamic(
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
pub(crate) fn measure_deep_clone_bytes(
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

pub(crate) fn count_container_elements(array: &Array, depth: usize) -> (usize, usize, usize) {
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

pub(crate) fn count_value_elements(value: &Dynamic, depth: usize) -> (usize, usize, usize) {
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

// Keep the original Rhai API for existing SDK consumers.
impl crate::bounded_json::AllocationGuard for MemoryGuard {
    fn remaining_bytes(&self) -> usize {
        self.remaining_alloc()
    }
    fn charge_bytes(&self, bytes: usize) -> bool {
        self.charge_alloc(bytes).is_ok()
    }
    fn mark_exceeded(&self) {
        let _ = self.trip();
    }
}

pub fn parse_bounded_json(
    text: &str,
    max_bytes: usize,
    max_nodes: usize,
    guard: Option<&MemoryGuard>,
) -> Result<Value, BoundedJsonError> {
    crate::bounded_json::parse_bounded_json(
        text,
        max_bytes,
        max_nodes,
        guard.map(|g| g as &dyn crate::bounded_json::AllocationGuard),
    )
}
pub fn parse_bounded_json_objects(
    text: &str,
    max_bytes: usize,
    max_nodes: usize,
    max_items: usize,
    guard: Option<&MemoryGuard>,
) -> Vec<Value> {
    crate::bounded_json::parse_bounded_json_objects(
        text,
        max_bytes,
        max_nodes,
        max_items,
        guard.map(|g| g as &dyn crate::bounded_json::AllocationGuard),
    )
}
