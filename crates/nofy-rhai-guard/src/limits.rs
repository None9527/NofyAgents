use crate::bounded_json::MAX_SINGLE_STRING_BYTES;
use crate::container_overrides::{install_array_overrides, install_map_overrides};
use crate::memory::{
    DEEP_CLONE_CHARGE_THRESHOLD, LOW_WATER_BYTES, LOW_WATER_VAR_STRIDE, MAX_MEASURE_DEPTH,
    MemoryGuard, measure_deep_clone_bytes,
};
use crate::string_overrides::{
    install_chars_overrides, install_string_method_overrides, install_string_op_overrides,
};
use crate::{MAX_CALL_LEVELS, MAX_STRINGS_INTERNED};
use rhai::{Array, Blob, Dynamic, Engine, EvalAltResult, FnPtr, ImmutableString, Map, Position};
use std::fmt::Write as _;
use std::sync::{Arc, atomic::Ordering};

pub(crate) fn string_too_large() -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorDataTooLarge(
        "Length of string".into(),
        Position::NONE,
    ))
}

pub(crate) fn array_too_large() -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorDataTooLarge(
        "Size of array/BLOB".into(),
        Position::NONE,
    ))
}

pub(crate) fn map_too_large() -> Box<EvalAltResult> {
    Box::new(EvalAltResult::ErrorDataTooLarge(
        "Size of object map".into(),
        Position::NONE,
    ))
}

pub(crate) struct BoundedStringWriter<'a> {
    pub(crate) out: String,
    max_bytes: usize,
    guard: &'a MemoryGuard,
}

impl<'a> BoundedStringWriter<'a> {
    pub(crate) fn new(max_bytes: usize, guard: &'a MemoryGuard) -> Self {
        Self {
            out: String::new(),
            max_bytes: max_bytes.min(guard.remaining_alloc()),
            guard,
        }
    }

    pub(crate) fn push_str(&mut self, text: &str) -> Result<(), Box<EvalAltResult>> {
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

    pub(crate) fn push_char(&mut self, ch: char) -> Result<(), Box<EvalAltResult>> {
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

    pub(crate) fn push_escaped_json_str(&mut self, text: &str) -> Result<(), Box<EvalAltResult>> {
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

    pub(crate) fn finish(self) -> Result<String, Box<EvalAltResult>> {
        self.guard.charge_alloc(self.out.len())?;
        Ok(self.out)
    }
}

pub(crate) fn format_dynamic_bounded(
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

pub(crate) fn format_json_bounded(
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

pub(crate) fn bounded_replace(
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

pub(crate) fn bounded_case_convert(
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

pub(crate) fn bounded_chars_slice(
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

pub(crate) fn bounded_collect_split<'a>(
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

pub(crate) fn checked_string_concat(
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

pub(crate) fn checked_string_append(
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
