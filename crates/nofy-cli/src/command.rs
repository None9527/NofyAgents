//! Dynamic CLI command tree generated 100% from [`nofy_protocol::OPERATIONS`].

use clap::{Arg, ArgAction, Command};
use nofy_agent_client::{OperationSpec, OperationView, ToolsetMask, lookup_cli_path};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Default)]
struct Node {
    children: BTreeMap<String, Node>,
    operation: Option<&'static OperationSpec>,
}

/// Extract top-level schema properties from a compact `OperationSpec::input_schema()`.
pub fn properties(schema: &Value) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    if let Some(props) = schema.get("properties").and_then(Value::as_object) {
        for (k, v) in props {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// Map a schema property name to its clap Arg id and `--long` flag name,
/// avoiding collisions with global CLI flags (`--config`, `--format`, `--input`).
pub fn property_arg_spec(key: &str) -> (String, String) {
    match key {
        "config" => ("prop_config".to_owned(), "factory-config".to_owned()),
        "format" => ("prop_format".to_owned(), "export-format".to_owned()),
        "input" => ("prop_input".to_owned(), "terminal-input".to_owned()),
        other => (other.to_owned(), other.replace('_', "-")),
    }
}

/// Positional arg id for the `index`-th entry of `spec.positional_args`.
pub fn positional_arg_id(index: usize) -> String {
    format!("pos_{index}")
}

fn flag_help(key: &str, schema: &Value, required: bool) -> String {
    let note = if let Some(text) = schema.get("description").and_then(Value::as_str) {
        text.to_owned()
    } else if let Some(options) = schema.get("enum").and_then(Value::as_array) {
        let names: Vec<_> = options.iter().filter_map(Value::as_str).collect();
        format!("one of: {}", names.join(", "))
    } else {
        match schema.get("type").and_then(Value::as_str) {
            Some("integer") => "integer",
            Some("number") => "number",
            Some("boolean") => "true or false",
            Some("array") => "JSON array (or comma-separated strings, or @FILE)",
            Some("object") => "JSON object (or @FILE)",
            _ => {
                if key == "expected_revision" {
                    "compare-and-set revision string from the last read"
                } else {
                    ""
                }
            }
        }
        .to_owned()
    };
    let default = schema.get("default").map(|value| match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    });
    match (note.is_empty(), required, default.as_deref()) {
        (_, _, Some(def)) if note.is_empty() => format!("default: {def}"),
        (_, _, Some(def)) => format!("{note} (default: {def})"),
        (true, true, None) => "required".to_owned(),
        (false, true, None) => format!("{note} (required)"),
        (_, false, None) => note,
    }
}

fn leaf(mut cmd: Command, spec: &'static OperationSpec) -> Command {
    let scopes = if spec.required_scopes.is_empty() {
        "none".to_owned()
    } else {
        spec.required_scopes.join(", ")
    };
    cmd = cmd.about(spec.summary).after_help(format!(
        "Operation: {op}\nRoute: {method} {route}\nScopes: {scopes}\nFull input schema: nofy schema --operation {op}\nPass a complete JSON payload with --input FILE (or --input - for stdin).",
        op = spec.operation,
        method = spec.http_method,
        route = spec.http_route,
    ));

    let schema = spec.input_schema();
    let required: BTreeSet<String> = schema
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();

    for (key, prop_schema) in properties(&schema) {
        let (arg_id, long_name) = property_arg_spec(&key);
        let mut arg = Arg::new(arg_id).long(long_name);
        if prop_schema.get("type").and_then(Value::as_str) == Some("boolean") {
            arg = arg
                .num_args(0..=1)
                .default_missing_value("true")
                .require_equals(true);
        } else {
            arg = arg.num_args(1);
        }
        arg = arg.help(flag_help(&key, &prop_schema, required.contains(&key)));
        cmd = cmd.arg(arg);
    }

    // Convenience local-channel flags for CLI-only credential storage and directory IO.
    if spec.operation == "credential.put" {
        cmd = cmd
            .arg(
                Arg::new("value_stdin")
                    .long("value-stdin")
                    .action(ArgAction::SetTrue)
                    .conflicts_with("value_file")
                    .help("Read the secret credential value from stdin"),
            )
            .arg(
                Arg::new("value_file")
                    .long("value-file")
                    .num_args(1)
                    .value_name("PATH")
                    .conflicts_with("value_stdin")
                    .help("Read the secret credential value from a private (0600) file"),
            );
    }
    if spec.operation == "project.create" {
        cmd = cmd.arg(
            Arg::new("directory")
                .long("directory")
                .num_args(1)
                .value_name("DIR")
                .help("Load a local project directory into the native `source` object"),
        );
    }
    if spec.operation == "package.publish" {
        cmd = cmd.arg(
            Arg::new("directory")
                .long("directory")
                .num_args(1)
                .value_name("DIR")
                .help("Load a local module package directory (module.json + source-files.json)"),
        );
    }
    if spec.operation == "package.init" {
        cmd = cmd.arg(
            Arg::new("directory")
                .long("directory")
                .num_args(1)
                .value_name("DIR")
                .help("Write the generated starter module package into this new directory"),
        );
    }

    for (index, field) in spec.positional_args.iter().enumerate() {
        let (_, long_name) = property_arg_spec(field);
        cmd = cmd.arg(
            Arg::new(positional_arg_id(index))
                .index(index + 1)
                .value_name(field.to_uppercase())
                .help(format!("Sets `{field}`, equivalent to --{long_name}")),
        );
    }

    cmd
}

fn group_about(path: &str) -> Option<&'static str> {
    Some(match path {
        "session" => "Durable conversational sessions, turns, branches, and lifecycle control",
        "run" => "Managed runs: start, list, inspect, wait, steer, and control",
        "project" => "Managed source projects: create, inspect, atomic patch, export, and delete",
        "release" => "Immutable releases: validate, plan, publish, activate, and inspect",
        "package" => "Versioned module packages and package repositories",
        "eval" => "Paired baseline/candidate evaluation suites",
        "gate" => "Guarded promotion gates with automatic post-promotion rollback",
        "terminal" => "Interactive kernel terminal process sessions",
        "resource" => "Kernel resources, artifacts, images, sources, storage, budgets, and memory",
        "policy" => "Durable approval grants and static shell command analysis",
        "credential" => {
            "Secret credential references (values flow only over CLI stdin/private file)"
        }
        _ => return None,
    })
}

fn build_tree(path: String, name: String, node: Node) -> Command {
    let mut cmd = Command::new(name);
    if let Some(spec) = node.operation {
        cmd = leaf(cmd, spec);
    } else {
        cmd = cmd.subcommand_required(true).arg_required_else_help(true);
        if let Some(about) = group_about(&path) {
            cmd = cmd.about(about);
        }
    }
    for (child_name, child) in node.children {
        let child_path = if path.is_empty() {
            child_name.clone()
        } else {
            format!("{path} {child_name}")
        };
        cmd = cmd.subcommand(build_tree(child_path, child_name, child));
    }
    cmd
}

fn global_help(key: &str) -> &'static str {
    match key {
        "endpoint" => {
            "Kernel base URL [default: profile, then $NOFY_ENDPOINT, then http://127.0.0.1:7331]"
        }
        "token_env" => {
            "Environment variable holding the access token [default: profile, then $NOFY_TOKEN_ENV, then NOFY_ACCESS_TOKEN]"
        }
        "token_file" => "Private (0600) file holding the access token",
        "config" => "Client TOML configuration file [default: $NOFY_CONFIG, then XDG config path]",
        "profile" => {
            "Named profile in the configuration file [default: $NOFY_PROFILE, then `local`]"
        }
        "format" => "Output format: json or text [default: json]",
        "output" => "Write the command result or exported archive to this file atomically",
        "timeout" => "Request timeout in seconds, up to 86400 [default: $NOFY_TIMEOUT, then 30]",
        "input" => "Read the complete native JSON operation input from this file, or - for stdin",
        "replace_output" => "Overwrite --output if it already exists",
        "offline" => "Run offline-capable commands locally without contacting the kernel",
        "wait" => "Wait for the started run to settle (run start, session send, session branch)",
        "executable" => {
            "Declare a relative file path inside --directory as executable (repeatable)"
        }
        "no_executable" => "Declare that no file inside --directory is executable",
        _ => "",
    }
}

fn mcp_args(cmd: Command) -> Command {
    cmd.arg(
        Arg::new("transport")
            .long("transport")
            .value_parser(["stdio", "http"])
            .default_value("stdio")
            .help("stdio talks over stdin/stdout; http listens on --listen"),
    )
    .arg(
        Arg::new("listen")
            .long("listen")
            .default_value("127.0.0.1:7332")
            .help("Address for --transport http"),
    )
    .arg(
        Arg::new("allow_non_loopback")
            .long("allow-non-loopback")
            .action(ArgAction::SetTrue)
            .help(
                "Allow --listen on a non-loopback address (plain HTTP carries Bearer tokens; use only behind TLS or a tunnel)",
            ),
    )
    .arg(
        Arg::new("allowed_origin")
            .long("allowed-origin")
            .action(ArgAction::Append)
            .help("Browser origin allowed to call the HTTP MCP server (repeatable)"),
    )
    .arg(
        Arg::new("allowed_host")
            .long("allowed-host")
            .action(ArgAction::Append)
            .help("Host header value the HTTP MCP server accepts (repeatable)"),
    )
}

pub fn cli(mask: ToolsetMask) -> Command {
    let mut root = Node::default();
    for spec in OperationView::sdk(mask).operations() {
        let mut node = &mut root;
        for segment in spec.cli_path.split_whitespace() {
            node = node.children.entry(segment.to_owned()).or_default();
        }
        node.operation = Some(spec);
    }

    let mut cmd = build_tree(String::new(), "nofy".to_owned(), root)
        .version(env!("CARGO_PKG_VERSION"))
        .about("Control and build declarative Nofy agents over nofy.kernel/v2")
        .after_help(if mask == ToolsetMask::FULL {
            crate::output::root_help()
        } else {
            "Pass --toolset <run|build|eval|ops|full> (or comma combinations like run,build) for additional commands. `nofy describe` lists visible operations.".into()
        })
        .arg(
            Arg::new("toolset")
                .long("toolset")
                .global(true)
                .value_parser(clap::value_parser!(ToolsetMask))
                .default_value("run")
                .help("Capability mask: run, build, eval, ops, full, or comma-separated subset"),
        );

    for key in [
        "endpoint",
        "token_env",
        "token_file",
        "config",
        "profile",
        "format",
        "output",
        "timeout",
        "input",
    ] {
        let mut arg = Arg::new(key)
            .long(key.replace('_', "-"))
            .global(true)
            .num_args(1)
            .help(global_help(key));
        if key == "token_env" {
            arg = arg.conflicts_with("token_file");
        }
        cmd = cmd.arg(arg);
    }
    for key in ["replace_output", "offline", "wait"] {
        cmd = cmd.arg(
            Arg::new(key)
                .long(key.replace('_', "-"))
                .global(true)
                .action(ArgAction::SetTrue)
                .help(global_help(key)),
        );
    }
    cmd = cmd
        .arg(
            Arg::new("executable")
                .long("executable")
                .global(true)
                .action(ArgAction::Append)
                .num_args(1)
                .conflicts_with("no_executable")
                .help(global_help("executable")),
        )
        .arg(
            Arg::new("no_executable")
                .long("no-executable")
                .global(true)
                .action(ArgAction::SetTrue)
                .help(global_help("no_executable")),
        );

    cmd = cmd
        .subcommand(
            Command::new("call")
                .about("Invoke any visible operation by canonical name with --input JSON")
                .arg(
                    Arg::new("operation")
                        .required(true)
                        .value_name("OPERATION")
                        .help("Canonical operation name (e.g. session.send, project.patch)"),
                ),
        )
        .subcommand(
            Command::new("contract")
                .about("Export the offline nofy.kernel/v2 contract and MCP metrics")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(
                    Command::new("export")
                        .about("Export the authoritative nofy.kernel/v2 contract JSON offline")
                        .arg(
                            Arg::new("no_schemas")
                                .long("no-schemas")
                                .action(ArgAction::SetTrue)
                                .help("Omit per-operation input_schema fields from the export"),
                        ),
                ),
        )
        .subcommand(
            mcp_args(
                Command::new("mcp")
                    .about("Serve visible operations as an MCP server over stdio or Streamable HTTP")
                    .subcommand(mcp_args(
                        Command::new("serve")
                            .about("Run the MCP server on stdio (default) or Streamable HTTP"),
                    )),
            ),
        )
        .subcommand(
            Command::new("stream")
                .about("Stream live runtime events or workspace invalidations over SSE")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(
                    Command::new("run")
                        .about("Stream committed runtime events for a run over SSE")
                        .arg(
                            Arg::new("run_id")
                                .required(true)
                                .value_name("RUN_ID")
                                .help("Managed run identifier"),
                        )
                        .arg(
                            Arg::new("after")
                                .long("after")
                                .num_args(1)
                                .help("Exclusive decimal cursor to resume after"),
                        )
                        .arg(
                            Arg::new("last_event_id")
                                .long("last-event-id")
                                .num_args(1)
                                .help("Explicit Last-Event-ID header value"),
                        ),
                )
                .subcommand(
                    Command::new("changes")
                        .about("Stream coalesced workspace session/run invalidations over SSE")
                        .arg(
                            Arg::new("topics")
                                .long("topics")
                                .num_args(1)
                                .help("Comma-separated topics filter (e.g. sessions,runs)"),
                        ),
                ),
        )
        .subcommand(
            Command::new("login")
                .about("Save a kernel endpoint and private token configuration to a profile")
                .arg(
                    Arg::new("token_stdin")
                        .long("token-stdin")
                        .action(ArgAction::SetTrue)
                        .help("Read the Bearer access token from stdin and store it in a private 0600 file"),
                )
                .arg(
                    Arg::new("no_verify")
                        .long("no-verify")
                        .action(ArgAction::SetTrue)
                        .help("Save profile without contacting GET /api/v1/protocol to verify connectivity"),
                ),
        )
        .subcommand(
            Command::new("logout")
                .about("Remove a saved client profile and its managed private token file"),
        )
        .subcommand(
            Command::new("status")
                .about("Check active profile configuration and kernel protocol connectivity"),
        );

    cmd
}

/// Resolve the selected command into a canonical operation name or built-in action tag.
pub fn selected<'a>(matches: &'a clap::ArgMatches) -> (String, &'a clap::ArgMatches) {
    let mut names = Vec::new();
    let mut leaf = matches;
    while let Some((name, child)) = leaf.subcommand() {
        names.push(name);
        leaf = child;
    }
    let path = names.join(" ");
    match path.as_str() {
        "call" => (
            leaf.get_one::<String>("operation")
                .cloned()
                .unwrap_or_default(),
            leaf,
        ),
        "mcp" | "mcp serve" => ("mcp.serve".to_owned(), leaf),
        "contract export" => ("contract.export".to_owned(), leaf),
        "stream run" => ("stream.run".to_owned(), leaf),
        "stream changes" => ("stream.changes".to_owned(), leaf),
        "login" => ("cli.login".to_owned(), leaf),
        "logout" => ("cli.logout".to_owned(), leaf),
        "status" => ("cli.status".to_owned(), leaf),
        _ => (
            lookup_cli_path(&path)
                .map(|spec| spec.operation.to_owned())
                .unwrap_or_else(|| names.join(".")),
            leaf,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nofy_agent_client::operations;

    #[test]
    fn generated_command_tree_is_well_formed_for_every_profile_and_combination() {
        for raw in [
            "run",
            "build",
            "eval",
            "ops",
            "full",
            "run,build",
            "build,eval",
        ] {
            let mask = ToolsetMask::parse(raw).unwrap();
            cli(mask).debug_assert();
        }
    }

    #[test]
    fn every_command_and_group_has_a_description() {
        fn walk(command: &Command, path: &str, problems: &mut Vec<String>) {
            for child in command.get_subcommands() {
                let name = child.get_name();
                if name == "help" {
                    continue;
                }
                let full = format!("{path} {name}");
                if child.get_about().is_none() {
                    problems.push(full.clone());
                }
                walk(child, &full, problems);
            }
        }
        let mut problems = Vec::new();
        walk(&cli(ToolsetMask::FULL), "nofy", &mut problems);
        assert!(
            problems.is_empty(),
            "commands without a description: {problems:?}"
        );
    }

    #[test]
    fn all_43_protocol_operations_including_cli_only_credentials_appear_with_exact_summaries() {
        let root = cli(ToolsetMask::FULL);
        assert_eq!(operations().len(), 43);
        for spec in operations() {
            let mut node = &root;
            for seg in spec.cli_path.split_whitespace() {
                node = node
                    .find_subcommand(seg)
                    .unwrap_or_else(|| panic!("missing CLI command `{}`", spec.cli_path));
            }
            assert_eq!(
                node.get_about().map(|s| s.to_string()),
                Some(spec.summary.to_owned()),
                "{}",
                spec.cli_path
            );
            let props = properties(&spec.input_schema());
            for pos in spec.positional_args {
                assert!(
                    props.contains_key(*pos),
                    "{}: positional `{pos}` missing from schema",
                    spec.operation
                );
            }
        }
    }

    #[test]
    fn package_inspect_accepts_positional_args_and_version_flag_without_collision() {
        let m = cli(ToolsetMask::BUILD)
            .try_get_matches_from([
                "nofy",
                "--toolset",
                "build",
                "package",
                "inspect",
                "core",
                "my-tool",
                "--version",
                "1.0.0",
            ])
            .unwrap();
        let (op, leaf) = selected(&m);
        assert_eq!(op, "package.inspect");
        assert_eq!(
            leaf.get_one::<String>("pos_0").map(String::as_str),
            Some("core")
        );
        assert_eq!(
            leaf.get_one::<String>("pos_1").map(String::as_str),
            Some("my-tool")
        );
        assert_eq!(
            leaf.get_one::<String>("version").map(String::as_str),
            Some("1.0.0")
        );
    }
}
