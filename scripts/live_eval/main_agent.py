"""Configured Omni preset builder & deployer for real local/cloud OpenAI-compatible LLMs."""
from __future__ import annotations

import ipaddress
import json
from pathlib import Path
from typing import Any
import urllib.parse

from .client import NofyHttpClient
from .daemon import DEFAULT_API_KEY_REF

def main_agent_preset_version() -> str:
    """Pin evaluation to the checked-out canonical preset registry, not a stale literal."""
    registry_path = Path(__file__).resolve().parents[2] / "presets" / "index.json"
    registry = json.loads(registry_path.read_text(encoding="utf-8"))
    default = registry["default"]
    matching = [
        entry for entry in registry["presets"]
        if entry["id"] == "main-agent" and entry["version"] == default["version"]
    ]
    if default["id"] != "main-agent" or len(matching) != 1:
        raise ValueError("canonical Main Agent preset is not uniquely registered")
    return default["version"]


DEFAULT_PROCESS_ENV: dict[str, Any] = {
    "executable": "/usr/bin/python3",
    "prefix_args": ["-s", "-B"],
    "env": {
        "PATH": "/usr/bin:/bin",
        "LANG": "C.UTF-8",
        "PYTHONDONTWRITEBYTECODE": "1",
    },
    "paths": [
        {"path": "/usr", "execute": True},
        {"path": "/lib", "execute": True},
        {"path": "/lib64", "execute": True},
        {"path": "/etc/ld.so.cache"},
    ],
}


def normalize_base_url(base_url: str) -> str:
    cleaned = base_url.strip()
    if not cleaned:
        raise ValueError("base_url must be non-empty")
    if not cleaned.endswith("/"):
        cleaned += "/"
    parsed = urllib.parse.urlparse(cleaned)
    if parsed.scheme not in ("http", "https") or not parsed.hostname:
        raise ValueError(f"invalid LLM base_url: {base_url!r}")
    return cleaned


def is_loopback_url(url: str) -> bool:
    host = (urllib.parse.urlparse(url).hostname or "").strip().lower()
    if host == "localhost":
        return True
    try:
        return ipaddress.ip_address(host).is_loopback
    except ValueError:
        return False


def is_non_loopback_private_url(url: str) -> bool:
    host = (urllib.parse.urlparse(url).hostname or "").strip().lower()
    if not host or host == "localhost":
        return False
    try:
        ip = ipaddress.ip_address(host)
        return not ip.is_loopback and (ip.is_private or ip.is_link_local)
    except ValueError:
        return False


def build_main_agent_settings(
    *,
    system_name: str,
    base_url: str,
    model: str,
    workspace_dir: Path | str | None = None,
    api_key_ref: str | None = None,
    allow_private_networks: bool | None = None,
    max_concurrency: int = 2,
    max_output_tokens: int = 12288,
    context_window: int = 262144,
    workspace_enabled: bool = True,
    command_enabled: bool = True,
    max_steps: int | None = None,
    endpoint_limits: dict[str, int] | None = None,
    budget: dict[str, Any] | None = None,
    model_retry: dict[str, Any] | None = None,
    allowed_tools: list[str] | None = None,
    child_allowed_tools: list[str] | None = None,
    compaction_keep_turns: int | None = None,
    compaction_threshold_percent: int | None = None,
    malformed_tool_call_limit: int | None = None,
    tool_argument_coercion: str | None = None,
    reasoning_effort: str | None = "low",
    cpu_seconds: int = 30,
    workspace_environment: dict[str, Any] | None = None,
    command_environment: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Build schema-valid `presets/main-agent` settings JSON (never injects unsupported schema fields)."""
    norm_url = normalize_base_url(base_url)
    parsed = urllib.parse.urlparse(norm_url)

    # Desired context/output settings are not a provider guarantee.
    # Only the operator can supply verified physical endpoint limits.
    effective_max_output = int(max_output_tokens)
    if effective_max_output <= 0:
        raise ValueError("max_output_tokens must be positive")
    conn: dict[str, Any] = {
        "base_url": norm_url,
        "models": [model],
        "max_concurrency": max(1, min(32, int(max_concurrency))),
        "timeout_ms": 120000,
        "idle_timeout_ms": 60000,
    }
    if endpoint_limits is not None:
        if set(endpoint_limits) != {"max_input_tokens", "max_output_tokens"} or any(
            type(value) is not int or value <= 0 for value in endpoint_limits.values()
        ):
            raise ValueError("endpoint_limits must be explicit positive physical maxima")
        conn["endpoint_limits"] = {model: dict(endpoint_limits)}
    if parsed.scheme == "http":
        conn["allow_insecure_http"] = True
    if allow_private_networks is not None:
        conn["allow_private_networks"] = bool(allow_private_networks)
    if api_key_ref:
        conn["api_key_ref"] = api_key_ref
    else:
        conn["header_credentials"] = {}

    model_settings: dict[str, Any] = {
        "temperature": 0,
        "max_output_tokens": effective_max_output,
    }
    if reasoning_effort:
        model_settings["reasoning_effort"] = reasoning_effort

    settings: dict[str, Any] = {
        "system_name": system_name,
        "model_protocol": "chat_completions",
        "model": model,
        "connection": conn,
        "model_settings": model_settings,
        "context_window": context_window,
        "max_steps": max_steps,
        "workspace_enabled": bool(workspace_enabled),
        "command_enabled": bool(command_enabled),
    }

    if workspace_enabled or command_enabled:
        if workspace_dir is None:
            raise ValueError("workspace_dir is required when workspace_enabled or command_enabled is true")
        settings["workspace"] = str(Path(workspace_dir).resolve())

    if workspace_enabled:
        settings["workspace_environment"] = workspace_environment or DEFAULT_PROCESS_ENV

    if command_enabled:
        settings["command_isolation"] = "namespace"
        settings["command_environment"] = command_environment or DEFAULT_PROCESS_ENV
        settings["process_namespace"] = {
            "filesystem_mode": "workspace_write",
            "writable_directories": ["WORKSPACE"],
            "cpu_seconds": cpu_seconds,
        }

    if budget is not None:
        settings["budget"] = budget
    if model_retry is not None:
        settings["model_retry"] = model_retry
    if allowed_tools is not None:
        settings["allowed_tools"] = allowed_tools
    if child_allowed_tools is not None:
        settings["child_allowed_tools"] = child_allowed_tools
    if compaction_keep_turns is not None:
        settings["compaction_keep_turns"] = compaction_keep_turns
    if compaction_threshold_percent is not None:
        settings["compaction_threshold_percent"] = compaction_threshold_percent
    if malformed_tool_call_limit is not None:
        settings["malformed_tool_call_limit"] = malformed_tool_call_limit
    if tool_argument_coercion is not None:
        settings["tool_argument_coercion"] = tool_argument_coercion

    return settings


def deploy_main_agent_project(
    client: NofyHttpClient,
    *,
    project_id: str,
    system_name: str,
    base_url: str,
    model: str,
    workspace_dir: Path | str | None,
    has_api_key: bool = False,
    api_key_ref: str = DEFAULT_API_KEY_REF,
    allow_private: bool = False,
    deploy_mode: str = "publish",
    extra_patch_ops: list[dict[str, Any]] | None = None,
    settings_overrides: dict[str, Any] | None = None,
) -> dict[str, Any]:
    """Create, patch, and publish/activate an unmodified Omni preset project targeting a real LLM.

    Preserves the full `presets/main-agent` PolicyFloor (including `effect-approval`) and passes
    `connection.allow_private_networks` directly through the native preset schema when requested.
    Returns `{project_id, system, release, generation?, revision, deploy_response}`.
    """
    norm_url = normalize_base_url(base_url)
    create_resp = client.project_create(
        project_id,
        preset="main-agent",
        extra={"preset_version": main_agent_preset_version()},
    )
    created = client.expect_ok(create_resp, f"project.create({project_id})")
    rev = str(created.get("revision", "1"))

    kwargs: dict[str, Any] = {
        "system_name": system_name,
        "base_url": norm_url,
        "model": model,
        "workspace_dir": workspace_dir,
        "api_key_ref": api_key_ref if has_api_key else None,
    }
    if allow_private and is_non_loopback_private_url(norm_url):
        kwargs["allow_private_networks"] = True
    if settings_overrides:
        kwargs.update(settings_overrides)
    settings = build_main_agent_settings(**kwargs)

    ops: list[dict[str, Any]] = [
        {
            "op": "configure",
            "agent": "main",
            "settings": settings,
        }
    ]
    if extra_patch_ops:
        ops.extend(extra_patch_ops)

    patch_resp = client.project_patch(project_id, ops, expected_revision=rev)
    patched = client.expect_ok(patch_resp, f"project.patch({project_id})")
    new_rev = str(patched.get("revision", rev))

    deploy_resp = client.release_deploy({"project_id": project_id}, mode=deploy_mode)
    deployed = client.expect_ok(deploy_resp, f"release.deploy({project_id}, mode={deploy_mode})")
    release_digest = str(
        deployed.get("release")
        or (deployed.get("publication") or {}).get("release")
        or (deployed.get("activation") or {}).get("release")
        or ""
    )
    generation = deployed.get("generation") or (deployed.get("activation") or {}).get("generation")
    return {
        "project_id": project_id,
        "system": system_name,
        "release": release_digest,
        "generation": generation,
        "revision": new_rev,
        "deploy_response": deployed,
    }
