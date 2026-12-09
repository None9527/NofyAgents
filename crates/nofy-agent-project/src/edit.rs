pub(crate) mod removal;
use crate::*;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

pub type FactoryKinds = BTreeMap<String, String>;

pub(crate) fn body(v: &Value) -> &Value {
    v.get("$when").and_then(|v| v.get("value")).unwrap_or(v)
}
pub(crate) fn root(doc: &Value) -> &Value {
    doc.get("system").unwrap_or(doc)
}
pub(crate) fn root_mut(doc: &mut Value) -> Result<&mut Value> {
    if doc.get("system").is_some() {
        doc.get_mut("system")
            .ok_or_else(|| Error::new("local_input", "system definition missing"))
    } else {
        Ok(doc)
    }
}
pub(crate) fn module_at(system: &Value, i: usize) -> Result<&Value> {
    system
        .get("modules")
        .and_then(Value::as_array)
        .and_then(|modules| modules.get(i))
        .ok_or_else(|| Error::new("not_found", "module entry missing"))
}
pub(crate) fn module_at_mut(system: &mut Value, i: usize) -> Result<&mut Value> {
    system
        .get_mut("modules")
        .and_then(Value::as_array_mut)
        .and_then(|modules| modules.get_mut(i))
        .ok_or_else(|| Error::new("not_found", "module entry missing"))
}
fn name(module: &Value) -> Result<&str> {
    let r = body(module)
        .get("reference")
        .ok_or_else(|| Error::new("local_input", "module reference missing"))?;
    r.get("$module")
        .or_else(|| r.get("id"))
        .and_then(Value::as_str)
        .ok_or_else(|| Error::new("local_input", "module reference requires an ID"))
}
pub(crate) fn index(system: &Value, requested: &str) -> Result<usize> {
    let modules = system
        .get("modules")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::new("local_input", "modules must be an array"))?;
    let found: Vec<_> = modules
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            name(m).is_ok_and(|n| n == requested)
                || body(m)
                    .get("reference")
                    .and_then(Value::as_object)
                    .is_some_and(|r| {
                        r.get("id")
                            .and_then(Value::as_str)
                            .zip(r.get("version").and_then(Value::as_str))
                            .is_some_and(|(id, v)| format!("{id}@{v}") == requested)
                    })
        })
        .map(|(i, _)| i)
        .collect();
    match found.as_slice() {
        [i] => Ok(*i),
        [] => Err(Error::new(
            "not_found",
            format!("module not found: {requested}"),
        )),
        _ => Err(Error::new(
            "conflict",
            "module name is ambiguous; specify id@version",
        )),
    }
}
fn agent<'a>(system: &'a Value, id: &str) -> Result<&'a Value> {
    let program = system
        .get("programs")
        .and_then(|p| p.get(id))
        .ok_or_else(|| Error::new("not_found", format!("Agent not found: {id}")))?;
    if program.get("kind").and_then(Value::as_str) != Some("agent") {
        return Err(Error::new("local_input", "program is not an Agent"));
    }
    program
        .get("definition")
        .ok_or_else(|| Error::new("local_input", "Agent definition missing"))
}
pub(crate) fn agent_mut<'a>(system: &'a mut Value, id: &str) -> Result<&'a mut Map<String, Value>> {
    agent(system, id)?;
    system
        .get_mut("programs")
        .and_then(|programs| programs.get_mut(id))
        .and_then(|program| program.get_mut("definition"))
        .and_then(Value::as_object_mut)
        .ok_or_else(|| Error::new("local_input", "Agent definition must be an object"))
}
pub(crate) fn reference(system: &Value, requested: &Value) -> Result<Value> {
    if requested.is_object()
        && requested.get("id").and_then(Value::as_str).is_some()
        && requested.get("version").and_then(Value::as_str).is_some()
    {
        return Ok(requested.clone());
    }
    let id = requested
        .as_str()
        .ok_or_else(|| Error::new("local_input", "dependency must be a source ID or ModuleRef"))?;
    let i = match index(system, id) {
        Ok(i) => i,
        Err(e) if e.code == "not_found" => {
            return crate::repository::resolve_reference(system, id)?.ok_or(e);
        }
        Err(e) => return Err(e),
    };
    Ok(body(module_at(system, i)?)
        .get("reference")
        .cloned()
        .unwrap_or(Value::Null))
}
/// The Agent slot a module of `kind` is mounted on when the caller names none.
/// Kinds that are only ever wired to another module's port (a resource, a stage,
/// a hook handler, an event producer) have no slot: there is nothing to guess.
pub(crate) fn default_slot(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "model" => "model",
        "prompt" => "prompt",
        "session_policy" => "session",
        "recipe" => "recipe",
        "checkpointer" => "checkpointer",
        "tool_pack" | "tool_source" => "tools",
        "context_source" => "context",
        "context_policy" => "context_policies",
        "policy" => "policies",
        "governance" => "governance",
        "middleware" => "middleware",
        "binding" => "bindings",
        "hook" => "hooks",
        _ => return None,
    })
}
fn slot(slot: &str, kind: Option<&str>) -> Result<(&'static str, bool)> {
    let pair = match slot {
        "model" => ("model", false),
        "prompt" => ("prompt", false),
        "session" | "session_policy" => ("session_policy", false),
        "recipe" => ("recipe", false),
        "checkpointer" => ("checkpointer", false),
        "tools" => match kind {
            Some("tool_pack") => ("tool_packs", true),
            Some("tool_source") => ("tool_sources", true),
            None => ("tools", true),
            _ => {
                return Err(Error::new(
                    "local_input",
                    "tools accepts only tool_pack or tool_source",
                ));
            }
        },
        "tool_packs" => ("tool_packs", true),
        "tool_sources" => ("tool_sources", true),
        "context" | "context_sources" => ("context_sources", true),
        "context_policies" => ("context_policies", true),
        "policies" => ("policies", true),
        "governance" => ("governance", true),
        "middleware" => ("middleware", true),
        "bindings" => ("bindings", true),
        "hooks" => ("hooks", true),
        _ => {
            return Err(Error::new(
                "local_input",
                format!("unknown Agent slot: {slot}"),
            ));
        }
    };
    let expected = match pair.0 {
        "tool_packs" => "tool_pack",
        "tool_sources" => "tool_source",
        "context_sources" => "context_source",
        "context_policies" => "context_policy",
        "policies" => "policy",
        "bindings" => "binding",
        "hooks" => "hook",
        other => other,
    };
    if let Some(kind) = kind
        && pair.0 != "tools"
        && kind != expected
    {
        return Err(Error::new(
            "local_input",
            format!("slot {slot} expects {expected}, received {kind}"),
        ));
    }
    Ok(pair)
}
pub(crate) fn attach(
    system: &mut Value,
    agent_id: &str,
    slot_name: &str,
    r: Value,
    kind: Option<&str>,
    replace: bool,
) -> Result<()> {
    let (key, many) = slot(slot_name, kind)?;
    let d = agent_mut(system, agent_id)?;
    if many {
        let items = d
            .entry(key)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| Error::new("local_input", "Agent list slot must be an array"))?;
        if !items.contains(&r) {
            items.push(r);
        }
    } else {
        if d.get(key).is_some_and(|old| old != &r && !old.is_null()) && !replace {
            return Err(Error::new(
                "conflict",
                "single Agent slot is occupied; use replace_slot to replace it",
            ));
        }
        d.insert(key.into(), r);
    }
    if key == "session_policy" {
        d.insert("schema_version".into(), json!(2));
    }
    Ok(())
}
pub(crate) fn check_agent(system: &Value, id: &str) -> Result<()> {
    agent(system, id).map(|_| ())
}
pub(crate) fn uses(system: &Value, target: &Value, except: usize) -> Vec<String> {
    fn has(v: &Value, r: &Value) -> bool {
        if v == r {
            return true;
        }
        if let Some(m) = v.as_object() {
            if m.len() == 1 && m.contains_key("$literal") {
                return false;
            }
            m.values().any(|c| has(c, r))
        } else {
            v.as_array().is_some_and(|a| a.iter().any(|c| has(c, r)))
        }
    }
    let mut found = vec![];
    for k in ["required_policies", "required_governance"] {
        if system.get(k).is_some_and(|v| has(v, target)) {
            found.push(k.into());
        }
    }
    if let Some(p) = system.get("programs").and_then(Value::as_object) {
        for (id, v) in p {
            if v.get("kind").and_then(Value::as_str) == Some("agent")
                && let Some(d) = v.get("definition").and_then(Value::as_object)
            {
                for (slot, v) in d {
                    if slot != "settings" && has(v, target) {
                        found.push(format!("Agent {id}.{slot}"));
                    }
                }
            }
        }
    }
    if let Some(m) = system.get("modules").and_then(Value::as_array) {
        for (i, v) in m.iter().enumerate() {
            let b = body(v);
            if i != except
                && (b.get("dependencies").is_some_and(|d| has(d, target))
                    || target
                        .get("$module")
                        .and_then(Value::as_str)
                        .is_some_and(|id| {
                            b.get("config")
                                .is_some_and(|c| crate::render::module_dependencies(c).contains(id))
                        }))
            {
                found.push(format!("module {}", name(v).unwrap_or("?")));
            }
        }
    }
    if let Some(imports) = system.get("module_imports").and_then(Value::as_object) {
        for (alias, entry) in imports {
            if entry.get("bindings").is_some_and(|b| has(b, target)) {
                found.push(format!("module import {alias}"));
            }
        }
    }
    found
}

/// Import an exact, already exported module closure. No arbitrary config JSON is
/// interpreted as a dependency and a conflicting definition is never replaced.
pub fn import_modules(source: &mut Source, modules: &[Value]) -> Result<()> {
    let mut doc = source.json(&source.declaration)?;
    let system = root_mut(&mut doc)?;
    let existing = system["modules"]
        .as_array_mut()
        .ok_or_else(|| Error::new("local_input", "modules must be an array"))?;
    for module in modules {
        let mut normalized = module.clone();
        let obj = normalized
            .as_object_mut()
            .ok_or_else(|| Error::new("local_input", "imported module must be an object"))?;
        let raw_config = module.get("config").cloned().unwrap_or(Value::Null);
        obj.insert("config".into(), json!({"$literal": raw_config}));
        let module = &normalized;
        let id = name(module)?;
        if let Some(old) = existing.iter().find(|m| name(m).is_ok_and(|n| n == id)) {
            if body(old) != module {
                return Err(Error::new(
                    "conflict",
                    format!("import conflicts with module {id}"),
                ));
            }
        } else {
            existing.push(module.clone());
        }
    }
    source.put_json(&source.declaration.clone(), &doc)?;
    source.refresh_manifest()
}

pub fn agent_names(source: &Source) -> Result<Vec<String>> {
    let doc = source.json(&source.declaration)?;
    Ok(root(&doc)["programs"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, p)| p["kind"] == "agent")
        .map(|(id, _)| id.clone())
        .collect())
}
