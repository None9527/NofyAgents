//! Single-track `project.patch` implementation for the 7 orthogonal [`PatchOp`] variants.
use crate::{
    Encoding, Error, FactoryKinds, File, Result, Source,
    edit::{
        agent_mut, attach, body, check_agent, default_slot, index, module_at, module_at_mut,
        reference, root_mut, uses,
    },
    inspect,
    repository::{PackageView, unuse_package, use_package},
    safe_id, safe_path,
};
use nofy_protocol::{FileEncodingDto, PatchOp, ProgramKindDto};
use serde_json::{Map, Value, json};

fn merge_settings(base: &mut Value, patch: &Value) {
    if let (Some(a), Some(b)) = (base.as_object_mut(), patch.as_object()) {
        for (key, value) in b {
            merge_settings(a.entry(key.clone()).or_insert(Value::Null), value);
        }
    } else {
        *base = patch.clone();
    }
}

fn resolve_module_ref(system: &Value, value: &Value) -> Result<Value> {
    if value.is_object()
        && value.get("$module").and_then(Value::as_str).is_some()
        && value.as_object().is_some_and(|m| m.len() == 1)
    {
        return Ok(value.clone());
    }
    if value.is_object()
        && value.get("id").and_then(Value::as_str).is_some()
        && value.get("version").and_then(Value::as_str).is_some()
    {
        return Ok(value.clone());
    }
    reference(system, value)
}

fn resolve_ref_list(system: &Value, list: &[nofy_protocol::JsonAny]) -> Result<Vec<Value>> {
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        out.push(resolve_module_ref(system, &item.0)?);
    }
    Ok(out)
}

fn detach_every_slot(system: &mut Value, agent_id: &str, r: &Value) -> Result<()> {
    let def = agent_mut(system, agent_id)?;
    let keys: Vec<String> = def.keys().cloned().collect();
    for key in keys {
        if matches!(key.as_str(), "name" | "schema_version" | "settings") {
            continue;
        }
        if let Some(slot_val) = def.get_mut(&key) {
            if let Some(items) = slot_val.as_array_mut() {
                items.retain(|item| item != r);
            } else if slot_val == r {
                def.remove(&key);
            }
        }
    }
    Ok(())
}

fn apply_configure_settings(
    candidate: &mut Source,
    settings_patch: Option<&nofy_protocol::JsonObject>,
    set_map: Option<&std::collections::BTreeMap<String, nofy_protocol::JsonAny>>,
) -> Result<()> {
    let project = if candidate.files.contains_key("project.json") {
        candidate.json("project.json")?
    } else {
        json!({})
    };
    let path = project
        .get("settings")
        .and_then(Value::as_str)
        .unwrap_or("settings.json")
        .to_owned();
    safe_path(&path)?;
    let mut settings: Value = if let Some(overrides) = candidate.settings_json.take() {
        serde_json::from_str(&overrides)?
    } else if candidate.files.contains_key(&path) {
        candidate.json(&path)?
    } else {
        json!({})
    };
    if !settings.is_object() {
        return Err(Error::new("local_input", "settings must be an object"));
    }
    if let Some(obj) = settings_patch {
        merge_settings(&mut settings, &Value::Object(obj.0.clone()));
    }
    if let Some(sets) = set_map {
        for (pointer, value) in sets {
            crate::pointer_set(&mut settings, pointer, value.0.clone())?;
        }
    }
    if !settings.is_object() {
        return Err(Error::new(
            "local_input",
            "settings root must remain an object",
        ));
    }
    candidate.put_json(&path, &settings)
}

fn single_agent_name(system: &Value) -> Option<String> {
    let programs = system.get("programs").and_then(Value::as_object)?;
    let mut names = programs
        .iter()
        .filter(|(_, p)| p.get("kind").and_then(Value::as_str) == Some("agent"))
        .map(|(k, _)| k.clone());
    let first = names.next()?;
    if names.next().is_none() {
        Some(first)
    } else {
        None
    }
}

/// Apply an ordered batch of [`PatchOp`] mutations atomically on a private copy.
pub fn patch<F>(
    source: &mut Source,
    ops: &[PatchOp],
    kinds: &FactoryKinds,
    mut resolve_package: F,
) -> Result<Value>
where
    F: FnMut(&str, &str, &str) -> Result<PackageView>,
{
    if ops.is_empty() {
        return Err(Error::new(
            "local_input",
            "project.patch requires at least one operation",
        ));
    }
    let mut candidate = source.clone();
    let declaration = candidate.declaration.clone();

    for op in ops {
        match op {
            PatchOp::Configure {
                agent,
                system_name,
                settings,
                set,
                required_policies,
                required_governance,
            } => {
                let mut doc = candidate.json(&declaration)?;
                let mut doc_dirty = false;
                {
                    let system = root_mut(&mut doc)?;
                    if let Some(agent_id) = agent {
                        check_agent(system, agent_id)?;
                    }
                    if let Some(name) = system_name {
                        let obj = system
                            .as_object_mut()
                            .ok_or_else(|| Error::new("local_input", "system must be an object"))?;
                        obj.insert("name".into(), json!(name));
                        doc_dirty = true;
                    }
                    if let Some(policies) = required_policies {
                        let resolved = resolve_ref_list(system, policies)?;
                        let obj = system
                            .as_object_mut()
                            .ok_or_else(|| Error::new("local_input", "system must be an object"))?;
                        obj.insert("required_policies".into(), Value::Array(resolved));
                        doc_dirty = true;
                    }
                    if let Some(gov) = required_governance {
                        let resolved = resolve_ref_list(system, gov)?;
                        let obj = system
                            .as_object_mut()
                            .ok_or_else(|| Error::new("local_input", "system must be an object"))?;
                        obj.insert("required_governance".into(), Value::Array(resolved));
                        doc_dirty = true;
                    }
                }
                if doc_dirty {
                    candidate.put_json(&declaration, &doc)?;
                }
                if settings.is_some() || set.is_some() {
                    apply_configure_settings(&mut candidate, settings.as_ref(), set.as_ref())?;
                }
            }
            PatchOp::UpsertModule {
                module_id,
                factory,
                config,
                dependencies,
                agent,
                slot,
                replace_slot,
                when,
            } => {
                safe_id(module_id)?;
                if factory.trim().is_empty() {
                    return Err(Error::new(
                        "local_input",
                        "module factory must not be empty",
                    ));
                }
                let mut doc = candidate.json(&declaration)?;
                {
                    let system = root_mut(&mut doc)?;
                    let mut deps = Map::new();
                    if let Some(raw_deps) = dependencies {
                        for (k, v) in raw_deps {
                            deps.insert(k.clone(), resolve_module_ref(system, &v.0)?);
                        }
                    }
                    let config_value = match config {
                        Some(obj) => {
                            let val = Value::Object(obj.0.clone());
                            if obj.0.len() == 1
                                && obj.0.keys().next().is_some_and(|k| k.starts_with('$'))
                            {
                                val
                            } else {
                                json!({"$literal": val})
                            }
                        }
                        None => json!({"$literal": {}}),
                    };
                    let mut entry = json!({
                        "reference": {"$module": module_id},
                        "factory": factory,
                        "config": config_value,
                    });
                    if !deps.is_empty()
                        && let Some(obj) = entry.as_object_mut()
                    {
                        obj.insert("dependencies".into(), Value::Object(deps));
                    }
                    let wrapped = match when {
                        Some(param) => json!({"$when": {"parameter": param, "value": entry}}),
                        None => entry,
                    };
                    if let Ok(existing_idx) = index(system, module_id) {
                        *module_at_mut(system, existing_idx)? = wrapped;
                    } else {
                        let modules = system
                            .as_object_mut()
                            .ok_or_else(|| Error::new("local_input", "system must be an object"))?
                            .entry("modules")
                            .or_insert_with(|| json!([]))
                            .as_array_mut()
                            .ok_or_else(|| Error::new("local_input", "modules must be an array"))?;
                        modules.push(wrapped);
                    }
                    let target_agent = match agent {
                        Some(a) => Some(a.clone()),
                        None if slot.is_some() => single_agent_name(system),
                        None => None,
                    };
                    if let Some(agent_id) = target_agent {
                        let kind = kinds.get(factory).map(String::as_str);
                        let resolved_slot = match slot.as_deref() {
                            Some(s) => Some(s),
                            None => kind.and_then(default_slot),
                        };
                        if let Some(slot_name) = resolved_slot {
                            attach(
                                system,
                                &agent_id,
                                slot_name,
                                json!({"$module": module_id}),
                                kind,
                                replace_slot.unwrap_or(false),
                            )?;
                        } else {
                            check_agent(system, &agent_id)?;
                        }
                    }
                }
                candidate.put_json(&declaration, &doc)?;
            }
            PatchOp::RemoveModule {
                module_id,
                agent,
                detach_only,
            } => {
                let mut doc = candidate.json(&declaration)?;
                {
                    let system = root_mut(&mut doc)?;
                    let r = reference(system, &json!(module_id))?;
                    if let Some(agent_id) = agent {
                        detach_every_slot(system, agent_id, &r)?;
                    }
                    if !detach_only.unwrap_or(false) {
                        let i = index(system, module_id)?;
                        let module_ref = body(module_at(system, i)?)
                            .get("reference")
                            .cloned()
                            .unwrap_or(Value::Null);
                        let users = uses(system, &module_ref, i);
                        if !users.is_empty() {
                            let mut e = Error::new(
                                "conflict",
                                "detach module and rebind its users before removal",
                            );
                            e.details = json!({"users": users});
                            return Err(e);
                        }
                        system
                            .get_mut("modules")
                            .and_then(Value::as_array_mut)
                            .ok_or_else(|| Error::new("local_input", "modules must be an array"))?
                            .remove(i);
                    }
                }
                candidate.put_json(&declaration, &doc)?;
            }
            PatchOp::UpsertProgram {
                program_id,
                kind,
                definition,
            } => {
                safe_id(program_id)?;
                let mut doc = candidate.json(&declaration)?;
                {
                    let system = root_mut(&mut doc)?;
                    let program_val = match kind {
                        ProgramKindDto::Agent => {
                            let mut def = definition.0.clone();
                            def.entry("schema_version").or_insert_with(|| json!(1));
                            def.entry("name").or_insert_with(|| json!(program_id));
                            json!({"kind": "agent", "definition": Value::Object(def)})
                        }
                        ProgramKindDto::Workflow => {
                            if let Some(workflow_doc) = definition.0.get("document") {
                                let input =
                                    definition.0.get("input").cloned().unwrap_or(Value::Null);
                                json!({"kind": "workflow", "document": workflow_doc, "input": input})
                            } else {
                                json!({"kind": "workflow", "document": Value::Object(definition.0.clone()), "input": null})
                            }
                        }
                        ProgramKindDto::Tool => {
                            let def = definition.0.get("definition").ok_or_else(|| {
                                Error::new(
                                    "local_input",
                                    "tool program requires definition and call fields",
                                )
                            })?;
                            let call = definition.0.get("call").ok_or_else(|| {
                                Error::new(
                                    "local_input",
                                    "tool program requires definition and call fields",
                                )
                            })?;
                            json!({"kind": "tool", "definition": def, "call": call})
                        }
                    };
                    let programs = system
                        .as_object_mut()
                        .ok_or_else(|| Error::new("local_input", "system must be an object"))?
                        .entry("programs")
                        .or_insert_with(|| json!({}))
                        .as_object_mut()
                        .ok_or_else(|| Error::new("local_input", "programs must be an object"))?;
                    programs.insert(program_id.clone(), program_val);
                }
                candidate.put_json(&declaration, &doc)?;
            }
            PatchOp::RemoveProgram { program_id } => {
                let mut doc = candidate.json(&declaration)?;
                {
                    let system = root_mut(&mut doc)?;
                    let programs = system
                        .get_mut("programs")
                        .and_then(Value::as_object_mut)
                        .ok_or_else(|| Error::new("local_input", "programs must be an object"))?;
                    if programs.remove(program_id).is_none() {
                        return Err(Error::new(
                            "not_found",
                            format!("program not found: {program_id}"),
                        ));
                    }
                    let next_entry = programs.keys().next().cloned();
                    if system.get("entry").and_then(Value::as_str) == Some(program_id.as_str()) {
                        let sys_obj = system
                            .as_object_mut()
                            .ok_or_else(|| Error::new("local_input", "system must be an object"))?;
                        if let Some(entry) = next_entry {
                            sys_obj.insert("entry".into(), json!(entry));
                        } else {
                            sys_obj.remove("entry");
                        }
                    }
                }
                candidate.put_json(&declaration, &doc)?;
            }
            PatchOp::SetPackage {
                alias,
                repository,
                name,
                version,
                parameters,
                bindings,
                agent,
                slot,
                export,
                remove,
            } => {
                if remove.unwrap_or(false) {
                    unuse_package(&mut candidate, alias)?;
                } else {
                    let repo = repository.as_deref().ok_or_else(|| {
                        Error::new("local_input", "set_package requires repository")
                    })?;
                    let pkg_name = name
                        .as_deref()
                        .ok_or_else(|| Error::new("local_input", "set_package requires name"))?;
                    let pkg_ver = version
                        .as_deref()
                        .ok_or_else(|| Error::new("local_input", "set_package requires version"))?;
                    let pkg = resolve_package(repo, pkg_name, pkg_ver)?;
                    let mut input = Map::new();
                    input.insert("alias".into(), json!(alias));
                    input.insert("replace_import".into(), json!(true));
                    if let Some(params) = parameters {
                        input.insert("parameters".into(), Value::Object(params.0.clone()));
                    }
                    if let Some(binds) = bindings {
                        let mut b = Map::new();
                        for (k, v) in binds {
                            b.insert(k.clone(), v.0.clone());
                        }
                        input.insert("bindings".into(), Value::Object(b));
                    }
                    if let Some(a) = agent {
                        input.insert("agent".into(), json!(a));
                    }
                    if let Some(s) = slot {
                        input.insert("slot".into(), json!(s));
                    }
                    if let Some(e) = export {
                        input.insert("export".into(), json!(e));
                    }
                    use_package(&mut candidate, &pkg, &Value::Object(input), kinds)?;
                }
            }
            PatchOp::PutFile {
                path,
                content,
                encoding,
                executable,
            } => {
                safe_path(path)?;
                if let Some(data) = content {
                    let file = File {
                        encoding: match encoding.unwrap_or_default() {
                            FileEncodingDto::Utf8 => Encoding::Utf8,
                            FileEncodingDto::Base64 => Encoding::Base64,
                        },
                        content: data.clone(),
                        executable: executable.unwrap_or(false),
                    };
                    file.decode()?;
                    candidate.files.insert(path.clone(), file);
                } else {
                    if path == &declaration || path == "source-files.json" {
                        return Err(Error::new(
                            "local_input",
                            "cannot remove project declaration or source-files.json",
                        ));
                    }
                    candidate.files.remove(path);
                }
            }
        }
    }

    candidate.refresh_manifest()?;
    let view = inspect(&candidate, kinds)?;
    *source = candidate;
    Ok(view)
}
