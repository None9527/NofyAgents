use crate::limits::{
    BoundedStringWriter, array_too_large, format_json_bounded, map_too_large, string_too_large,
};
use crate::memory::{
    MemoryGuard, count_container_elements, count_value_elements, measure_deep_clone_bytes,
    measure_dynamic,
};
use rhai::{Array, Dynamic, Engine, EvalAltResult, Map};
use std::sync::{Arc, atomic::Ordering};

pub(crate) fn install_array_overrides(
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

pub(crate) fn install_map_overrides(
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
