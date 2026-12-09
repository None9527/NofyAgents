//! Contract-driven native JSON input assembly for CLI subcommands.

use crate::command::{positional_arg_id, properties, property_arg_spec};
use clap::ArgMatches;
use nofy_agent_client::{Error, Result, operation};
use nofy_agent_project::Source;
use serde_json::{Value, json};
use std::{io::Read, path::PathBuf};

pub struct Input {
    pub value: Value,
    pub stdin: bool,
    /// Host-independent guidance notes (e.g. executable file hints), printed to stderr.
    pub notes: Vec<String>,
}

struct Executables {
    paths: Option<Vec<String>>,
}

impl Executables {
    fn from_flags(m: &ArgMatches) -> Self {
        let paths: Vec<String> = m
            .try_get_many::<String>("executable")
            .ok()
            .flatten()
            .map(|values| values.cloned().collect())
            .unwrap_or_default();
        let none = m.try_get_one::<bool>("no_executable").ok().flatten() == Some(&true);
        Self {
            paths: (none || !paths.is_empty()).then_some(paths),
        }
    }

    fn declare(&self, source: &mut Source) -> Result<()> {
        if let Some(paths) = &self.paths {
            source.declare_executables(paths)?;
        }
        Ok(())
    }

    fn finish(self, collected_directory: bool) -> Result<()> {
        if let Some(paths) = &self.paths
            && !paths.is_empty()
            && !collected_directory
        {
            return Err(Error::new(
                "local_input",
                "--executable PATH requires --directory",
            ));
        }
        Ok(())
    }
}

fn executable_note(what: &str, source: &Source) -> Option<String> {
    use nofy_agent_project::ExecutableOrigin;
    match source.executable_origin() {
        ExecutableOrigin::Declared => None,
        ExecutableOrigin::Undeclared => {
            let scripts: Vec<_> = source
                .files
                .iter()
                .filter(|(_, file)| file.decode().is_ok_and(|bytes| bytes.starts_with(b"#!")))
                .map(|(path, _)| path.clone())
                .collect();
            (!scripts.is_empty()).then(|| {
                format!(
                    "note: {what}: no {} declaration is present, so no file is recorded executable, including {} starting with `#!` ({}). Declare them in {} or pass --executable PATH",
                    nofy_agent_project::EXECUTABLE_DECLARATION,
                    scripts.len(),
                    scripts.join(", "),
                    nofy_agent_project::EXECUTABLE_DECLARATION
                )
            })
        }
    }
}

fn option(m: &ArgMatches, key: &str) -> Option<String> {
    m.try_get_one::<String>(key).ok().flatten().cloned()
}

fn assign(value: &mut Value, key: &str, new: Value) -> Result<()> {
    let map = value
        .as_object_mut()
        .ok_or_else(|| Error::new("local_input", "operation input must be an object"))?;
    if map.insert(key.to_owned(), new).is_some() {
        return Err(Error::new(
            "local_input",
            format!("{key} was provided more than once"),
        ));
    }
    Ok(())
}

pub fn read_text_source(path: &str) -> Result<String> {
    if path == "-" {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        Ok(text)
    } else {
        std::fs::read_to_string(path).map_err(|err| {
            let mut error = Error::new("local_io", format!("cannot read `{path}`: {err}"));
            error.details = json!({"origin": "adapter", "path": path});
            error
        })
    }
}

fn parse_json_or_at_file(key: &str, kind: &str, raw: &str) -> Result<Value> {
    let owned;
    let text = match raw.strip_prefix('@') {
        Some(path) => {
            owned = read_text_source(path)?;
            owned.as_str()
        }
        None => raw,
    };
    serde_json::from_str(text).map_err(|_| {
        let (_, long_name) = property_arg_spec(key);
        let flag = format!("--{long_name}");
        let wanted = match kind {
            "integer" => "an integer".to_owned(),
            "number" => "a number".to_owned(),
            "boolean" => "true or false".to_owned(),
            "object" | "array" => format!("a JSON {kind}"),
            _ => "valid JSON".to_owned(),
        };
        let mut error = Error::new("local_input", format!("{flag}: expected {wanted}"));
        error.details = json!({"origin": "adapter", "flag": flag, "expected": kind});
        error
    })
}

fn parse_property(key: &str, schema: &Value, raw: &str) -> Result<Value> {
    match schema.get("type").and_then(Value::as_str) {
        Some("string") => Ok(Value::String(raw.to_owned())),
        Some(kind @ ("integer" | "number" | "boolean" | "object")) => {
            parse_json_or_at_file(key, kind, raw)
        }
        Some("array") => {
            let trimmed = raw.trim();
            if trimmed.starts_with('[') || trimmed.starts_with('@') {
                parse_json_or_at_file(key, "array", raw)
            } else if schema.pointer("/items/type").and_then(Value::as_str) == Some("string") {
                let items: Vec<Value> = raw
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| Value::String(s.to_owned()))
                    .collect();
                Ok(Value::Array(items))
            } else {
                parse_json_or_at_file(key, "array", raw)
            }
        }
        _ => {
            if schema.get("oneOf").is_some() || schema.get("anyOf").is_some() {
                parse_json_or_at_file(key, "object", raw)
            } else if schema.as_object().is_some_and(serde_json::Map::is_empty) {
                // `JsonAny` (`{}`) accepts arbitrary JSON (or plain string fallback).
                let trimmed = raw.trim();
                if trimmed.starts_with('@') {
                    parse_json_or_at_file(key, "value", raw)
                } else {
                    match serde_json::from_str::<Value>(raw) {
                        Ok(parsed) => Ok(parsed),
                        Err(_) => Ok(Value::String(raw.to_owned())),
                    }
                }
            } else {
                Ok(Value::String(raw.to_owned()))
            }
        }
    }
}

fn absolute(path: PathBuf) -> Result<PathBuf> {
    Ok(if path.is_absolute() {
        path
    } else {
        std::env::current_dir()?.join(path)
    })
}

pub fn prepare(op: &str, m: &ArgMatches) -> Result<Input> {
    let spec = operation(op)?;
    let schema = spec.input_schema();
    let props = properties(&schema);

    let input_path = option(m, "input");
    let stdin = input_path.as_deref() == Some("-");
    let executables = Executables::from_flags(m);
    let mut collected_directory = false;
    let mut notes = Vec::new();

    let mut value = if let Some(path) = &input_path {
        let text = read_text_source(path)?;
        serde_json::from_str::<Value>(&text)?
    } else {
        json!({})
    };
    if !value.is_object() {
        return Err(Error::new(
            "local_input",
            "operation input must be a JSON object",
        ));
    }

    for (key, prop_schema) in &props {
        let (arg_id, _) = property_arg_spec(key);
        if let Some(raw) = option(m, &arg_id) {
            assign(&mut value, key, parse_property(key, prop_schema, &raw)?)?;
        }
    }

    for (index, field) in spec.positional_args.iter().enumerate() {
        if let Some(raw) = option(m, &positional_arg_id(index)) {
            if value.get(*field).is_some() {
                let (_, long_name) = property_arg_spec(field);
                let flag = format!("--{long_name}");
                let mut error = Error::new(
                    "local_input",
                    format!("`{raw}` was read as {field}, which {flag} already provided"),
                );
                error.details = json!({"origin": "adapter", "positional": field, "flag": flag});
                return Err(error);
            }
            let prop_schema = props.get(*field).unwrap_or(&Value::Null);
            assign(&mut value, field, parse_property(field, prop_schema, &raw)?)?;
        }
    }

    if spec.operation == "credential.put" {
        if m.try_get_one::<bool>("value_stdin").ok().flatten() == Some(&true) {
            assign(&mut value, "value_from", json!({"kind": "stdin"}))?;
        } else if let Some(path) = option(m, "value_file") {
            assign(
                &mut value,
                "value_from",
                json!({"kind": "file", "path": path}),
            )?;
        }
        if stdin && value.pointer("/value_from/kind").and_then(Value::as_str) == Some("stdin") {
            return Err(Error::new(
                "local_input",
                "operation JSON and credential value cannot both read stdin",
            ));
        }
    }

    if spec.operation == "project.create"
        && let Some(dir) = option(m, "directory")
    {
        let mut source = nofy_agent_project::load_directory(&absolute(PathBuf::from(&dir))?)?;
        executables.declare(&mut source)?;
        collected_directory = true;
        notes.extend(executable_note(&format!("--directory {dir}"), &source));
        assign(&mut value, "source", serde_json::to_value(source)?)?;
    }

    if spec.operation == "package.publish"
        && let Some(dir) = option(m, "directory")
    {
        let mut source = nofy_agent_project::repository::load_package_directory(&absolute(
            PathBuf::from(&dir),
        )?)?;
        executables.declare(&mut source)?;
        collected_directory = true;
        notes.extend(executable_note(&format!("--directory {dir}"), &source));
        assign(&mut value, "source", serde_json::to_value(source)?)?;
    }

    executables.finish(collected_directory)?;
    Ok(Input {
        value,
        stdin,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{cli, selected};
    use nofy_agent_client::ToolsetMask;

    #[test]
    fn parses_positional_array_and_at_file_json_flags_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let ops_file = dir.path().join("ops.json");
        std::fs::write(&ops_file, r#"[{"op":"configure","system_name":"demo"}]"#).unwrap();

        let matches = cli(ToolsetMask::FULL)
            .try_get_matches_from([
                "nofy",
                "--toolset",
                "full",
                "project",
                "patch",
                "proj-1",
                "--ops",
                &format!("@{}", ops_file.display()),
                "--expected-revision",
                "rev-2",
            ])
            .unwrap();
        let (op, leaf) = selected(&matches);
        assert_eq!(op, "project.patch");
        let prepared = prepare(&op, leaf).unwrap();
        assert_eq!(prepared.value["project_id"], "proj-1");
        assert_eq!(prepared.value["expected_revision"], "rev-2");
        assert_eq!(prepared.value["ops"][0]["op"], "configure");
    }

    #[test]
    fn parses_comma_separated_work_ids_for_run_wait() {
        let matches = cli(ToolsetMask::RUN)
            .try_get_matches_from([
                "nofy",
                "run",
                "wait",
                "--session-id",
                "s1",
                "--mode",
                "changes",
                "--work-ids",
                "w1,w2",
            ])
            .unwrap();
        let (op, leaf) = selected(&matches);
        let prepared = prepare(&op, leaf).unwrap();
        assert_eq!(prepared.value["session_id"], "s1");
        assert_eq!(prepared.value["mode"], "changes");
        assert_eq!(prepared.value["work_ids"], json!(["w1", "w2"]));
    }
}
