use crate::limits::{
    BoundedStringWriter, array_too_large, bounded_case_convert, bounded_chars_slice,
    bounded_collect_split, bounded_replace, checked_string_append, checked_string_concat,
    format_dynamic_bounded, string_too_large,
};
use crate::memory::MemoryGuard;
use crate::{ExclusiveRange, InclusiveRange};
use rhai::{Array, Blob, Dynamic, Engine, EvalAltResult, ImmutableString};
use std::sync::{Arc, atomic::Ordering};

pub(crate) fn install_chars_overrides(
    engine: &mut Engine,
    max_array_size: usize,
    guard: &Arc<MemoryGuard>,
) {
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

pub(crate) fn install_string_op_overrides(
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

pub(crate) fn install_string_method_overrides(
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
