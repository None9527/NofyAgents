mod command;
mod config;
mod input;
mod mcp;
mod output;

use nofy_agent_client::{
    EnvelopeExt, Error, OperationView, Result, ToolsetMask, contract_document, envelope_failed,
    envelope_ok, refs_from_input,
};
use serde_json::{Value, json};
use std::{io::Read, path::Path};

pub(crate) fn set_field(target: &mut Value, key: &str, value: Value) {
    if !target.is_object() {
        *target = Value::Object(serde_json::Map::new());
    }
    if let Some(map) = target.as_object_mut() {
        map.insert(key.to_owned(), value);
    }
}

fn main() {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(nofy_tty_utils::runtime::capped_worker_threads().get())
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("unavailable: failed to initialize async runtime: {error}");
            std::process::exit(1);
        }
    };
    let code = runtime.block_on(async_main());
    drop(runtime);
    std::process::exit(code);
}

fn parse_toolset_prepass_with(
    args: &[std::ffi::OsString],
    env_toolset: Option<&str>,
) -> std::result::Result<(ToolsetMask, bool), String> {
    let mut flags = args.iter().skip(1);
    let mut toolset = ToolsetMask::default();
    let mut explicit = false;
    let mut cli_provided = false;
    while let Some(arg) = flags.next() {
        if arg == "--" {
            break;
        }
        let raw = if arg == "--toolset" {
            flags.next().and_then(|value| value.to_str())
        } else {
            arg.to_str()
                .and_then(|value| value.strip_prefix("--toolset="))
        };
        if let Some(name) = raw {
            toolset = ToolsetMask::parse(name).map_err(|error| error.to_string())?;
            explicit = true;
            cli_provided = true;
        }
    }
    if !cli_provided
        && let Some(raw_env) = env_toolset.map(str::trim).filter(|value| !value.is_empty())
    {
        toolset = ToolsetMask::parse(raw_env)
            .map_err(|error| format!("invalid NOFY_TOOLSET=`{raw_env}`: {error}"))?;
        explicit = true;
    }
    Ok((toolset, explicit))
}

fn parse_toolset_prepass(args: &[std::ffi::OsString]) -> (ToolsetMask, bool) {
    let env_toolset = std::env::var("NOFY_TOOLSET").ok();
    match parse_toolset_prepass_with(args, env_toolset.as_deref()) {
        Ok(parsed) => parsed,
        Err(message) => command::cli(ToolsetMask::default())
            .error(clap::error::ErrorKind::InvalidValue, message)
            .exit(),
    }
}

fn parse_cli_matches(args: &[std::ffi::OsString], toolset: ToolsetMask) -> clap::ArgMatches {
    match command::cli(toolset).try_get_matches_from(args) {
        Ok(matches) => matches,
        Err(error) => {
            if matches!(
                error.kind(),
                clap::error::ErrorKind::InvalidSubcommand | clap::error::ErrorKind::UnknownArgument
            ) && let Some(hint) = command::hidden_command_hint(toolset, args)
            {
                command::cli(toolset)
                    .error(clap::error::ErrorKind::InvalidSubcommand, hint)
                    .exit();
            }
            error.exit()
        }
    }
}

async fn async_main() -> i32 {
    let args: Vec<_> = std::env::args_os().collect();
    let (toolset, explicit_toolset) = parse_toolset_prepass(&args);
    let matches = parse_cli_matches(&args, toolset);
    let (op, leaf) = command::selected(&matches);
    let is_mcp = op == "mcp.serve";
    let result = run(&op, leaf, toolset, explicit_toolset).await;
    match result {
        Ok(code) => code,
        Err(error) => {
            if is_mcp {
                eprintln!("{}: {}", error.code, error.message);
                output::exit_code(&envelope_failed(&op, error))
            } else {
                let envelope = envelope_failed(&op, error);
                let code = output::exit_code(&envelope);
                let _ = output::emit(&envelope, "json");
                code
            }
        }
    }
}

fn read_secret_stdin() -> Result<zeroize::Zeroizing<String>> {
    let mut text = zeroize::Zeroizing::new(String::new());
    std::io::stdin().read_to_string(&mut text)?;
    if text.ends_with('\n') {
        text.pop();
        if text.ends_with('\r') {
            text.pop();
        }
    }
    Ok(text)
}

fn export_contract(mask: ToolsetMask, include_schemas: bool) -> Result<Value> {
    let mut doc = contract_document(mask, include_schemas);
    let metrics = mcp::mcp_metrics()?;
    set_field(&mut doc, "mcp_metrics", metrics);
    Ok(doc)
}

async fn run(
    op: &str,
    m: &clap::ArgMatches,
    toolset: ToolsetMask,
    explicit_toolset: bool,
) -> Result<i32> {
    // 1. Offline contract export (no daemon / no config required).
    if op == "contract.export" {
        let export_mask = if explicit_toolset {
            toolset
        } else {
            ToolsetMask::FULL
        };
        let include_schemas = m.try_get_one::<bool>("no_schemas").ok().flatten() != Some(&true);
        let doc = export_contract(export_mask, include_schemas)?;
        let rendered = serde_json::to_string_pretty(&doc)?;
        println!("{rendered}");
        return Ok(0);
    }

    // 2. Local profile login / logout commands.
    if op == "cli.login" {
        let endpoint = m
            .try_get_one::<String>("endpoint")
            .ok()
            .flatten()
            .cloned()
            .or_else(|| {
                std::env::var("NOFY_ENDPOINT")
                    .ok()
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| "http://127.0.0.1:7331".to_owned());
        let stdin_token = if m.try_get_one::<bool>("token_stdin").ok().flatten() == Some(&true) {
            Some(read_secret_stdin()?)
        } else {
            None
        };
        let (config_path, profile_name, token_file) =
            config::save_login(m, &endpoint, stdin_token)?;
        let no_verify = m.try_get_one::<bool>("no_verify").ok().flatten() == Some(&true);
        let mut verified = false;
        let mut protocol_info = Value::Null;
        if !no_verify {
            let settings = config::load(m, false)?;
            protocol_info = settings.engine.client.authorize().await?;
            verified = true;
        }
        let format = m
            .try_get_one::<String>("format")
            .ok()
            .flatten()
            .map(String::as_str)
            .unwrap_or("json");
        let env = envelope_ok(
            "login",
            json!({
                "profile": profile_name,
                "endpoint": endpoint,
                "config_path": config_path,
                "token_file": token_file,
                "verified": verified,
                "protocol": protocol_info.get("protocol"),
            }),
        );
        output::emit(&env, format)?;
        return Ok(0);
    }

    if op == "cli.logout" {
        let (config_path, profile_name, removed) = config::remove_login(m)?;
        let format = m
            .try_get_one::<String>("format")
            .ok()
            .flatten()
            .map(String::as_str)
            .unwrap_or("json");
        let env = envelope_ok(
            "logout",
            json!({
                "profile": profile_name,
                "config_path": config_path,
                "removed": removed,
            }),
        );
        output::emit(&env, format)?;
        return Ok(0);
    }

    let http_mcp = op == "mcp.serve"
        && m.try_get_one::<String>("transport")
            .ok()
            .flatten()
            .is_some_and(|s| s == "http");
    let settings = config::load(m, http_mcp)?;
    let engine = settings
        .engine
        .clone()
        .with_operation_view(OperationView::sdk(toolset));

    // 3. Connection & profile status check.
    if op == "cli.status" {
        let info = engine.client.authorize().await?;
        let env = envelope_ok(
            "status",
            json!({
                "profile": settings.profile_name,
                "endpoint": settings.endpoint,
                "toolset": toolset.canonical_name(),
                "connected": true,
                "protocol": info.get("protocol"),
                "contract_revision": info.get("contract_revision"),
                "scopes": info.get("scopes"),
            }),
        );
        output::emit(&env, &settings.format)?;
        return Ok(0);
    }

    // 4. Integrated MCP server (stdio or Streamable HTTP).
    if op == "mcp.serve" {
        let result = if http_mcp {
            let address = m
                .try_get_one::<String>("listen")
                .ok()
                .flatten()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| Error::new("local_input", "invalid MCP listen address"))?;
            let origins = m
                .try_get_many::<String>("allowed_origin")
                .ok()
                .flatten()
                .map(|v| v.cloned().collect())
                .unwrap_or_default();
            let hosts = m
                .try_get_many::<String>("allowed_host")
                .ok()
                .flatten()
                .map(|v| v.cloned().collect())
                .unwrap_or_default();
            let allow_non_loopback =
                m.try_get_one::<bool>("allow_non_loopback").ok().flatten() == Some(&true);
            mcp::serve_http(engine, address, allow_non_loopback, origins, hosts).await
        } else {
            if let Err(error) = nofy_tty_utils::kill_current_process_on_parent_death() {
                eprintln!("warning: could not bind MCP stdio process to parent lifetime: {error}");
            }
            mcp::serve_stdio(engine).await
        };
        result.map_err(|err| Error::new("unavailable", err.to_string()))?;
        return Ok(0);
    }

    // 5. Live SSE streaming subcommands.
    if op == "stream.run" {
        let run_id = m
            .try_get_one::<String>("run_id")
            .ok()
            .flatten()
            .ok_or_else(|| Error::new("local_input", "run_id is required"))?;
        let after = m
            .try_get_one::<String>("after")
            .ok()
            .flatten()
            .map(String::as_str);
        let last_event_id = m
            .try_get_one::<String>("last_event_id")
            .ok()
            .flatten()
            .map(String::as_str);
        return tokio::select! {
            res = output::stream_run(&engine, run_id, after, last_event_id, &settings.format) => res,
            _ = tokio::signal::ctrl_c() => Ok(130),
        };
    }

    if op == "stream.changes" {
        let topics: Option<Vec<String>> =
            m.try_get_one::<String>("topics").ok().flatten().map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            });
        return tokio::select! {
            res = output::stream_workspace_changes(&engine, topics.as_deref(), &settings.format) => res,
            _ = tokio::signal::ctrl_c() => Ok(130),
        };
    }

    // 6. Standard protocol operations (all 43 SDK operations, including CLI-only credential ops).
    let spec = engine.require_operation(op).map_err(|mut error| {
        if error.code == "unsupported_operation"
            && let Some(hint) = command::operation_toolset_hint(toolset, op)
        {
            error.message = format!("{} ({hint})", error.message);
        }
        error
    })?;
    let wait_flag = m.try_get_one::<bool>("wait").ok().flatten() == Some(&true);
    if wait_flag && !matches!(op, "run.start" | "session.send" | "session.branch") {
        return Err(Error::new(
            "local_input",
            "--wait requires run start, session send, or session branch",
        ));
    }

    let mut prepared = input::prepare(op, m)?;
    // Issue the effective identity before the cancellable dispatch.
    // Execute still validates inputs and emits the usual structured failure.
    let _ = engine.prepare_input(op, &mut prepared.value);
    for note in &prepared.notes {
        eprintln!("{note}");
    }

    let execute = async {
        if op == "credential.put" {
            nofy_agent_client::validate(op, &prepared.value)?;
            let secret = match prepared
                .value
                .pointer("/value_from/kind")
                .and_then(Value::as_str)
            {
                Some("stdin") => {
                    if prepared.stdin {
                        return Err(Error::new(
                            "local_input",
                            "operation JSON and credential value cannot both read stdin",
                        ));
                    }
                    read_secret_stdin()?
                }
                Some("file") => config::private_text(Path::new(
                    prepared
                        .value
                        .pointer("/value_from/path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| Error::new("local_input", "credential file path missing"))?,
                ))?,
                _ => {
                    return Err(Error::new(
                        "local_input",
                        "choose private credential input via --value-stdin, --value-file, or value_from",
                    ));
                }
            };
            return Ok(engine.put_credential(prepared.value.clone(), secret).await);
        }
        Ok(engine.execute(op, prepared.value.clone()).await)
    };

    let mut result = tokio::select! {
        out = execute => out?,
        _ = tokio::signal::ctrl_c() => {
            let mut err = Error::new(
                if spec.read_only { "cancelled" } else { "result_unconfirmed" },
                if spec.read_only { "CLI read interrupted" } else { "CLI wait interrupted; inspect the original business refs before retrying" },
            );
            err.unconfirmed = !spec.read_only;
            err.refs = refs_from_input(&prepared.value);
            let env = envelope_failed(op, err);
            output::emit(&env, &settings.format)?;
            return Ok(130);
        }
    };

    let finish = async {
        let directory = m.try_get_one::<String>("directory").ok().flatten();
        output::persist_package_init(op, directory, &mut result)?;
        if let Some(path) = m.try_get_one::<String>("output").ok().flatten() {
            let replace = m.try_get_one::<bool>("replace_output").ok().flatten() == Some(&true);
            output::persist_output(&engine, op, &prepared, &result, Path::new(path), replace)
                .await?;
            result.refs.insert("output".into(), Some(path.clone()));
        }
        Ok::<(), Error>(())
    }
    .await;

    if let Err(mut error) = finish {
        error.refs.extend(result.refs.clone());
        error.details = json!({"completed_operation": result, "pending_stage": "local_output"});
        return Err(error);
    }

    let mut code = output::exit_code(&result);
    if wait_flag && !result.is_error() {
        let run_id = result
            .refs
            .get("run_id")
            .and_then(|v| v.as_deref())
            .or_else(|| result.data.get("run_id").and_then(Value::as_str))
            .ok_or_else(|| {
                Error::new(
                    "local_input",
                    "--wait requires an operation response carrying run_id",
                )
            })?;
        let waited = tokio::select! {
            res = output::wait(&engine, run_id, settings.timeout) => res?,
            _ = tokio::signal::ctrl_c() => {
                // Submission completed; only observation was interrupted.
                let observation = json!({"status":"cancelled","run_id":run_id,"run_continues":true});
                set_field(&mut result.data, "wait_result", observation);
                output::emit(&result, &settings.format)?;
                return Ok(130);
            },
        };
        set_field(
            &mut result.data,
            "wait_result",
            serde_json::to_value(waited.0)?,
        );
        code = waited.1;
    }

    output::emit(&result, &settings.format)?;
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contract_export_includes_all_43_ops_and_real_mcp_metrics_within_budgets() {
        let doc = export_contract(ToolsetMask::FULL, true).unwrap();
        assert_eq!(doc["protocol"], nofy_agent_client::KERNEL_PROTOCOL);
        assert_eq!(
            doc["contract_revision"],
            nofy_agent_client::CONTRACT_REVISION
        );
        assert_eq!(doc["counts"]["sdk_operations"], 43);
        assert_eq!(doc["counts"]["mcp_tools"], 41);
        assert_eq!(doc["counts"]["sse_streams"], 2);
        assert_eq!(doc["counts"]["error_codes"], 22);

        let metrics = doc["mcp_metrics"].as_object().expect("mcp_metrics");
        for profile in ["run", "build", "eval", "ops", "full"] {
            let entry = metrics.get(profile).expect(profile);
            assert!(entry["tools"].as_u64().unwrap() > 0, "{profile}");
            assert!(entry["bytes"].as_u64().unwrap() > 0, "{profile}");
        }
        assert!(metrics["run"]["tools"].as_u64().unwrap() <= 15);
        assert!(metrics["run"]["bytes"].as_u64().unwrap() <= 16 * 1024);
        assert!(metrics["build"]["tools"].as_u64().unwrap() <= 20);
        assert!(metrics["build"]["bytes"].as_u64().unwrap() <= 24 * 1024);
        assert!(metrics["full"]["tools"].as_u64().unwrap() <= 42);
        assert!(metrics["full"]["bytes"].as_u64().unwrap() <= 48 * 1024);
    }

    #[test]
    fn toolset_prepass_respects_env_and_cli_override() {
        let os = |items: &[&str]| -> Vec<std::ffi::OsString> {
            items.iter().map(std::ffi::OsString::from).collect()
        };

        assert_eq!(
            parse_toolset_prepass_with(&os(&["nofy", "describe"]), None).unwrap(),
            (ToolsetMask::RUN, false)
        );
        assert_eq!(
            parse_toolset_prepass_with(&os(&["nofy", "describe"]), Some("")).unwrap(),
            (ToolsetMask::RUN, false)
        );
        assert_eq!(
            parse_toolset_prepass_with(&os(&["nofy", "project", "list"]), Some("build")).unwrap(),
            (ToolsetMask::BUILD, true)
        );
        assert_eq!(
            parse_toolset_prepass_with(&os(&["nofy", "describe"]), Some("run,build")).unwrap(),
            (ToolsetMask::RUN.union(ToolsetMask::BUILD), true)
        );
        assert_eq!(
            parse_toolset_prepass_with(
                &os(&["nofy", "--toolset", "eval", "eval", "list"]),
                Some("build")
            )
            .unwrap(),
            (ToolsetMask::EVAL, true)
        );
        // Invalid env var is ignored when CLI explicitly supplies --toolset.
        assert_eq!(
            parse_toolset_prepass_with(&os(&["nofy", "--toolset=full", "describe"]), Some("bogus"))
                .unwrap(),
            (ToolsetMask::FULL, true)
        );
        let err =
            parse_toolset_prepass_with(&os(&["nofy", "describe"]), Some("bogus")).unwrap_err();
        assert!(err.contains("NOFY_TOOLSET"), "{err}");
    }
}
