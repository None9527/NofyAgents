//! Fixtures that must not assume the machine looks like a Linux one.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Single-source Rhai scope program fixture used by `resource.scope_program` tests.
pub const SCOPE_PROGRAM_SOURCE: &str = r#"// Rule vocabulary and argument semantics are external to the kernel.
fn grants_for(input) {
    let grants = [];
    for name in input.rules {
        if !input.parameters.grants.contains(name) { throw "unknown scope grant"; }
        grants.push(input.parameters.grants[name]);
    }
    grants
}
fn tool_matches(grant, name) { grant.tools.contains(name) }
fn call_matches(grant, invocation, cwd) {
    if !tool_matches(grant, invocation.name) { return false; }
    if grant.contains("path") {
        let spec = grant.path;
        if !invocation.arguments.contains(spec.argument) { return false; }
        let relative = relative_path(cwd, invocation.arguments[spec.argument]);
        if relative == () || !glob_matches(spec.glob, relative) { return false; }
    }
    if grant.contains("argv_prefix") {
        let spec = grant.argv_prefix;
        if !invocation.arguments.contains(spec.argument) { return false; }
        let argv = invocation.arguments[spec.argument];
        if type_of(argv) != "array" || argv.len() < spec.prefix.len() { return false; }
        for index in 0..spec.prefix.len() {
            if argv[index] != spec.prefix[index] { return false; }
        }
    }
    true
}
fn scope(input) {
    let grants = grants_for(input);
    if input.operation.kind == "filter" {
        let allowed = [];
        for name in input.operation.names {
            for grant in grants {
                if tool_matches(grant, name) { allowed.push(name); break; }
            }
        }
        return #{kind: "filter", allowed: allowed};
    }
    for grant in grants {
        if call_matches(grant, input.operation["call"], input.cwd) {
            return #{kind: "admit", allowed: true};
        }
    }
    #{kind: "admit", allowed: false}
}
"#;

/// Single-source JSON Schema fixture for `SCOPE_PROGRAM_SOURCE` parameters.
pub const SCOPE_PARAMETERS_SCHEMA: &str = r#"{
  "type": "object",
  "additionalProperties": false,
  "required": ["grants"],
  "properties": {
    "grants": {
      "type": "object",
      "minProperties": 1,
      "maxProperties": 256,
      "propertyNames": {"minLength": 1, "maxLength": 128},
      "additionalProperties": {
        "type": "object",
        "additionalProperties": false,
        "required": ["tools"],
        "properties": {
          "tools": {
            "type": "array", "minItems": 1, "maxItems": 128, "uniqueItems": true,
            "items": {"type": "string", "minLength": 1, "maxLength": 128}
          },
          "path": {
            "type": "object", "additionalProperties": false,
            "required": ["argument", "glob"],
            "properties": {
              "argument": {"type": "string", "minLength": 1, "maxLength": 128},
              "glob": {"type": "string", "minLength": 1, "maxLength": 1024}
            }
          },
          "argv_prefix": {
            "type": "object", "additionalProperties": false,
            "required": ["argument", "prefix"],
            "properties": {
              "argument": {"type": "string", "minLength": 1, "maxLength": 128},
              "prefix": {
                "type": "array", "minItems": 1, "maxItems": 128,
                "items": {"type": "string", "maxLength": 4096}
              }
            }
          }
        }
      }
    }
  }
}
"#;

/// Build a self-contained test `SystemDocument` containing an inline Rhai tool,
/// `before_model` Rhai hook, and Chat Completions protocol loaded directly from
/// the single-source `modules/models/chat-completions/` package.
pub fn code_system_document() -> Value {
    json!({
        "schema_version": 1,
        "name": "portable-assistant",
        "modules": [
            {
                "reference": {"id": "provider", "version": "1"},
                "factory": "resource.model_connection",
                "config": {
                    "headers": {},
                    "header_credentials": {
                        "authorization": {
                            "reference": "MODEL_TOKEN",
                            "prefix": "Bearer "
                        }
                    },
                    "base_url": "http://127.0.0.1:8000/v1/",
                    "models": ["local-model"],
                    "allow_insecure_http": true
                }
            },
            {
                "reference": {"id": "model", "version": "1"},
                "factory": "model.programmed",
                "config": {"model": "local-model"},
                "dependencies": {
                    "connection": {"id": "provider", "version": "1"},
                    "protocol": {"id": "protocol", "version": "1"}
                }
            },
            {
                "reference": {"id": "prompt", "version": "1"},
                "factory": "prompt.static",
                "config": {
                    "text": "You are a helpful assistant. Answer clearly and precisely."
                }
            },
            {
                "reference": {"id": "calculate", "version": "1"},
                "factory": "tool.rhai",
                "config": {
                    "contract": {
                        "name": "calculate",
                        "input_schema": {
                            "type": "object",
                            "required": ["value"],
                            "properties": {"value": {"type": "integer"}},
                            "additionalProperties": false
                        },
                        "output_schema": {
                            "type": "object",
                            "required": ["result"],
                            "properties": {"result": {"type": "integer"}}
                        }
                    },
                    "source": "#{result: args.value * 2}"
                }
            },
            {
                "reference": {"id": "hook-code", "version": "1"},
                "factory": "tool.rhai",
                "config": {
                    "contract": {"name": "hook_method"},
                    "source": "let payload = args.payload; payload.request.messages[0].content = \"code hook one\"; #{decision: \"patch\", payload: payload}"
                }
            },
            {
                "reference": {"id": "hook-handler", "version": "1"},
                "factory": "hook.executor",
                "config": {"tool": "hook_method"},
                "dependencies": {
                    "executor": {"id": "hook-code", "version": "1"}
                }
            },
            {
                "reference": {"id": "before-model", "version": "1"},
                "factory": "hook.subscription",
                "config": {"event": "before_model"},
                "dependencies": {
                    "handler": {"id": "hook-handler", "version": "1"}
                }
            },
            {
                "reference": {"id": "protocol", "version": "1"},
                "factory": "resource.model_protocol",
                "config": {
                    "source": {
                        "kind": "artifact",
                        "entries": ["common.rhai", "chat_completions.rhai"],
                        "settings_schema": "parameters.schema.json"
                    },
                    "capabilities": {
                        "streaming": true,
                        "image_input": true,
                        "structured_output": true
                    },
                    "limits": {"max_requests": 8}
                },
                "dependencies": {
                    "artifact": {"id": "protocol-code", "version": "1"}
                }
            },
            {
                "reference": {"id": "protocol-code", "version": "1"},
                "factory": "resource.artifact",
                "config": {
                    "bundle": {
                        "schema_version": 1,
                        "files": {
                            "common.rhai": include_str!("../../../modules/models/chat-completions/common.rhai"),
                            "chat_completions.rhai": include_str!("../../../modules/models/chat-completions/chat_completions.rhai"),
                            "parameters.schema.json": include_str!("../../../modules/models/chat-completions/parameters.schema.json")
                        }
                    }
                }
            }
        ],
        "programs": {
            "chat": {
                "kind": "agent",
                "definition": {
                    "name": "assistant",
                    "model": {"id": "model", "version": "1"},
                    "prompt": {"id": "prompt", "version": "1"},
                    "tool_packs": [{"id": "calculate", "version": "1"}],
                    "hooks": [{"id": "before-model", "version": "1"}]
                }
            },
            "do_work": {
                "kind": "tool",
                "definition": {
                    "name": "code-method-program",
                    "tool_packs": [{"id": "calculate", "version": "1"}]
                },
                "call": {
                    "id": "calculate-root",
                    "name": "calculate",
                    "arguments": {"value": 7}
                }
            }
        }
    })
}

/// A temporary directory whose path is already in the canonical form the host
/// gives its own state directories (`std::fs::canonicalize`).
///
/// The operating system's temporary directory is often not canonical: on macOS it
/// is under `/var`, which is a link to `/private/var`, and on a Windows runner it
/// is a short `RUNNER~1` name. The kernel refuses a link in a state path on
/// purpose and records canonical paths in its ledgers, so a test that hands it
/// the raw temporary path fails on those machines for a reason that is the
/// fixture's, not the product's. Create the directory here, use [`path`](Self::path),
/// and the raw and canonical spellings cannot disagree.
pub struct CanonicalTempDir {
    path: PathBuf,
    // Dropping removes the directory; the canonical path names the same one.
    _directory: tempfile::TempDir,
}

impl CanonicalTempDir {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl AsRef<Path> for CanonicalTempDir {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

/// Like `tempfile::tempdir()`, with [`CanonicalTempDir::path`] canonical.
pub fn canonical_tempdir() -> std::io::Result<CanonicalTempDir> {
    let directory = tempfile::tempdir()?;
    let path = std::fs::canonicalize(directory.path())?;
    Ok(CanonicalTempDir {
        path,
        _directory: directory,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_path_is_its_own_canonical_form_and_the_directory_is_removed_on_drop() {
        let dir = canonical_tempdir().unwrap();
        let path = dir.path().to_path_buf();
        assert_eq!(std::fs::canonicalize(&path).unwrap(), path);
        assert!(path.is_dir());
        drop(dir);
        assert!(!path.exists());
    }

    /// The `/var` -> `/private/var` shape, made on any Unix machine: a temporary
    /// directory reached through a link is canonicalized past the link.
    #[cfg(unix)]
    #[test]
    fn a_temporary_directory_reached_through_a_link_is_resolved() {
        let real = tempfile::tempdir().unwrap();
        let link = real.path().join("link");
        std::os::unix::fs::symlink(real.path(), &link).unwrap();
        let canonical = std::fs::canonicalize(&link).unwrap();
        assert_ne!(canonical, link);
        assert_eq!(canonical, std::fs::canonicalize(real.path()).unwrap());
    }
}
