use crate::input::Input;
use nofy_agent_client::{
    ERROR_CODES, Engine, Envelope, EnvelopeExt, Error, Result, envelope_failed,
};
use nofy_agent_project::Source;
use serde_json::{Value, json};
use std::{io::Write, path::Path, time::Duration};

pub fn emit(envelope: &Envelope, format: &str) -> Result<()> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    if format == "text" {
        let status = serde_json::to_value(envelope.status)
            .ok()
            .and_then(|v| v.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".to_owned());
        writeln!(out, "{}: {status}", envelope.operation)?;
        if let Some(error) = &envelope.error {
            writeln!(out, "{}: {}", error.code, error.message)?;
        } else {
            writeln!(out, "{}", serde_json::to_string_pretty(&envelope.data)?)?;
        }
        if !envelope.refs.is_empty() {
            writeln!(out, "refs: {}", serde_json::to_string(&envelope.refs)?)?;
        }
    } else {
        serde_json::to_writer(&mut out, envelope)?;
        writeln!(out)?;
    }
    out.flush()?;
    Ok(())
}

/// Validate the output file path and return its existing parent directory.
fn prepare_output_parent(path: &Path) -> Result<&Path> {
    if path.as_os_str().is_empty() || path.file_name().is_none() {
        return Err(Error::new(
            "local_input",
            "output path must name a file, not a directory",
        ));
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let meta = std::fs::metadata(parent).map_err(|e| {
        Error::new(
            "local_io",
            format!(
                "output parent directory `{}` is unavailable: {e}",
                parent.display()
            ),
        )
    })?;
    if !meta.is_dir() {
        return Err(Error::new(
            "local_io",
            format!("output parent `{}` is not a directory", parent.display()),
        ));
    }
    Ok(parent)
}

/// Flush, fsync, and atomically persist a completed temporary file to `path`
/// through `nofy-fs`.
fn persist_temp_file(
    mut file: tempfile::NamedTempFile,
    parent: &Path,
    path: &Path,
    replace: bool,
) -> Result<()> {
    file.as_file_mut().flush().map_err(|e| {
        Error::new(
            "local_io",
            format!(
                "cannot flush temporary output for `{}`: {e}",
                path.display()
            ),
        )
    })?;
    file.as_file().sync_all().map_err(|e| {
        Error::new(
            "local_io",
            format!("cannot sync temporary output for `{}`: {e}", path.display()),
        )
    })?;
    let persisted = if replace {
        nofy_fs::durable::persist_file(file, path)
    } else {
        nofy_fs::durable::persist_new_file(file, path)
    };
    if let Err(io_err) = persisted {
        let detail = if !replace && io_err.kind() == std::io::ErrorKind::AlreadyExists {
            format!(
                "output file `{}` already exists (pass --replace-output to overwrite)",
                path.display()
            )
        } else {
            format!("cannot persist output file `{}`: {io_err}", path.display())
        };
        return Err(Error::new("local_io", detail));
    }
    nofy_fs::durable::sync_directory(parent).map_err(|e| {
        Error::new(
            "local_io",
            format!("cannot sync output directory `{}`: {e}", parent.display()),
        )
    })?;
    Ok(())
}

fn save(
    path: &Path,
    replace: bool,
    write: impl FnOnce(&mut std::fs::File) -> Result<()>,
) -> Result<()> {
    let parent = prepare_output_parent(path)?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|e| {
        Error::new(
            "local_io",
            format!(
                "cannot create temporary output in `{}`: {e}",
                parent.display()
            ),
        )
    })?;
    write(file.as_file_mut())?;
    persist_temp_file(file, parent, path, replace)
}

/// `package init --directory`: write the generated starter package to disk
/// (the target directory must not already exist).
pub fn persist_package_init(
    op: &str,
    directory: Option<&String>,
    output: &mut Envelope,
) -> Result<()> {
    let (true, Some(directory), false) = (op == "package.init", directory, output.is_error())
    else {
        return Ok(());
    };
    let source: Source =
        serde_json::from_value(output.data.get("source").cloned().unwrap_or(Value::Null))?;
    let path = std::path::absolute(directory)?;
    nofy_agent_project::write_directory(&path, &source, None)?;
    output.refs.insert(
        "local_directory".into(),
        Some(path.to_string_lossy().into_owned()),
    );
    Ok(())
}

pub async fn persist_output(
    engine: &Engine,
    op: &str,
    input: &Input,
    output: &Envelope,
    path: &Path,
    replace: bool,
) -> Result<()> {
    if output.is_error() {
        return save(path, replace, |f| {
            serde_json::to_writer_pretty(f, output)?;
            Ok(())
        });
    }
    if op == "project.export"
        && input.value.get("format").and_then(Value::as_str) == Some("archive")
    {
        let project_id = input
            .value
            .get("project_id")
            .and_then(Value::as_str)
            .ok_or_else(|| Error::new("local_input", "project_id missing for archive export"))?;
        return download_project_archive(engine, project_id, &output.data, path, replace).await;
    }
    save(path, replace, |f| {
        serde_json::to_writer_pretty(&mut *f, output)?;
        writeln!(f)?;
        Ok(())
    })
}

async fn download_project_archive(
    engine: &Engine,
    project_id: &str,
    first_chunk: &Value,
    path: &Path,
    replace: bool,
) -> Result<()> {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};

    let digest = first_chunk
        .get("sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::new("unsupported_protocol", "archive digest missing"))?
        .to_owned();
    let parent = prepare_output_parent(path)?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|e| {
        Error::new(
            "local_io",
            format!(
                "cannot create temporary archive in `{}`: {e}",
                parent.display()
            ),
        )
    })?;

    let mut offset = 0u64;
    let mut expected_total = None;
    let mut hash = Sha256::new();
    let mut current = first_chunk.clone();

    loop {
        let total = parse_u64_field(&current, "total")?;
        let start = parse_u64_field(&current, "offset")?;
        let next = parse_u64_field(&current, "next_offset")?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(
                current
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        Error::new("unsupported_protocol", "archive chunk bytes missing")
                    })?,
            )
            .map_err(|_| Error::new("unsupported_protocol", "archive base64 is invalid"))?;
        if start != offset
            || start.checked_add(bytes.len() as u64) != Some(next)
            || next > total
            || expected_total.is_some_and(|old| old != total)
            || current.get("sha256").and_then(Value::as_str) != Some(digest.as_str())
        {
            return Err(Error::new(
                "unsupported_protocol",
                "archive chunk continuity failed",
            ));
        }
        expected_total = Some(total);
        file.write_all(&bytes)?;
        hash.update(&bytes);
        offset = next;
        if current.get("eof").and_then(Value::as_bool) == Some(true) {
            if offset != total {
                return Err(Error::new(
                    "unsupported_protocol",
                    "archive ended before its declared total",
                ));
            }
            break;
        }
        if bytes.is_empty() {
            return Err(Error::new(
                "unsupported_protocol",
                "archive chunk made no progress",
            ));
        }
        current = engine
            .client
            .request(
                "GET",
                &["api", "v1", "projects", project_id, "export"],
                &[
                    ("format".to_owned(), "archive".to_owned()),
                    ("offset".to_owned(), offset.to_string()),
                    ("limit".to_owned(), "1048576".to_owned()),
                ],
                None,
            )
            .await?
            .value()?;
    }

    if format!("{:x}", hash.finalize()) != digest {
        return Err(Error::new(
            "unsupported_protocol",
            "archive checksum mismatch",
        ));
    }
    persist_temp_file(file, parent, path, replace)
}

fn parse_u64_field(value: &Value, key: &str) -> Result<u64> {
    match value.get(key) {
        Some(Value::Number(n)) => n.as_u64(),
        Some(Value::String(s)) => s.parse().ok(),
        _ => None,
    }
    .ok_or_else(|| Error::new("unsupported_protocol", "archive offset/total is malformed"))
}

/// Wait for a managed run to reach a terminal or human-attention state using
/// native `run.inspect` JSON (`view: "status"`).
pub async fn wait(engine: &Engine, id: &str, timeout: Duration) -> Result<(Envelope, i32)> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let envelope = engine
            .execute("run.inspect", json!({"run_id": id, "view": "status"}))
            .await;
        if envelope.is_error() {
            let code = exit_code(&envelope);
            return Ok((envelope, code));
        }
        let status = envelope
            .data
            .pointer("/execution/status")
            .and_then(Value::as_str)
            .unwrap_or("");
        let job = envelope
            .data
            .pointer("/run/status")
            .and_then(Value::as_str)
            .unwrap_or("");
        let code = match status {
            "completed" => Some(0),
            "paused" => Some(8),
            "failed" | "cancelled" | "abandoned" | "budget_exceeded" | "refused" | "truncated" => {
                Some(7)
            }
            _ if matches!(job, "cancelled" | "abandoned") => Some(7),
            _ if job == "waiting" => Some(8),
            _ => None,
        };
        if let Some(code) = code {
            return Ok((envelope, code));
        }
        if tokio::time::Instant::now() >= deadline {
            let mut err = Error::new(
                "result_unconfirmed",
                "wait deadline reached; kernel run continues under the original run ID",
            );
            err.unconfirmed = true;
            err.refs.insert("run_id".into(), Some(id.into()));
            return Ok((envelope_failed("run.inspect", err), 6));
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

pub async fn stream_run(
    engine: &Engine,
    run_id: &str,
    after: Option<&str>,
    last_event_id: Option<&str>,
    format: &str,
) -> Result<i32> {
    let mut stream = engine
        .client
        .stream_run(run_id, after, last_event_id)
        .await?;
    emit_sse_frames(&mut stream, format).await
}

pub async fn stream_workspace_changes(
    engine: &Engine,
    topics: Option<&[String]>,
    format: &str,
) -> Result<i32> {
    let mut stream = engine.client.stream_workspace_changes(topics).await?;
    emit_sse_frames(&mut stream, format).await
}

async fn emit_sse_frames(stream: &mut nofy_agent_client::SseStream, format: &str) -> Result<i32> {
    let stdout = std::io::stdout();
    let mut last_cursor = None;
    loop {
        let Some(frame) = stream.next_frame().await.map_err(|mut err| {
            err.details =
                json!({"origin":"observer_stream","last_cursor":last_cursor,"cause":err.details});
            err
        })?
        else {
            break;
        };
        let data = frame.json().map_err(|mut err| {
            err.details =
                json!({"origin":"observer_stream","last_cursor":last_cursor,"cause":err.details});
            err
        })?;
        if frame.event.as_deref() == Some("error") {
            let code = data
                .pointer("/error/code")
                .and_then(Value::as_str)
                .filter(|code| nofy_protocol::lookup_error_code(code).is_some())
                .unwrap_or("unavailable");
            let message = data
                .pointer("/error/message")
                .or_else(|| data.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("kernel event stream observation failed");
            let mut err = Error::new(code, message);
            err.details =
                json!({"origin":"observer_stream","last_cursor":last_cursor,"stream_error":data});
            return Err(err);
        }
        let mut out = stdout.lock();
        if format == "text" {
            let event = frame.event.as_deref().unwrap_or("message");
            if let Some(id) = &frame.id {
                writeln!(out, "[{event} #{id}] {}", frame.data)?;
            } else {
                writeln!(out, "[{event}] {}", frame.data)?;
            }
        } else {
            let line = json!({
                "id": frame.id,
                "event": frame.event,
                "data": data,
            });
            serde_json::to_writer(&mut out, &line)?;
            writeln!(out)?;
        }
        out.flush()?;
        if let Some(cursor) = frame.id {
            last_cursor = Some(cursor);
        }
    }
    Ok(0)
}

const EXIT_MEANING: &[(i32, &str)] = &[
    (2, "invalid input"),
    (3, "not authorized"),
    (4, "conflicts with the current state"),
    (5, "not found"),
    (
        6,
        "kernel unavailable, busy, storage fault, or the outcome of a write is unknown",
    ),
    (9, "local file error"),
    (10, "unsupported operation or protocol"),
    (130, "interrupted"),
];

pub fn exit_code(output: &Envelope) -> i32 {
    output.exit_code()
}

pub fn root_help() -> String {
    let mut text = String::from(
        "Quick start:\n  nofy describe                      discover kernel protocol, scopes, and visible operations\n  nofy schema --operation run.start  inspect full JSON Schema for an operation or factory\n  nofy contract export               export the offline nofy.kernel contract and MCP metrics\n  nofy mcp                           run the slim MCP server over stdio or Streamable HTTP\n  nofy stream run <RUN_ID>           stream live runtime events over SSE\n\nEvery operation prints one unified JSON envelope on stdout ({protocol, operation, status, data, error?, refs, next_cursor?}).\n\nExit codes:\n  0    ok\n",
    );
    let mut other_listed = false;
    for (status, meaning) in EXIT_MEANING {
        if *status > 7 && !other_listed {
            text.push_str(
                "  7    any other kernel error, or --wait ended failed, cancelled or out of budget\n",
            );
            text.push_str(
                "  8    --wait stopped at a state that needs you: approval, human input, or recovery\n",
            );
            other_listed = true;
        }
        let codes: Vec<&str> = ERROR_CODES
            .iter()
            .filter(|entry| entry.exit_code == *status)
            .map(|entry| entry.code)
            .collect();
        text.push_str(&format!("  {status:<4} {meaning} ({})\n", codes.join(", ")));
    }
    text.push_str(
        "\nAfter exit 6 with result_unconfirmed, inspect the original refs (including idempotency_key) before retrying.",
    );
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(code: &str) -> Envelope {
        envelope_failed("describe", Error::new(code, "x"))
    }

    #[test]
    fn exit_codes_follow_the_contract_and_default_to_seven() {
        for entry in ERROR_CODES.iter() {
            assert_eq!(
                exit_code(&failed(entry.code)),
                entry.exit_code,
                "{}",
                entry.code
            );
        }
        assert_eq!(exit_code(&failed("something_new")), 7);
    }

    #[test]
    fn no_error_code_has_two_exit_statuses() {
        let mut seen = std::collections::BTreeSet::new();
        for entry in ERROR_CODES.iter() {
            assert!(seen.insert(entry.code), "{} is listed twice", entry.code);
        }
    }

    #[test]
    fn the_help_text_lists_every_exit_status() {
        let help = root_help();
        for (status, meaning) in EXIT_MEANING {
            assert!(help.contains(meaning), "help is missing exit {status}");
        }
        assert!(help.contains("any other kernel error"));
        assert!(help.contains("needs you"), "exit 8 (--wait) must be listed");
    }

    #[test]
    fn atomic_save_enforces_noclobber_replace_cleanup_and_path_validation() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("result.json");

        save(&target, false, |f| {
            f.write_all(b"first")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"first");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let err = save(&target, false, |f| {
            f.write_all(b"second")?;
            Ok(())
        })
        .unwrap_err();
        assert_eq!(err.code, "local_io");
        assert!(err.message.contains("--replace-output"), "{}", err.message);
        assert_eq!(std::fs::read(&target).unwrap(), b"first");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let aborted = save(&target, true, |f| {
            f.write_all(b"partial")?;
            Err(Error::new("local_io", "simulated write failure"))
        })
        .unwrap_err();
        assert_eq!(aborted.code, "local_io");
        assert_eq!(std::fs::read(&target).unwrap(), b"first");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        save(&target, true, |f| {
            f.write_all(b"replaced")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"replaced");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        let empty_err = save(Path::new(""), false, |_| Ok(())).unwrap_err();
        assert_eq!(empty_err.code, "local_input");
        let missing_parent = dir.path().join("no-such-dir").join("out.json");
        let parent_err = save(&missing_parent, false, |_| Ok(())).unwrap_err();
        assert_eq!(parent_err.code, "local_io");
    }

    #[test]
    fn every_exit_status_the_contract_assigns_has_a_meaning_in_the_help() {
        let help = root_help();
        for entry in ERROR_CODES.iter() {
            assert!(
                EXIT_MEANING
                    .iter()
                    .any(|(status, _)| *status == entry.exit_code),
                "`{}` exits {} but the CLI has no wording for that status",
                entry.code,
                entry.exit_code
            );
            assert!(
                help.contains(entry.code),
                "`{}` is missing from --help",
                entry.code
            );
        }
    }
}
