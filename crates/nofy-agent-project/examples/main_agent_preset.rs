//! Render the Main Agent preset from single-source module packages without committing frozen blobs.
use nofy_agent_project::{
    Error, File, Result, Source, complete,
    repository::{PackageManifest, load_package_directory},
    write_directory,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const JS_MAX_SAFE_INT: u64 = 9_007_199_254_740_991;

fn conditional(parameter: &str, value: Value) -> Value {
    json!({"$when": {"parameter": parameter, "value": value}})
}

fn reference(id: &str) -> Value {
    json!({"$module": id})
}

fn selected_provider_export(export: &str) -> Value {
    json!({
        "$lookup": {
            "key": {"$setting": "/model_protocol"},
            "value": {
                "chat_completions": reference(&format!("provider.{export}")),
                "responses": reference(&format!("provider-responses.{export}")),
                "messages": reference(&format!("provider-messages.{export}"))
            }
        }
    })
}

fn selected_main_model() -> Value {
    json!({
        "$lookup": {
            "key": {"$parameter": "/main_model_slot"},
            "value": {
                "supply": reference("supply.main"),
                "chat_completions": reference("provider.model"),
                "responses": reference("provider-responses.model"),
                "messages": reference("provider-messages.model")
            }
        }
    })
}

fn selected_compaction_model() -> Value {
    json!({
        "$lookup": {
            "key": {"$parameter": "/compaction_model_slot"},
            "value": {
                "supply_backup": reference("supply.compaction_fallback"),
                "supply": reference("supply.compaction"),
                "supply_main": reference("supply.main"),
                "chat_completions": reference("provider.model"),
                "responses": reference("provider-responses.model"),
                "messages": reference("provider-messages.model")
            }
        }
    })
}

fn selected_subagent_model() -> Value {
    json!({
        "$lookup": {
            "key": {"$parameter": "/subagent_model_slot"},
            "value": {
                "supply_backup": reference("supply.subagent_fallback"),
                "supply": reference("supply.subagent"),
                "supply_main": reference("supply.main"),
                "chat_completions": reference("provider.model"),
                "responses": reference("provider-responses.model"),
                "messages": reference("provider-messages.model")
            }
        }
    })
}

fn prepare_document() -> Value {
    let mut parameters = json!({
        "use_chat_completions": {
            "$lookup": {
                "value": {"chat_completions": true, "responses": false, "messages": false},
                "key": {"$setting": "/model_protocol"}
            }
        },
        "use_responses": {
            "$lookup": {
                "value": {"chat_completions": false, "responses": true, "messages": false},
                "key": {"$setting": "/model_protocol"}
            }
        },
        "use_messages": {
            "$lookup": {
                "value": {"chat_completions": false, "responses": false, "messages": true},
                "key": {"$setting": "/model_protocol"}
            }
        },
        "chat_connection": {
            "$if": {
                "condition": {"$parameter": "/use_chat_completions"},
                "then": {"$setting": "/connection"},
                "else": null
            }
        },
        "chat_model": {
            "$if": {
                "condition": {"$parameter": "/use_chat_completions"},
                "then": {"$setting": "/model"},
                "else": null
            }
        },
        "responses_connection": {
            "$if": {
                "condition": {"$parameter": "/use_responses"},
                "then": {"$setting": "/connection"},
                "else": null
            }
        },
        "responses_model": {
            "$if": {
                "condition": {"$parameter": "/use_responses"},
                "then": {"$setting": "/model"},
                "else": null
            }
        },
        "messages_connection": {
            "$if": {
                "condition": {"$parameter": "/use_messages"},
                "then": {"$setting": "/connection"},
                "else": null
            }
        },
        "messages_model": {
            "$if": {
                "condition": {"$parameter": "/use_messages"},
                "then": {"$setting": "/model"},
                "else": null
            }
        },
        "files_workspace": {
            "$if": {
                "condition": {"$setting": "/workspace_enabled"},
                "then": {"$setting": "/workspace"},
                "else": null
            }
        },
        "files_environment": {
            "$if": {
                "condition": {"$setting": "/workspace_enabled"},
                "then": {"$setting": "/workspace_environment"},
                "else": null
            }
        },
        "command_process_tree_enabled": {
            "$if": {
                "condition": {"$setting": "/command_enabled"},
                "then": {
                    "$lookup": {
                        "value": {"process_tree": true, "namespace": false},
                        "key": {"$setting": "/command_isolation"}
                    }
                },
                "else": false
            }
        },
        "command_namespace_enabled": {
            "$if": {
                "condition": {"$setting": "/command_enabled"},
                "then": {
                    "$lookup": {
                        "value": {"process_tree": false, "namespace": true},
                        "key": {"$setting": "/command_isolation"}
                    }
                },
                "else": false
            }
        },
        "command_workspace": {
            "$if": {
                "condition": {"$setting": "/command_enabled"},
                "then": {"$setting": "/workspace"},
                "else": null
            }
        },
        "command_environment_resolved": {
            "$if": {
                "condition": {"$setting": "/command_enabled"},
                "then": {"$setting": "/command_environment"},
                "else": null
            }
        },
        "command_process_tree": {
            "$if": {
                "condition": {"$parameter": "/command_process_tree_enabled"},
                "then": {"$setting": "/process_tree"},
                "else": null
            }
        },
        "command_process_namespace": {
            "$if": {
                "condition": {"$parameter": "/command_namespace_enabled"},
                "then": {"$coalesce": [{"$setting": "/process_namespace"}, {}]},
                "else": null
            }
        },
        "compaction_model_settings_resolved": {
            "$merge": [
                {"$coalesce": [{"stream": {"$coalesce": [{"$setting": "/model_settings/stream"}]}}, {}]},
                {"$coalesce": [{"max_output_tokens": {"$coalesce": [{"$setting": "/model_settings/max_output_tokens"}]}}, {}]},
                {"$coalesce": [{"temperature": {"$coalesce": [{"$setting": "/model_settings/temperature"}]}}, {}]},
                {"$coalesce": [{"top_p": {"$coalesce": [{"$setting": "/model_settings/top_p"}]}}, {}]},
                {"$coalesce": [{"reasoning_effort": {"$coalesce": [{"$setting": "/model_settings/reasoning_effort"}]}}, {}]},
                {"$coalesce": [{"reasoning_summary": {"$coalesce": [{"$setting": "/model_settings/reasoning_summary"}]}}, {}]},
                {"$coalesce": [{"prompt_cache_key": {"$coalesce": [{"$setting": "/model_settings/prompt_cache_key"}]}}, {}]},
                {"$coalesce": [{"cache_prompt": {"$coalesce": [{"$setting": "/model_settings/cache_prompt"}]}}, {}]},
                {"$coalesce": [{"$setting": "/compaction_model_settings"}, {}]}
            ]
        }
    });
    let supply = json!({
        "supply_enabled": {
            "$coalesce": [{"$setting": "/model_supply/enabled"}, false]
        },
        "supply_backup_enabled": {
            "$if": {
                "condition": {"$parameter": "/supply_enabled"},
                "then": {"$coalesce": [{"$setting": "/model_supply/backup_enabled"}, false]},
                "else": false
            }
        },
        "supply_backup_model": {
            "$if": {
                "condition": {"$parameter": "/supply_backup_enabled"},
                "then": {"$coalesce": [{"$setting": "/model_supply/backup_model"}, null]},
                "else": null
            }
        },
        "supply_backup_connection_enabled": {
            "$if": {
                "condition": {"$parameter": "/supply_backup_enabled"},
                "then": {"$coalesce": [{"$setting": "/model_supply/backup_connection_enabled"}, false]},
                "else": false
            }
        },
        "supply_backup_connection": {
            "$if": {
                "condition": {"$parameter": "/supply_backup_connection_enabled"},
                "then": {"$coalesce": [{"$setting": "/model_supply/backup_connection"}, null]},
                "else": null
            }
        },
        "supply_fallback_statuses": {
            "$coalesce": [{"$setting": "/model_supply/fallback_statuses"}, [429, 500, 502, 503, 504]]
        },
        "supply_fallback_codes": {
            "$coalesce": [
                {"$setting": "/model_supply/fallback_codes"},
                ["rate_limit_exceeded", "overloaded", "server_error", "timeout", "transport", "provider_unavailable"]
            ]
        },
        "supply_failover_on_retryable": {
            "$coalesce": [{"$setting": "/model_supply/failover_on_retryable"}, true]
        },
        "supply_image_fallback_enabled": {
            "$if": {
                "condition": {"$parameter": "/supply_enabled"},
                "then": {"$coalesce": [{"$setting": "/model_supply/image_fallback_enabled"}, false]},
                "else": false
            }
        },
        "supply_context_fallback_enabled": {
            "$if": {
                "condition": {"$parameter": "/supply_enabled"},
                "then": {"$coalesce": [{"$setting": "/model_supply/context_fallback_enabled"}, false]},
                "else": false
            }
        },
        "supply_context_fallback_keep_turns": {
            "$coalesce": [{"$setting": "/model_supply/context_fallback_keep_turns"}, 2]
        },
        "supply_compaction_enabled": {
            "$if": {
                "condition": {"$parameter": "/supply_enabled"},
                "then": {"$coalesce": [{"$setting": "/model_supply/compaction_enabled"}, false]},
                "else": false
            }
        },
        "supply_compaction_model": {
            "$if": {
                "condition": {"$parameter": "/supply_compaction_enabled"},
                "then": {"$coalesce": [{"$setting": "/model_supply/compaction_model"}, null]},
                "else": null
            }
        },
        "supply_compaction_with_backup": {
            "$if": {
                "condition": {"$parameter": "/supply_compaction_enabled"},
                "then": {"$parameter": "/supply_backup_enabled"},
                "else": false
            }
        },
        "supply_subagent_enabled": {
            "$if": {
                "condition": {"$parameter": "/supply_enabled"},
                "then": {"$coalesce": [{"$setting": "/model_supply/subagent_enabled"}, false]},
                "else": false
            }
        },
        "supply_subagent_model": {
            "$if": {
                "condition": {"$parameter": "/supply_subagent_enabled"},
                "then": {"$coalesce": [{"$setting": "/model_supply/subagent_model"}, null]},
                "else": null
            }
        },
        "supply_subagent_with_backup": {
            "$if": {
                "condition": {"$parameter": "/supply_subagent_enabled"},
                "then": {"$parameter": "/supply_backup_enabled"},
                "else": false
            }
        },
        "supply_vision_enabled": {
            "$if": {
                "condition": {"$parameter": "/supply_enabled"},
                "then": {"$coalesce": [{"$setting": "/model_supply/vision_enabled"}, false]},
                "else": false
            }
        },
        "supply_vision_model": {
            "$if": {
                "condition": {"$parameter": "/supply_vision_enabled"},
                "then": {"$coalesce": [{"$setting": "/model_supply/vision_model"}, null]},
                "else": null
            }
        },
        "supply_vision_with_backup": {
            "$if": {
                "condition": {"$parameter": "/supply_vision_enabled"},
                "then": {"$parameter": "/supply_backup_enabled"},
                "else": false
            }
        },
        "supply_structured_enabled": {
            "$if": {
                "condition": {"$parameter": "/supply_enabled"},
                "then": {"$coalesce": [{"$setting": "/model_supply/structured_enabled"}, false]},
                "else": false
            }
        },
        "supply_structured_model": {
            "$if": {
                "condition": {"$parameter": "/supply_structured_enabled"},
                "then": {"$coalesce": [{"$setting": "/model_supply/structured_model"}, null]},
                "else": null
            }
        },
        "supply_structured_with_backup": {
            "$if": {
                "condition": {"$parameter": "/supply_structured_enabled"},
                "then": {"$parameter": "/supply_backup_enabled"},
                "else": false
            }
        },
        "main_model_slot": {
            "$if": {
                "condition": {"$parameter": "/supply_enabled"},
                "then": "supply",
                "else": {"$setting": "/model_protocol"}
            }
        },
        "compaction_model_slot": {
            "$if": {
                "condition": {"$parameter": "/supply_compaction_with_backup"},
                "then": "supply_backup",
                "else": {
                    "$if": {
                        "condition": {"$parameter": "/supply_compaction_enabled"},
                        "then": "supply",
                        "else": {
                            "$if": {
                                "condition": {"$parameter": "/supply_enabled"},
                                "then": "supply_main",
                                "else": {"$setting": "/model_protocol"}
                            }
                        }
                    }
                }
            }
        },
        "subagent_model_slot": {
            "$if": {
                "condition": {"$parameter": "/supply_subagent_with_backup"},
                "then": "supply_backup",
                "else": {
                    "$if": {
                        "condition": {"$parameter": "/supply_subagent_enabled"},
                        "then": "supply",
                        "else": {
                            "$if": {
                                "condition": {"$parameter": "/supply_enabled"},
                                "then": "supply_main",
                                "else": {"$setting": "/model_protocol"}
                            }
                        }
                    }
                }
            }
        }
    });
    if let (Some(dst), Some(src)) = (parameters.as_object_mut(), supply.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    json!({"parameters": parameters})
}

fn import_package(
    module_imports: &mut Value,
    modules_dir: &Path,
    relative_path: &str,
    alias: &str,
    parameters: Value,
    bindings: Value,
) -> Result<()> {
    let package = load_package_directory(&modules_dir.join(relative_path))?;
    let digest = package.digest()?;
    let manifest = PackageManifest::from_source(&package)?;
    let factories = manifest.factories()?;
    module_imports[alias] = json!({
        "repository": "nofy",
        "name": manifest.name,
        "version": manifest.version,
        "digest": digest,
        "bindings": bindings,
        "parameters": parameters,
        "exports": manifest.exports,
        "factories": factories
    });
    Ok(())
}

fn connection_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "description": "Explicit provider endpoint, model allow-list and credential references. Never put credential values here.",
        "required": ["base_url", "models"],
        "properties": {
            "base_url": {
                "type": "string",
                "minLength": 1,
                "maxLength": 4096,
                "description": "Canonical provider API base URL ending in '/', e.g. https://api.example.invalid/v1/."
            },
            "models": {
                "type": "array",
                "minItems": 1,
                "maxItems": 1024,
                "uniqueItems": true,
                "items": {"type": "string", "minLength": 1, "maxLength": 256},
                "description": "Explicit model IDs admitted on this connection."
            },
            "headers": {
                "type": "object",
                "maxProperties": 64,
                "propertyNames": {"maxLength": 256},
                "additionalProperties": {"type": "string", "maxLength": 8192},
                "description": "Non-secret static HTTP headers sent with each request."
            },
            "query": {
                "type": "object",
                "maxProperties": 64,
                "propertyNames": {"maxLength": 256},
                "additionalProperties": {"type": "string", "maxLength": 8192},
                "description": "Non-secret static query parameters."
            },
            "header_credentials": {
                "type": "object",
                "maxProperties": 64,
                "propertyNames": {"maxLength": 256},
                "additionalProperties": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["reference"],
                    "properties": {
                        "reference": {
                            "type": "string",
                            "pattern": "^[A-Za-z0-9_]{1,128}$",
                            "description": "Logical credential reference resolved by the Host credential provider."
                        },
                        "prefix": {
                            "type": "string",
                            "maxLength": 64,
                            "description": "Optional header value prefix such as 'Bearer '."
                        }
                    }
                },
                "description": "Map of header name to logical credential reference (never raw secrets)."
            },
            "api_key_ref": {
                "anyOf": [
                    {"type": "string", "pattern": "^[A-Za-z0-9_]{1,128}$"},
                    {"type": "null"}
                ],
                "description": "Optional Bearer credential reference shorthand resolved by the Host credential provider (never raw secrets)."
            },
            "tls": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "system_roots": {"type": "boolean"},
                    "roots_pem": {
                        "type": "array",
                        "maxItems": 32,
                        "items": {"type": "string", "maxLength": 1048576}
                    },
                    "identity_ref": {
                        "anyOf": [
                            {"type": "string", "pattern": "^[A-Za-z0-9_]{1,128}$"},
                            {"type": "null"}
                        ]
                    }
                },
                "description": "Optional TLS trust roots and client identity reference."
            },
            "proxy_url": {
                "type": ["string", "null"],
                "maxLength": 4096,
                "description": "Optional HTTP/HTTPS proxy URL."
            },
            "allow_insecure_http": {
                "type": "boolean",
                "description": "Explicit opt-in for non-HTTPS endpoints (e.g. loopback local models)."
            },
            "allow_private_networks": {
                "type": "boolean",
                "description": "Explicit opt-in to allow private/link-local (RFC1918/LAN) endpoints and proxies; disabled by default to enforce SSRF protection."
            },
            "timeout_ms": {
                "type": "integer", "minimum": 1, "maximum": 86400000,
                "description": "Optional total model-operation deadline in milliseconds. Omit for no total deadline."
            },
            "connect_timeout_ms": {
                "type": "integer", "minimum": 1, "maximum": 86400000,
                "description": "Connection establishment timeout (default 15000 ms)."
            },
            "headers_timeout_ms": {
                "type": "integer", "minimum": 1, "maximum": 86400000,
                "description": "Request send and response-header deadline (default 300000 ms)."
            },
            "first_body_timeout_ms": {
                "type": "integer", "minimum": 1, "maximum": 86400000,
                "description": "First response bytes timeout; defaults to the stream idle timeout."
            },
            "idle_timeout_ms": {
                "type": "integer", "minimum": 1, "maximum": 86400000,
                "description": "Network read idle timeout (default 300000 ms). Valid keepalive bytes count as transport activity."
            },
            "max_concurrency": {
                "type": "integer",
                "minimum": 1,
                "maximum": 32,
                "description": "Maximum concurrent requests on this connection."
            },
            "endpoint_image_input": {
                "type": "object", "maxProperties": 1024,
                "additionalProperties": {"type": "boolean"},
                "description": "Optional trusted per-model image support declaration. Omit if not known; never inferred from model name."
            },
            "endpoint_limits": {
                "type": "object",
                "maxProperties": 1024,
                "additionalProperties": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["max_input_tokens", "max_output_tokens"],
                    "properties": {
                        "max_input_tokens": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": JS_MAX_SAFE_INT
                        },
                        "max_output_tokens": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": JS_MAX_SAFE_INT
                        }
                    }
                },
                "description": "Optional trusted endpoint-enforced per-model token maxima across the deployed protocol and modes; not requested caps or estimates."
            }
        }
    })
}

fn process_local_schema(description: &str) -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "description": description,
        "required": ["executable", "paths"],
        "properties": {
            "executable": {
                "type": "string",
                "minLength": 1,
                "maxLength": 4096,
                "description": "Normalized absolute path to the interpreter executable (e.g. /usr/bin/python3)."
            },
            "prefix_args": {
                "type": "array",
                "maxItems": 32,
                "items": {"type": "string", "maxLength": 4096},
                "description": "Optional interpreter flags prepended before the tool entrypoint."
            },
            "env": {
                "type": "object",
                "maxProperties": 32,
                "additionalProperties": {"type": "string"},
                "description": "Explicit environment variables passed to the tool process."
            },
            "paths": {
                "type": "array",
                "minItems": 1,
                "maxItems": 32,
                "description": "Non-overlapping read-only host dependency paths; executable must reside under an execute:true path.",
                "items": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["path"],
                    "properties": {
                        "path": {"type": "string", "minLength": 1, "maxLength": 4096},
                        "execute": {"type": "boolean"}
                    }
                }
            }
        }
    })
}

fn process_tree_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "description": "Delegated Linux cgroup v2 process-tree limits for resource.process_sandbox.",
        "required": ["cgroup_root"],
        "properties": {
            "cgroup_root": {
                "type": "string",
                "minLength": 1,
                "maxLength": 4096,
                "description": "Explicit canonical cgroup v2 delegation root path under /sys/fs/cgroup/."
            },
            "limits": {
                "type": "object",
                "additionalProperties": false,
                "description": "Aggregate cgroup quotas for the command process tree.",
                "properties": {
                    "max_processes": {"type": "integer", "minimum": 4, "maximum": 512},
                    "max_memory_bytes": {"type": "integer", "minimum": 67108864, "maximum": 8589934592u64},
                    "cpu_percent": {"type": "integer", "minimum": 1, "maximum": 800}
                }
            }
        }
    })
}

fn process_namespace_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "default": {},
        "description": "Per-process namespace isolation limits for resource.process_sandbox (used when command_isolation is 'namespace').",
        "properties": {
            "filesystem_mode": {
                "enum": ["read_only", "workspace_write", "full_access"],
                "default": "full_access",
                "description": "Guest filesystem write visibility."
            },
            "writable_directories": {
                "type": "array",
                "maxItems": 8,
                "uniqueItems": true,
                "items": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 32,
                    "pattern": "^[A-Z][A-Z0-9_]*$"
                },
                "description": "Directory aliases permitted for writing."
            },
            "network_proxy": {
                "anyOf": [
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["allowed"],
                        "properties": {
                            "allowed": {
                                "type": "array",
                                "minItems": 1,
                                "maxItems": 64,
                                "items": {
                                    "type": "object",
                                    "additionalProperties": false,
                                    "required": ["host", "ports"],
                                    "properties": {
                                        "host": {"type": "string", "minLength": 1, "maxLength": 253},
                                        "ports": {
                                            "type": "array",
                                            "uniqueItems": true,
                                            "minItems": 1,
                                            "maxItems": 64,
                                            "items": {"type": "integer", "minimum": 1, "maximum": 65535}
                                        },
                                        "allow_private": {"type": "boolean"}
                                    }
                                }
                            },
                            "max_connections": {"type": "integer", "minimum": 1, "maximum": 32},
                            "max_bytes_per_connection": {"type": "integer", "minimum": 1024, "maximum": 1073741824},
                            "idle_timeout_ms": {"type": "integer", "minimum": 100, "maximum": 120000}
                        }
                    },
                    {"type": "null"}
                ],
                "description": "Optional allowlisted outbound HTTP/CONNECT proxy broker configuration; null denies network."
            },
            "cpu_seconds": {"type": "integer", "minimum": 1, "maximum": 600},
            "address_space_bytes": {"type": "integer", "minimum": 67108864, "maximum": 17179869184u64}
        }
    })
}

fn base_settings_schema() -> Value {
    let u32_or_null = json!({"type": ["integer", "null"], "minimum": 0, "maximum": 4294967295u64});
    let safe_int_or_null =
        json!({"type": ["integer", "null"], "minimum": 0, "maximum": JS_MAX_SAFE_INT});
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "allowed_tools": {
                "type": "array",
                "minItems": 1,
                "maxItems": 128,
                "uniqueItems": true,
                "items": {"type": "string", "minLength": 1, "maxLength": 128},
                "description": "Root allow-list inherited by descendants. Adding a tool does not automatically authorize it.",
                "default": [
                    "task",
                    "agent_messages",
                    "context_evidence",
                    "task_experience",
                    "ask_user",
                    "workflow_execute",
                    "workflow_agent",
                    "assemble",
                    "read_file",
                    "write_file",
                    "edit_file",
                    "make_directory",
                    "list_files",
                    "search_files",
                    "run_command",
                    "nofy_schema",
                    "nofy_run_list",
                    "nofy_run_inspect",
                    "nofy_run_start",
                    "nofy_run_wait",
                    "nofy_run_input",
                    "nofy_run_control",
                    "nofy_package_list",
                    "nofy_package_init"
                ]
            },
            "assembly_max_steps": {"type": ["integer", "null"], "minimum": 1, "maximum": 256, "default": null, "description": "Optional explicit local step limit; null imposes no fixed step limit."},
            "budget": {
                "type": "object",
                "additionalProperties": false,
                "description": "Optional explicit shared execution ceilings; an empty object meters usage without fixed business quotas.",
                "default": {},
                "properties": {
                    "max_active_children": u32_or_null,
                    "max_child_calls": safe_int_or_null,
                    "max_concurrent_operations": u32_or_null,
                    "max_depth": u32_or_null,
                    "max_duration_ms": safe_int_or_null,
                    "max_input_tokens": safe_int_or_null,
                    "max_model_calls": safe_int_or_null,
                    "max_output_tokens": safe_int_or_null,
                    "max_steps": safe_int_or_null,
                    "max_tool_calls": safe_int_or_null,
                    "max_total_tokens": safe_int_or_null
                }
            },
            "child_allowed_tools": {
                "type": "array",
                "minItems": 1,
                "maxItems": 128,
                "uniqueItems": true,
                "items": {"type": "string", "minLength": 1, "maxLength": 128},
                "description": "Additional child restriction, intersected with the root floor. Nonempty by design; the underlying skill API treats an empty list as unrestricted.",
                "default": ["agent_messages"]
            },
            "child_max_steps": {"type": ["integer", "null"], "minimum": 1, "maximum": 4096, "default": null, "description": "Optional explicit local step limit; null imposes no fixed step limit."},
            "max_nodes": {"type": "integer", "minimum": 1, "maximum": 128, "default": 64},
            "max_steps": {"type": ["integer", "null"], "minimum": 1, "maximum": 4096, "default": null, "description": "Optional explicit local step limit; null imposes no fixed step limit."},
            "model": {"type": "string", "minLength": 1, "description": "A model admitted by connection.models."},
            "model_retry": {
                "anyOf": [
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "max_attempts": {"type": "integer", "minimum": 1, "maximum": 5},
                            "base_delay_ms": {"type": "integer", "minimum": 0, "maximum": 60000},
                            "max_delay_ms": {"type": "integer", "minimum": 0, "maximum": 60000}
                        }
                    },
                    {"type": "null"}
                ],
                "default": null,
                "description": "Optional explicit legacy attempt cap; null uses the installed recovery window without a fixed attempt count."
            },
            "model_settings": {"type": "object", "default": {}},
            "sdk_operations": {
                "type":"array","minItems":1,"maxItems":32,"uniqueItems":true,
                "items":{"type":"string","minLength":1,"maxLength":128},
                "description":"Explicit trusted in-process SDK operation grant. Add matching tool names to allowed_tools.",
                "default":["schema","run.list","run.inspect","run.start","run.wait","run.input","run.control","package.list","package.init"]
            },
            "sdk_build_targets": {
                "type":"array","maxItems":32,"default":[],
                "description":"Explicit project/system and factory/content-pin grants; optionally reference a host-owned evaluation_profile.",
                "items":{"type":"object","required":["project_id","system"],"additionalProperties":false,"properties":{
                    "project_id":{"type":"string","minLength":1},"system":{"type":"string","minLength":1},
                    "evaluation_profile":{"type":"string","minLength":1},
                    "mutable_factories":{"type":"array","items":{"type":"string"}},
                    "pinned_module_digests":{"type":"array","items":{"type":"string","pattern":"^[0-9a-f]{64}$"}},
                    "structure": nofy_protocol::StructuralBuildGrant::schema(),
                    "required_policies":{"type":"array","items":{"type":"object"}},
                    "required_governance":{"type":"array","items":{"type":"object"}}
                }}
            },
            "system_name": {"type": "string", "minLength": 1, "default": "main-agent"}
        }
    })
}

fn main() -> Result<()> {
    let output = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .ok_or_else(|| Error::new("local_input", "an output directory is required"))?;
    let modules_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../modules");
    let mut source = Source {
        files: BTreeMap::new(),
        declaration: "project.json".into(),
        settings_json: None,
    };
    source.put_json(
        "project.json",
        &json!({
            "format": "nofy.project/v1",
            "declaration": "preset.json",
            "prepare": "prepare.json",
            "settings": "settings.json",
            "settings_schema": "settings.schema.json"
        }),
    )?;
    source.put_json("settings.json", &json!({}))?;

    let main_model_ref = selected_main_model();
    let compaction_model_ref = selected_compaction_model();
    let subagent_model_ref = selected_subagent_model();
    let mut preset = json!({
        "format": "nofy.preset/v1",
        "system": {
            "schema_version": 1,
            "name": {"$parameter": "/system_name"},
            "required_policies": [reference("guardrails.floor"), reference("effect-approval")],
            "required_governance": [reference("guardrails.quota")],
            "module_imports": {},
            "modules": [
                {
                    "reference": reference("child-tools"),
                    "factory": "tool.compose",
                    "config": {"packs": ["messages"]},
                    "dependencies": {"messages": reference("coordination.messages")}
                },
                {
                    "reference": reference("main-tools"),
                    "factory": "tool.compose",
                    "config": {"packs": ["messages", "human", "delegate", "assembly"]},
                    "dependencies": {
                        "messages": reference("coordination.messages"),
                        "human": reference("human.tool"),
                        "delegate": reference("delegate.delegate"),
                        "assembly": reference("assembly.tools")
                    }
                },
                {
                    "reference": reference("main-agent-prompt"),
                    "factory": "prompt.static",
                    "config": {"text": {"$file": "prompt.md"}}
                },
                {
                    "reference": reference("resource-status"),
                    "factory": "context.resource_status",
                    "config": {}
                },
                {
                    "reference": reference("approval"),
                    "factory": "policy.approval",
                    "config": {}
                },
                {
                    "reference": reference("effect-approval"),
                    "factory": "policy.on_tools",
                    "config": {"tools": ["write_file", "edit_file", "make_directory", "run_command"]},
                    "dependencies": {"policy": reference("approval")}
                },
                {
                    "reference": reference("kernel-sdk"),
                    "factory": "tool.kernel_sdk",
                    "config": {
                        "allow_operations": {"$parameter":"/sdk_operations"},
                        "build_targets": {"$parameter":"/sdk_build_targets"},
                        "attached_targets": ["task", "assemble", "run_command"]
                    }
                }
            ],
            "programs": {
                "main": {
                    "kind": "agent",
                    "definition": {
                        "schema_version": 1,
                        "name": "main-agent",
                        "prompt": reference("main-agent-prompt"),
                        "model": main_model_ref,
                        "tool_packs": [
                            reference("main-tools"),
                            reference("kernel-sdk"),
                            reference("compaction.evidence"),
                            reference("media-view.region"),
                            reference("experience.tools"),
                            conditional("/workspace_enabled", reference("files.file-read")),
                            conditional("/workspace_enabled", reference("files.file-write")),
                            conditional("/workspace_enabled", reference("files.file-edit")),
                            conditional("/workspace_enabled", reference("files.directory-create")),
                            conditional("/workspace_enabled", reference("files.file-list")),
                            conditional("/workspace_enabled", reference("files.file-search")),
                            conditional("/command_enabled", reference("command.command"))
                        ],
                        "bindings": [
                            conditional("/workspace_enabled", reference("files.cwd")),
                            reference("compaction.journal"),
                            reference("experience.binding")
                        ],
                        "context_policies": [reference("compaction.policy")],
                        "context_sources": [
                            conditional("/workspace_enabled", reference("files.rules")),
                            reference("resource-status")
                        ],
                        "recipe": reference("resilience.recipe"),
                        "settings": {
                            "input_delivery": {"duplex": true},
                            "scope_identity": "hashed_v2",
                            "max_steps": {"$parameter": "/max_steps"},
                            "model": {"$parameter": "/model_settings"},
                            "tool_argument_coercion": {"$parameter": "/tool_argument_coercion"},
                            "recover_confirmed_length": true,
                            "attached_tool_programs": ["run_command"]
                        }
                    }
                }
            }
        }
    });
    let system = &mut preset["system"];

    import_package(
        &mut system["module_imports"],
        &modules_dir,
        "main-agent/guardrails",
        "guardrails",
        json!({
            "allowed_tools": {"$parameter": "/allowed_tools"},
            "budget": {"$parameter": "/budget"},
            "retry": {"$parameter": "/model_retry"}
        }),
        json!({}),
    )?;
    import_package(
        &mut system["module_imports"],
        &modules_dir,
        "models/chat-completions",
        "provider",
        json!({
            "enabled": {"$parameter": "/use_chat_completions"},
            "connection": {"$parameter": "/chat_connection"},
            "model": {"$parameter": "/chat_model"}
        }),
        json!({}),
    )?;
    import_package(
        &mut system["module_imports"],
        &modules_dir,
        "main-agent/delegate",
        "delegate",
        json!({
            "child_allowed_tools": {"$parameter": "/child_allowed_tools"},
            "child_max_steps": {"$parameter": "/child_max_steps"},
            "model_settings": {"$parameter": "/model_settings"}
        }),
        json!({"model": subagent_model_ref.clone(), "tools": reference("child-tools")}),
    )?;
    import_package(
        &mut system["module_imports"],
        &modules_dir,
        "main-agent/dynamic-assembly",
        "assembly",
        json!({"max_steps": {"$parameter": "/assembly_max_steps"}, "max_nodes": {"$parameter": "/max_nodes"}}),
        json!({"model": subagent_model_ref, "tools": reference("child-tools")}),
    )?;
    import_package(
        &mut system["module_imports"],
        &modules_dir,
        "agent-foundation/agent-collaboration",
        "coordination",
        json!({}),
        json!({}),
    )?;
    import_package(
        &mut system["module_imports"],
        &modules_dir,
        "agent-foundation/ask-user",
        "human",
        json!({}),
        json!({}),
    )?;
    import_package(
        &mut system["module_imports"],
        &modules_dir,
        "agent-foundation/context-compaction",
        "compaction",
        json!({
            "context_window": {"$parameter": "/context_window"},
            "threshold_percent": {"$parameter": "/compaction_threshold_percent"},
            "keep_turns": {"$parameter": "/compaction_keep_turns"},
            "model_settings": {"$parameter": "/compaction_model_settings_resolved"}
        }),
        json!({"model": compaction_model_ref}),
    )?;
    import_package(
        &mut system["module_imports"],
        &modules_dir,
        "agent-foundation/media-view",
        "media-view",
        json!({}),
        json!({}),
    )?;
    import_package(
        &mut system["module_imports"],
        &modules_dir,
        "agent-foundation/task-experience",
        "experience",
        json!({}),
        json!({}),
    )?;
    import_package(
        &mut system["module_imports"],
        &modules_dir,
        "models/supply",
        "supply",
        json!({
            "enabled": {"$parameter": "/supply_enabled"},
            "backup_enabled": {"$parameter": "/supply_backup_enabled"},
            "backup_model": {"$parameter": "/supply_backup_model"},
            "backup_connection_enabled": {"$parameter": "/supply_backup_connection_enabled"},
            "backup_connection": {"$parameter": "/supply_backup_connection"},
            "fallback_statuses": {"$parameter": "/supply_fallback_statuses"},
            "fallback_codes": {"$parameter": "/supply_fallback_codes"},
            "failover_on_retryable": {"$parameter": "/supply_failover_on_retryable"},
            "image_fallback_enabled": {"$parameter": "/supply_image_fallback_enabled"},
            "context_fallback_enabled": {"$parameter": "/supply_context_fallback_enabled"},
            "context_fallback_keep_turns": {"$parameter": "/supply_context_fallback_keep_turns"},
            "compaction_enabled": {"$parameter": "/supply_compaction_enabled"},
            "compaction_model": {"$parameter": "/supply_compaction_model"},
            "compaction_with_backup": {"$parameter": "/supply_compaction_with_backup"},
            "subagent_enabled": {"$parameter": "/supply_subagent_enabled"},
            "subagent_model": {"$parameter": "/supply_subagent_model"},
            "subagent_with_backup": {"$parameter": "/supply_subagent_with_backup"},
            "vision_enabled": {"$parameter": "/supply_vision_enabled"},
            "vision_model": {"$parameter": "/supply_vision_model"},
            "vision_with_backup": {"$parameter": "/supply_vision_with_backup"},
            "structured_enabled": {"$parameter": "/supply_structured_enabled"},
            "structured_model": {"$parameter": "/supply_structured_model"},
            "structured_with_backup": {"$parameter": "/supply_structured_with_backup"}
        }),
        json!({
            "connection": selected_provider_export("connection"),
            "protocol": selected_provider_export("protocol"),
            "primary": selected_provider_export("model")
        }),
    )?;
    import_package(
        &mut system["module_imports"],
        &modules_dir,
        "agent-foundation/resilience",
        "resilience",
        json!({
            "max_continues": {"$parameter": "/length_max_continues"},
            "max_consecutive_malformed": {"$parameter": "/malformed_tool_call_limit"}
        }),
        json!({}),
    )?;

    for (alias, path, enabled_param, conn_param, model_param) in [
        (
            "provider-responses",
            "models/responses",
            "/use_responses",
            "/responses_connection",
            "/responses_model",
        ),
        (
            "provider-messages",
            "models/messages",
            "/use_messages",
            "/messages_connection",
            "/messages_model",
        ),
    ] {
        import_package(
            &mut system["module_imports"],
            &modules_dir,
            path,
            alias,
            json!({
                "enabled": {"$parameter": enabled_param},
                "connection": {"$parameter": conn_param},
                "model": {"$parameter": model_param}
            }),
            json!({}),
        )?;
    }

    import_package(
        &mut system["module_imports"],
        &modules_dir,
        "workspace/files",
        "files",
        json!({
            "enabled": {"$parameter": "/workspace_enabled"},
            "workspace": {"$parameter": "/files_workspace"},
            "environment": {"$parameter": "/files_environment"}
        }),
        json!({}),
    )?;

    import_package(
        &mut system["module_imports"],
        &modules_dir,
        "workspace/command",
        "command",
        json!({
            "enabled": {"$parameter": "/command_enabled"},
            "process_tree_enabled": {"$parameter": "/command_process_tree_enabled"},
            "namespace_enabled": {"$parameter": "/command_namespace_enabled"},
            "workspace": {"$parameter": "/command_workspace"},
            "environment": {"$parameter": "/command_environment_resolved"},
            "process_tree": {"$parameter": "/command_process_tree"},
            "process_namespace": {"$parameter": "/command_process_namespace"}
        }),
        json!({}),
    )?;

    let mut schema = base_settings_schema();
    let properties = schema["properties"].as_object_mut().unwrap();
    properties.insert("connection".into(), connection_schema());
    properties.insert(
        "model_protocol".into(),
        json!({
            "enum": ["chat_completions", "responses", "messages"],
            "default": "chat_completions",
            "description": "Model wire protocol package selected for the provider."
        }),
    );
    properties.insert(
        "model_supply".into(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "default": {},
            "description": "Optional multi-model LLM supply layer: ordered failover backups (same-gateway or cross-provider), role/predicate routing (compaction, subagent, vision, structured), and image/context overflow fallbacks.",
            "properties": {
                "enabled": {"type": "boolean", "default": false},
                "backup_enabled": {"type": "boolean", "default": false},
                "backup_model": {"type": ["string", "null"], "minLength": 1, "maxLength": 256, "default": null},
                "backup_connection_enabled": {"type": "boolean", "default": false},
                "backup_connection": {"anyOf": [connection_schema(), {"type": "null"}], "default": null},
                "fallback_statuses": {
                    "type": "array",
                    "maxItems": 32,
                    "items": {"type": "integer", "minimum": 400, "maximum": 599},
                    "default": [429, 500, 502, 503, 504]
                },
                "fallback_codes": {
                    "type": "array",
                    "maxItems": 32,
                    "items": {"type": "string", "minLength": 1, "maxLength": 128},
                    "default": ["rate_limit_exceeded", "overloaded", "server_error", "timeout", "transport", "provider_unavailable"]
                },
                "failover_on_retryable": {"type": "boolean", "default": true},
                "image_fallback_enabled": {"type": "boolean", "default": false},
                "context_fallback_enabled": {"type": "boolean", "default": false},
                "context_fallback_keep_turns": {"type": "integer", "minimum": 1, "maximum": 64, "default": 2},
                "compaction_enabled": {"type": "boolean", "default": false},
                "compaction_model": {"type": ["string", "null"], "minLength": 1, "maxLength": 256, "default": null},
                "subagent_enabled": {"type": "boolean", "default": false},
                "subagent_model": {"type": ["string", "null"], "minLength": 1, "maxLength": 256, "default": null},
                "vision_enabled": {"type": "boolean", "default": false},
                "vision_model": {"type": ["string", "null"], "minLength": 1, "maxLength": 256, "default": null},
                "structured_enabled": {"type": "boolean", "default": false},
                "structured_model": {"type": ["string", "null"], "minLength": 1, "maxLength": 256, "default": null}
            },
            "allOf": [
                {
                    "if": {
                        "required": ["enabled", "backup_enabled"],
                        "properties": {
                            "enabled": {"const": true},
                            "backup_enabled": {"const": true}
                        }
                    },
                    "then": {
                        "required": ["backup_model"],
                        "properties": {"backup_model": {"type": "string", "minLength": 1}}
                    }
                },
                {
                    "if": {
                        "required": ["enabled", "backup_connection_enabled"],
                        "properties": {
                            "enabled": {"const": true},
                            "backup_connection_enabled": {"const": true}
                        }
                    },
                    "then": {
                        "required": ["backup_enabled", "backup_connection"],
                        "properties": {
                            "backup_enabled": {"const": true},
                            "backup_connection": {"type": "object"}
                        }
                    }
                },
                {
                    "if": {
                        "required": ["enabled", "compaction_enabled"],
                        "properties": {
                            "enabled": {"const": true},
                            "compaction_enabled": {"const": true}
                        }
                    },
                    "then": {
                        "required": ["compaction_model"],
                        "properties": {"compaction_model": {"type": "string", "minLength": 1}}
                    }
                },
                {
                    "if": {
                        "required": ["enabled", "subagent_enabled"],
                        "properties": {
                            "enabled": {"const": true},
                            "subagent_enabled": {"const": true}
                        }
                    },
                    "then": {
                        "required": ["subagent_model"],
                        "properties": {"subagent_model": {"type": "string", "minLength": 1}}
                    }
                },
                {
                    "if": {
                        "required": ["enabled", "vision_enabled"],
                        "properties": {
                            "enabled": {"const": true},
                            "vision_enabled": {"const": true}
                        }
                    },
                    "then": {
                        "required": ["vision_model"],
                        "properties": {"vision_model": {"type": "string", "minLength": 1}}
                    }
                },
                {
                    "if": {
                        "required": ["enabled", "structured_enabled"],
                        "properties": {
                            "enabled": {"const": true},
                            "structured_enabled": {"const": true}
                        }
                    },
                    "then": {
                        "required": ["structured_model"],
                        "properties": {"structured_model": {"type": "string", "minLength": 1}}
                    }
                }
            ]
        }),
    );
    for flag in ["workspace_enabled", "command_enabled"] {
        properties.insert(flag.into(), json!({"type": "boolean", "default": false}));
    }
    properties.insert(
        "command_isolation".into(),
        json!({
            "enum": ["process_tree", "namespace"],
            "default": "process_tree",
            "description": "Command isolation backend when command_enabled is true: 'process_tree' (cgroup v2) or 'namespace' (user/PID/mount/net namespaces)."
        }),
    );
    properties.insert(
        "context_window".into(),
        json!({
            "type": "integer", "minimum": 256, "maximum": 10000000, "default": 262144,
            "description": "Context organization and compaction target, not a hard model capacity limit."
        }),
    );
    properties.insert(
        "compaction_threshold_percent".into(),
        json!({"type": "integer", "minimum": 1, "maximum": 100, "default": 75}),
    );
    properties.insert(
        "compaction_keep_turns".into(),
        json!({"type": "integer", "minimum": 0, "maximum": 64, "default": 2}),
    );
    properties.insert(
        "compaction_model_settings".into(),
        json!({
            "type": "object",
            "default": {},
            "description": "Optional model settings overrides for context compaction sampling (merged on top of compatible main model_settings and context-compaction defaults)."
        }),
    );
    properties.insert(
        "tool_argument_coercion".into(),
        json!({
            "enum": ["safe", "strict"],
            "default": "safe",
            "description": "Schema-guided tool argument normalization before rejecting validation errors: 'safe' (default) drops optional nulls and unwraps single-layer double-encoded JSON containers; 'strict' disables coercion."
        }),
    );
    properties.insert(
        "length_max_continues".into(),
        json!({
            "type": "integer",
            "minimum": 0,
            "maximum": 16,
            "default": 2,
            "description": "Maximum automatic continuation steps after length-truncated text completions via the resilience recipe."
        }),
    );
    properties.insert(
        "malformed_tool_call_limit".into(),
        json!({
            "type": "integer",
            "minimum": 0,
            "maximum": 64,
            "default": 3,
            "description": "Circuit breaker stopping a run after N consecutive malformed or schema-invalid tool calls (0 disables)."
        }),
    );
    properties.insert(
        "workspace".into(),
        json!({
            "type": "string",
            "minLength": 1,
            "maxLength": 4096,
            "description": "Absolute workspace root directory when workspace_enabled or command_enabled is true."
        }),
    );
    properties.insert(
        "workspace_environment".into(),
        process_local_schema(
            "User-provisioned local process runtime for workspace file tools matching resource.process_local.",
        ),
    );
    properties.insert(
        "command_environment".into(),
        process_local_schema(
            "User-provisioned local process runtime for confined command execution matching resource.process_local.",
        ),
    );
    properties.insert("process_tree".into(), process_tree_schema());
    properties.insert("process_namespace".into(), process_namespace_schema());
    schema["allOf"] = json!([
        {
            "if": {
                "required": ["workspace_enabled"],
                "properties": {"workspace_enabled": {"const": true}}
            },
            "then": {"required": ["workspace", "workspace_environment"]}
        },
        {
            "if": {
                "required": ["command_enabled"],
                "properties": {"command_enabled": {"const": true}}
            },
            "then": {
                "required": ["workspace", "command_environment"],
                "if": {
                    "required": ["command_isolation"],
                    "properties": {"command_isolation": {"const": "namespace"}}
                },
                "then": {},
                "else": {"required": ["process_tree"]}
            }
        }
    ]);

    source.put_json("prepare.json", &prepare_document())?;
    source.put_json("preset.json", &preset)?;
    source.put_json("settings.schema.json", &schema)?;
    source.files.insert(
        "prompt.md".into(),
        File::text(include_str!("../../../presets/main-agent/prompt.md")),
    );
    source.files.insert(
        "README.md".into(),
        File::text(include_str!("../../../presets/main-agent/README.md")),
    );
    source.files.insert(
        "文件说明.md".into(),
        File::text(include_str!("../../../presets/main-agent/文件说明.md")),
    );
    source.refresh_manifest()?;
    complete(&source)?;
    write_directory(&std::env::current_dir()?.join(output), &source, None)
}
