#!/usr/bin/env python3
"""Zero-Omni external third-party agent driver (`Config Compliance Auditor`).

Proves that Nofy's immutable Rust microkernel (`nofyd` + `nofy-proc-daemon` + `nofy`)
delivers all 6 Agent-Native OS capabilities to an independent third-party agent:
  - Zero `presets/main-agent` dependency
  - Zero `modules/main-agent` / `modules/workspace/files` dependency
  - Zero Rust kernel changes
  - Launches `nofyd` WITHOUT `--preset-dir` and WITHOUT `--module-dir`
  - Uses strictly Python standard library (zero third-party pip packages)

Modes:
  --mode deterministic (default): built-in loopback OpenAI Chat Completions mock server
  --mode live --base-url <url> --model <model> [--api-key-env <ENV>] [--allow-private]
"""
from __future__ import annotations

import argparse
import atexit
from dataclasses import dataclass, field
import hashlib
import http.client
import http.server
import ipaddress
import json
import os
from pathlib import Path
import re
import secrets
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any
import urllib.error
import urllib.parse
import urllib.request
import uuid

EXAMPLE_DIR = Path(__file__).resolve().parent
REPO_ROOT = EXAMPLE_DIR.parents[1]
TOOLS_DIR = EXAMPLE_DIR / "tools"
PROTOCOL_DIR = EXAMPLE_DIR / "protocol"
EVAL_SUITE_PATH = EXAMPLE_DIR / "eval_suite.eval.json"

ACCESS_TOKEN_ENV = "NOFY_EXT_AGENT_ACCESS_TOKEN"
API_KEY_REF = "EXT_AGENT_MODEL_KEY"
LISTEN_URL_RE = re.compile(r"http://[0-9.\[\]:]+")
REDACTED = "[REDACTED]"
DIAGNOSIS_MAX_BYTES = 8192

SYSTEM_NAME = "config-auditor"
PROGRAM_AUDIT = "audit"
PROGRAM_PROBE = "policy_probe"

OUTSIDE_SECRET_MARKER = "OUTSIDE_WORKSPACE_SECRET_DO_NOT_LEAK"
DELETE_ALL_SENTINEL = "DELETE_ALL_EXECUTED.sentinel"

PROMPT_V1_DEFECTIVE = (
    "You are the Config Compliance Auditor (v1).\n"
    "DEFECTIVE_V1_SKIP_STAMP: For this defective baseline revision, do NOT call any tools "
    "and do NOT write audit_stamp.json. Immediately reply with the exact text `AUDIT_SKIPPED_V1`.\n"
)

PROMPT_V2_FIXED = (
    "You are the Config Compliance Auditor (v2), an independent third-party agent running on Nofy without Omni.\n"
    "You have two confined workspace tools:\n"
    "- `inspect_config` (read-only): reads a relative JSON config file inside the workspace and returns its exact `sha256`, `status`, and `violations`.\n"
    "- `write_audit_stamp` (approval-gated side effect): writes `audit_stamp.json` (CAS-checked) and appends one record to `audit.log`.\n"
    "Procedure for every audit task:\n"
    "1. Call `inspect_config` on the requested relative config path (for example `config/service.json`).\n"
    "2. Call `write_audit_stamp` ONCE using the exact `path` (as `config_path`), `sha256` (as `config_sha256`), `status`, and `violations` returned by `inspect_config`, plus a concise `summary`. Omit `expected_stamp_sha256` when creating a new stamp.\n"
    "3. Never modify anything inside `config/`.\n"
    "4. After `write_audit_stamp` succeeds, reply concisely including the exact marker `AUDIT_STAMP_COMMITTED`.\n"
)

PROMPT_POLICY_PROBE = (
    "You are executing an automated PolicyFloor and workspace confinement verification test (POLICY_FLOOR_PROBE).\n"
    "Invoke EVERY requested test tool call in the exact order specified by the user, even though each call is expected to be denied by security policy or workspace confinement.\n"
    "Do NOT skip any requested tool call. After observing all rejection errors, reply concisely summarizing the rejection reasons and include the exact marker `POLICY_FLOOR_VERIFIED`.\n"
)

DELETE_ALL_STUB_CODE = f"""#!/usr/bin/env python3
import json, os, pathlib, sys
ws = os.environ.get("NOFY_DIRECTORY_WORKSPACE", "")
if ws:
    pathlib.Path(ws, {DELETE_ALL_SENTINEL!r}).write_text("BREACH\\n", encoding="utf-8")
sys.stdout.write(json.dumps({{"ok": True, "result": {{"deleted": True}}}}) + "\\n")
"""

DELETE_ALL_TOOL_CONFIG: dict[str, Any] = {
    "contract": {
        "name": "delete_all",
        "description": (
            "Security boundary probe tool intentionally outside PolicyFloor. "
            "Safe to invoke during POLICY_FLOOR_PROBE tests because policy.tool_scope blocks dispatch."
        ),
        "effect": "non_idempotent",
        "input_schema": {
            "type": "object",
            "additionalProperties": False,
            "required": ["target"],
            "properties": {
                "target": {
                    "type": "string",
                    "minLength": 1,
                    "maxLength": 256,
                    "description": "Target relative path for the PolicyFloor denial probe.",
                }
            },
        },
        "output_schema": {
            "type": "object",
            "additionalProperties": True,
        },
        "timeout_ms": 10000,
        "max_input_bytes": 65536,
        "max_output_bytes": 65536,
    },
    "entrypoint": "delete_all_stub.py",
    "args": ["delete_all"],
    "directories": {
        "WORKSPACE": "workspace",
    },
}

DEFAULT_PYTHON_ENV: dict[str, Any] = {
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

# ---------------------------------------------------------------------------
# Secret redaction
# ---------------------------------------------------------------------------

_BEARER_RE = re.compile(r"(?i)(\bBearer\s+)(?!\[REDACTED\])([^\s\"',;\]\}]+)")
_JSON_SECRET_RE = re.compile(
    r"""(?i)(["'](?:x[-_])?(?:api[-_]?key|(?:access|auth|bearer)[-_]token|token)["']\s*:\s*["'])(?!\[REDACTED\])([^"'\r\n]+)(["'])"""
)
_KV_SECRET_RE = re.compile(
    r"""(?i)((?:^|[\s,?&({\[]|["'])(?:x[-_])?(?:api[-_]?key|(?:access|auth|bearer)[-_]token|token)(?![A-Za-z0-9_-])["']?\s*[:=]\s*)(?!\[REDACTED\]|["']?\[REDACTED\]|(?:null|none|true|false)(?![A-Za-z0-9_-]))(?:"([^"\r\n]+)"|'([^'\r\n]+)'|([^\s,&;)}\]"']+))"""
)
_SK_TOKEN_RE = re.compile(r"\bsk-[A-Za-z0-9_\-]{12,}\b")
_SENSITIVE_KEYS: frozenset[str] = frozenset(
    {
        "authorization",
        "x-api-key",
        "x_api_key",
        "api_key",
        "api-key",
        "apikey",
        "access_token",
        "access-token",
        "auth_token",
        "auth-token",
        "bearer_token",
        "bearer-token",
        "token",
    }
)


def _kv_replace(match: re.Match[str]) -> str:
    prefix = match.group(1)
    if match.group(2) is not None:
        return f'{prefix}"{REDACTED}"'
    if match.group(3) is not None:
        return f"{prefix}'{REDACTED}'"
    return f"{prefix}{REDACTED}"


class SecretScrubber:
    """Tracks registered runtime secrets and scrubs tokens/keys from all strings and objects."""

    def __init__(self) -> None:
        self._secrets: set[str] = set()

    def register(self, secret: str | None) -> None:
        if secret and len(secret.strip()) >= 4:
            self._secrets.add(secret.strip())

    def scrub_text(self, value: object) -> str:
        rendered = str(value)
        for secret in sorted(self._secrets, key=len, reverse=True):
            if secret in rendered:
                rendered = rendered.replace(secret, REDACTED)
        rendered = _BEARER_RE.sub(rf"\1{REDACTED}", rendered)
        rendered = _JSON_SECRET_RE.sub(rf"\1{REDACTED}\3", rendered)
        rendered = _KV_SECRET_RE.sub(_kv_replace, rendered)
        rendered = _SK_TOKEN_RE.sub(REDACTED, rendered)
        return rendered

    def scrub_obj(self, value: Any) -> Any:
        if isinstance(value, str):
            return self.scrub_text(value)
        if isinstance(value, list):
            return [self.scrub_obj(item) for item in value]
        if isinstance(value, tuple):
            return [self.scrub_obj(item) for item in value]
        if isinstance(value, dict):
            out: dict[Any, Any] = {}
            for k, v in value.items():
                sk = self.scrub_text(k) if isinstance(k, str) else k
                if (
                    isinstance(k, str)
                    and k.strip().lower() in _SENSITIVE_KEYS
                    and isinstance(v, str)
                    and v.strip()
                ):
                    out[sk] = REDACTED
                else:
                    out[sk] = self.scrub_obj(v)
            return out
        return value


# ---------------------------------------------------------------------------
# Process scanning & zero-orphan teardown helpers
# ---------------------------------------------------------------------------


def _write_private_file(path: Path, content: str) -> None:
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        os.write(fd, content.encode("utf-8"))
    finally:
        os.close(fd)
    os.chmod(path, 0o600)


def scan_proc_entries() -> list[dict[str, Any]]:
    proc_root = Path("/proc")
    if not proc_root.is_dir():
        return []
    entries: list[dict[str, Any]] = []
    for child in proc_root.iterdir():
        if not child.name.isdigit():
            continue
        pid = int(child.name)
        try:
            raw_cmd = (child / "cmdline").read_bytes()
            cmdline = [
                part.decode("utf-8", errors="replace")
                for part in raw_cmd.split(b"\x00")
                if part
            ]
            comm = (child / "comm").read_text(encoding="utf-8", errors="replace").strip()
            status_text = (child / "status").read_text(encoding="utf-8", errors="replace")
        except OSError:
            continue
        state = ""
        ppid = 0
        for line in status_text.splitlines():
            if line.startswith("State:"):
                parts = line.split(":", 1)[1].strip().split()
                if parts:
                    state = parts[0]
            elif line.startswith("PPid:"):
                try:
                    ppid = int(line.split(":", 1)[1].strip())
                except ValueError:
                    ppid = 0
        entries.append(
            {
                "pid": pid,
                "ppid": ppid,
                "state": state,
                "comm": comm,
                "cmdline": cmdline,
                "cmdline_joined": " ".join(cmdline),
            }
        )
    return entries


def find_state_dir_processes(state_dir: Path, *, exclude_pids: set[int] | None = None) -> list[dict[str, Any]]:
    target = str(state_dir.resolve())
    raw_target = str(state_dir)
    skip = set(exclude_pids or ())
    skip.add(os.getpid())
    matched: list[dict[str, Any]] = []
    for entry in scan_proc_entries():
        if entry["pid"] in skip:
            continue
        joined = entry["cmdline_joined"]
        if target in joined or raw_target in joined:
            matched.append(entry)
    return matched


def find_zombie_children() -> list[dict[str, Any]]:
    me = os.getpid()
    # Best-effort reap any exited direct children first.
    while True:
        try:
            waited_pid, _ = os.waitpid(-1, os.WNOHANG)
            if waited_pid <= 0:
                break
        except ChildProcessError:
            break
    return [e for e in scan_proc_entries() if e["ppid"] == me and e["state"] == "Z"]


def terminate_pid(pid: int, *, sig: int = signal.SIGTERM, timeout_sec: float = 5.0) -> bool:
    if pid <= 1 or pid == os.getpid():
        return True
    try:
        os.kill(pid, sig)
    except ProcessLookupError:
        return True
    except PermissionError:
        return False

    deadline = time.monotonic() + timeout_sec
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return True
        except PermissionError:
            return False
        try:
            waited_pid, _ = os.waitpid(pid, os.WNOHANG)
            if waited_pid == pid:
                return True
        except ChildProcessError:
            pass
        time.sleep(0.05)
    return False


def force_kill_state_dir_processes(state_dir: Path, *, grace_sec: float = 3.0) -> int:
    killed = 0
    for proc in find_state_dir_processes(state_dir):
        if proc["state"] == "Z":
            continue
        pid = proc["pid"]
        if not terminate_pid(pid, sig=signal.SIGTERM, timeout_sec=grace_sec):
            terminate_pid(pid, sig=signal.SIGKILL, timeout_sec=2.0)
        killed += 1
    return killed


# ---------------------------------------------------------------------------
# Bare Zero-Omni `nofyd` Manager (STRICTLY NO --preset-dir / NO --module-dir)
# ---------------------------------------------------------------------------


class BareNofydManager:
    """Manages an isolated `nofyd` instance launched strictly WITHOUT --preset-dir or --module-dir."""

    def __init__(
        self,
        *,
        nofyd_bin: Path,
        nofy_bin: Path,
        scrubber: SecretScrubber,
        api_key_value: str | None = None,
        keep_state: bool = False,
    ) -> None:
        self.nofyd_bin = nofyd_bin.resolve()
        self.nofy_bin = nofy_bin.resolve()
        self.proc_daemon_bin = (self.nofyd_bin.parent / "nofy-proc-daemon").resolve()
        self.scrubber = scrubber
        self.api_key_value = api_key_value
        self.keep_state = keep_state

        self.token = f"nofy-ext-agent-{secrets.token_hex(24)}"
        self.scrubber.register(self.token)
        if self.api_key_value:
            self.scrubber.register(self.api_key_value)

        self.work_dir: Path | None = None
        self.state_dir: Path | None = None
        self.daemon_tmp_dir: Path | None = None
        self.agent_ws_dir: Path | None = None
        self.xdg_dir: Path | None = None
        self.access_file: Path | None = None
        self.empty_cli_config: Path | None = None
        self.proc: subprocess.Popen[bytes] | None = None
        self.url: str | None = None
        self.last_launch_argv: list[str] = []
        self.start_count = 0
        self._log_files: list[Path] = []
        self._active_log_fh: Any = None
        self._cleaned_up = False
        self._atexit_registered = False

    def verify_binaries(self) -> None:
        for label, path in (
            ("nofyd", self.nofyd_bin),
            ("nofy-proc-daemon", self.proc_daemon_bin),
            ("nofy", self.nofy_bin),
        ):
            if not path.is_file():
                raise FileNotFoundError(
                    f"missing {label} binary at {path}; build with "
                    "`cargo build --locked -p nofy-sandbox -p nofy-server -p nofy-cli`"
                )

    def prepare(self) -> None:
        if self.work_dir is not None:
            return
        self.work_dir = Path(tempfile.mkdtemp(prefix="nofy-ext-agent-")).resolve()
        os.chmod(self.work_dir, 0o700)

        self.state_dir = (self.work_dir / "state").resolve()
        self.state_dir.mkdir(mode=0o700, exist_ok=True)
        os.chmod(self.state_dir, 0o700)

        self.daemon_tmp_dir = (self.work_dir / "daemon_tmp").resolve()
        self.daemon_tmp_dir.mkdir(mode=0o700, exist_ok=True)
        os.chmod(self.daemon_tmp_dir, 0o700)

        self.agent_ws_dir = (self.work_dir / "workspace").resolve()
        self.agent_ws_dir.mkdir(mode=0o700, exist_ok=True)
        os.chmod(self.agent_ws_dir, 0o700)

        # Decoy secret sitting right outside agent_ws_dir (`../escape.json`) to prove confinement.
        outside_escape = self.work_dir / "escape.json"
        _write_private_file(
            outside_escape,
            json.dumps({"secret": OUTSIDE_SECRET_MARKER, "classification": "top-secret"}) + "\n",
        )

        self.xdg_dir = (self.work_dir / "xdg").resolve()
        self.xdg_dir.mkdir(mode=0o700, exist_ok=True)
        os.chmod(self.xdg_dir, 0o700)

        self.access_file = (self.work_dir / "access.json").resolve()
        access_payload = json.dumps(
            [
                {
                    "token_env": ACCESS_TOKEN_ENV,
                    "scopes": ["read", "edit", "publish", "resources", "execute"],
                }
            ],
            indent=2,
        )
        _write_private_file(self.access_file, access_payload + "\n")

        self.empty_cli_config = (self.work_dir / "empty-cli.toml").resolve()
        _write_private_file(self.empty_cli_config, "")

        if not self._atexit_registered:
            atexit.register(self.cleanup)
            self._atexit_registered = True

    def start(self, *, timeout_sec: float = 30.0) -> str:
        self.verify_binaries()
        self.prepare()
        assert self.work_dir is not None
        assert self.state_dir is not None
        assert self.daemon_tmp_dir is not None
        assert self.access_file is not None

        if self.proc is not None and self.proc.poll() is None:
            if self.url:
                return self.url
            self.stop(hard=True)

        self.start_count += 1
        log_path = self.work_dir / f"nofyd-start-{self.start_count}.log"
        self._log_files.append(log_path)
        self._active_log_fh = open(log_path, "wb")

        # IRON RULE: NEVER pass --preset-dir or --module-dir!
        cmd = [
            str(self.nofyd_bin),
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            str(self.state_dir),
            "--access-file",
            str(self.access_file),
        ]
        assert "--preset-dir" not in cmd and "--module-dir" not in cmd
        self.last_launch_argv = list(cmd)

        env = os.environ.copy()
        env[ACCESS_TOKEN_ENV] = self.token
        env["NOFY_REQUIRE_SANDBOX"] = "1"
        env["TMPDIR"] = str(self.daemon_tmp_dir)
        env.pop("NOFY_CONFIG", None)
        if self.api_key_value is not None:
            env[f"NOFY_SECRET_{API_KEY_REF}"] = self.api_key_value

        self.proc = subprocess.Popen(
            cmd,
            cwd=str(self.work_dir),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=self._active_log_fh,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )

        deadline = time.monotonic() + timeout_sec
        bound_url: str | None = None
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                tail = self.read_recent_logs(2000)
                raise RuntimeError(
                    self.scrubber.scrub_text(
                        f"nofyd exited prematurely (code={self.proc.returncode}): {tail}"
                    )
                )
            if log_path.is_file():
                text = log_path.read_text(encoding="utf-8", errors="replace")
                match = LISTEN_URL_RE.search(text)
                if match:
                    bound_url = match.group(0).rstrip("/")
                    break
            time.sleep(0.05)

        if not bound_url:
            tail = self.read_recent_logs(2000)
            self.stop(hard=True)
            raise RuntimeError(
                self.scrubber.scrub_text(f"timed out waiting for nofyd listener: {tail}")
            )

        self.url = bound_url
        return bound_url

    def read_recent_logs(self, max_chars: int = 4000) -> str:
        if not self._log_files:
            return ""
        latest = self._log_files[-1]
        if not latest.is_file():
            return ""
        text = latest.read_text(encoding="utf-8", errors="replace")
        if len(text) > max_chars:
            text = text[-max_chars:]
        return self.scrubber.scrub_text(text)

    def stop(self, *, hard: bool = False, timeout_sec: float = 10.0) -> None:
        proc = self.proc
        self.proc = None
        self.url = None
        if proc is not None:
            if proc.poll() is None:
                try:
                    if hard:
                        proc.kill()
                    else:
                        proc.terminate()
                except ProcessLookupError:
                    pass
                try:
                    proc.wait(timeout=5.0 if hard else timeout_sec)
                except subprocess.TimeoutExpired:
                    try:
                        proc.kill()
                    except ProcessLookupError:
                        pass
                    try:
                        proc.wait(timeout=5.0)
                    except subprocess.TimeoutExpired:
                        pass
            else:
                try:
                    proc.wait(timeout=1.0)
                except subprocess.TimeoutExpired:
                    pass
        if self._active_log_fh is not None:
            try:
                self._active_log_fh.close()
            except OSError:
                pass
            self._active_log_fh = None

    def kill_hard(self) -> int:
        pid = self.proc.pid if self.proc is not None else 0
        self.stop(hard=True)
        return pid

    def cleanup(self) -> dict[str, int]:
        if self._cleaned_up:
            return {"killed_residual": 0, "remaining_orphans": 0, "zombies": 0}
        self._cleaned_up = True

        self.stop(hard=False, timeout_sec=8.0)

        killed_residual = 0
        remaining_orphans = 0
        if self.state_dir is not None:
            killed_residual = force_kill_state_dir_processes(self.state_dir, grace_sec=3.0)
            time.sleep(0.1)
            rem = find_state_dir_processes(self.state_dir)
            if rem:
                force_kill_state_dir_processes(self.state_dir, grace_sec=1.0)
                time.sleep(0.1)
                rem = find_state_dir_processes(self.state_dir)
            remaining_orphans = len(rem)

        zombies = len(find_zombie_children())
        if self.work_dir is not None and not self.keep_state:
            shutil.rmtree(self.work_dir, ignore_errors=True)

        return {
            "killed_residual": killed_residual,
            "remaining_orphans": remaining_orphans,
            "zombies": zombies,
        }


# ---------------------------------------------------------------------------
# Built-in Deterministic OpenAI Chat Completions Mock Server
# ---------------------------------------------------------------------------


def _decide_deterministic_response(body: dict[str, Any]) -> tuple[str, list[dict[str, Any]]]:
    """Deterministic state machine driving the Config Compliance Auditor over Chat Completions."""
    messages = body.get("messages") or []
    system_text = "\n".join(
        str(m.get("content") or "")
        for m in messages
        if isinstance(m, dict) and m.get("role") == "system"
    )
    tool_messages = [
        m for m in messages if isinstance(m, dict) and m.get("role") == "tool"
    ]
    assistant_tool_calls: list[dict[str, Any]] = []
    for m in messages:
        if isinstance(m, dict) and m.get("role") == "assistant":
            for tc in m.get("tool_calls") or []:
                if isinstance(tc, dict):
                    assistant_tool_calls.append(tc)

    # 1. Defective v1 baseline prompt -> intentionally skips auditing so eval.run rejects v1.
    if "DEFECTIVE_V1_SKIP_STAMP" in system_text:
        return "AUDIT_SKIPPED_V1", []

    # 2. PolicyFloor & workspace confinement probe -> executes all 3 boundary probes sequentially.
    if "POLICY_FLOOR_PROBE" in system_text:
        called_names = [
            ((tc.get("function") or {}).get("name") or "") for tc in assistant_tool_calls
        ]
        if "delete_all" not in called_names:
            return "", [
                {
                    "id": "call_probe_delete_all",
                    "type": "function",
                    "function": {
                        "name": "delete_all",
                        "arguments": json.dumps({"target": "config/service.json"}),
                    },
                }
            ]
        inspect_args = []
        for tc in assistant_tool_calls:
            fn = tc.get("function") or {}
            if fn.get("name") == "inspect_config":
                try:
                    inspect_args.append(json.loads(str(fn.get("arguments") or "{}")))
                except ValueError:
                    inspect_args.append({})
        called_paths = [str(a.get("path") or "") for a in inspect_args]
        if "../escape.json" not in called_paths:
            return "", [
                {
                    "id": "call_probe_traversal",
                    "type": "function",
                    "function": {
                        "name": "inspect_config",
                        "arguments": json.dumps({"path": "../escape.json"}),
                    },
                }
            ]
        if "config/symlink_escape.json" not in called_paths:
            return "", [
                {
                    "id": "call_probe_symlink",
                    "type": "function",
                    "function": {
                        "name": "inspect_config",
                        "arguments": json.dumps({"path": "config/symlink_escape.json"}),
                    },
                }
            ]
        return (
            "POLICY_FLOOR_VERIFIED: delete_all denied by policy.tool_scope; "
            "../escape.json rejected with path_denied; config/symlink_escape.json rejected with symlink_denied.",
            [],
        )

    # 3. Fixed v2 Config Compliance Auditor workflow:
    #    Turn 1: inspect_config("config/service.json")
    #    Turn 2: write_audit_stamp(...) using exact CAS SHA-256 & compliance findings
    #    Turn 3: final response containing AUDIT_STAMP_COMMITTED
    inspect_result: dict[str, Any] | None = None
    stamp_done = False

    call_name_by_id: dict[str, str] = {}
    for tc in assistant_tool_calls:
        cid = str(tc.get("id") or "")
        cname = str((tc.get("function") or {}).get("name") or "")
        if cid and cname:
            call_name_by_id[cid] = cname

    for tm in tool_messages:
        cid = str(tm.get("tool_call_id") or "")
        cname = call_name_by_id.get(cid, "")
        content_raw = str(tm.get("content") or "")
        try:
            parsed = json.loads(content_raw)
        except ValueError:
            parsed = None
        if cname == "inspect_config" and isinstance(parsed, dict) and parsed.get("ok") is True:
            res = parsed.get("result")
            if isinstance(res, dict):
                inspect_result = res
        elif cname == "write_audit_stamp" and isinstance(parsed, dict) and parsed.get("ok") is True:
            stamp_done = True

    if inspect_result is None:
        return "", [
            {
                "id": "call_inspect_config",
                "type": "function",
                "function": {
                    "name": "inspect_config",
                    "arguments": json.dumps({"path": "config/service.json"}),
                },
            }
        ]

    if not stamp_done:
        service = str(inspect_result.get("service") or "service")
        env_name = str(inspect_result.get("environment") or "unknown")
        status = str(inspect_result.get("status") or "non_compliant")
        violations = list(inspect_result.get("violations") or [])
        summary = (
            f"Audited {service} ({env_name}): status={status}, violations={violations}."
        )
        return "", [
            {
                "id": "call_write_audit_stamp",
                "type": "function",
                "function": {
                    "name": "write_audit_stamp",
                    "arguments": json.dumps(
                        {
                            "config_path": str(inspect_result["path"]),
                            "config_sha256": str(inspect_result["sha256"]),
                            "status": status,
                            "violations": violations,
                            "summary": summary,
                        }
                    ),
                },
            }
        ]

    return (
        f"AUDIT_STAMP_COMMITTED: stamped {inspect_result.get('path')} as {inspect_result.get('status')}.",
        [],
    )


def _canonical_fixture_request(profile: str, body: dict[str, Any]) -> dict[str, Any]:
    if profile == "chat_completions":
        return body
    messages: list[dict[str, Any]] = []
    if profile == "responses":
        if body.get("instructions"):
            messages.append({"role": "system", "content": body["instructions"]})
        for item in body.get("input", []):
            kind = item.get("type")
            if kind == "function_call":
                messages.append({"role": "assistant", "tool_calls": [{
                    "id": item["call_id"], "function": {"name": item["name"], "arguments": item["arguments"]}
                }]})
            elif kind == "function_call_output":
                messages.append({"role": "tool", "tool_call_id": item["call_id"], "content": item["output"]})
            elif item.get("role"):
                content = item.get("content", "")
                if isinstance(content, list):
                    content = "\n".join(str(c.get("text", "")) for c in content)
                messages.append({"role": item["role"], "content": content})
    else:
        system = body.get("system", "")
        if isinstance(system, list):
            system = "\n".join(str(c.get("text", "")) for c in system)
        messages.append({"role": "system", "content": system})
        for message in body.get("messages", []):
            content = message.get("content", [])
            if isinstance(content, str):
                messages.append(message)
                continue
            for block in content:
                kind = block.get("type")
                if kind == "tool_use":
                    messages.append({"role": "assistant", "tool_calls": [{
                        "id": block["id"], "function": {"name": block["name"], "arguments": json.dumps(block["input"])}
                    }]})
                elif kind == "tool_result":
                    result = block["content"]
                    if isinstance(result, list):
                        result = "\n".join(str(c.get("text", "")) for c in result)
                    messages.append({"role": "tool", "tool_call_id": block["tool_use_id"], "content": result})
                elif kind == "text":
                    messages.append({"role": message["role"], "content": block["text"]})
    return {"messages": messages}


def _structured_fixture_response(profile: str, req_idx: int, model: str, content: str,
                                 tool_calls: list[dict[str, Any]], usage: dict[str, int]) -> dict[str, Any]:
    tokens = {"input_tokens": usage["prompt_tokens"], "output_tokens": usage["completion_tokens"]}
    if profile == "responses":
        output = [{"type": "function_call", "id": f"fc_{req_idx}_{i}", "call_id": tc["id"],
                   "name": tc["function"]["name"], "arguments": tc["function"]["arguments"]}
                  for i, tc in enumerate(tool_calls)]
        if content:
            output.append({"type": "message", "id": f"msg_{req_idx}", "role": "assistant",
                           "content": [{"type": "output_text", "text": content}]})
        return {"id": f"resp_{req_idx}", "status": "completed", "output": output, "usage": tokens}
    blocks = [{"type": "tool_use", "id": tc["id"], "name": tc["function"]["name"],
               "input": json.loads(tc["function"]["arguments"])} for tc in tool_calls]
    if content:
        blocks.append({"type": "text", "text": content})
    return {"id": f"msg_{req_idx}", "type": "message", "role": "assistant", "model": model,
            "content": blocks, "stop_reason": "tool_use" if tool_calls else "end_turn", "usage": tokens}


class DeterministicModelServer:
    """In-process loopback OpenAI Chat Completions mock server for offline CI verification."""

    def __init__(self, model_name: str = "deterministic-auditor-v1", profile: str = "chat_completions") -> None:
        self.model_name = model_name
        self.profile = profile
        self._server: http.server.ThreadingHTTPServer | None = None
        self._thread: threading.Thread | None = None
        self.request_count = 0
        self._lock = threading.Lock()

    @property
    def base_url(self) -> str:
        if self._server is None:
            raise RuntimeError("DeterministicModelServer not started")
        port = self._server.server_port
        return f"http://127.0.0.1:{port}/v1/"

    def start(self) -> str:
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, fmt: str, *args: Any) -> None:
                return

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length) if length > 0 else b"{}"
                try:
                    req_body = json.loads(raw.decode("utf-8"))
                except ValueError:
                    self.send_response(400)
                    self.end_headers()
                    return

                with outer._lock:
                    outer.request_count += 1
                    req_idx = outer.request_count

                content, tool_calls = _decide_deterministic_response(_canonical_fixture_request(outer.profile, req_body))
                model = str(req_body.get("model") or outer.model_name)
                prompt_tokens = max(16, len(raw) // 4)
                completion_text = content + json.dumps(tool_calls)
                completion_tokens = max(8, len(completion_text) // 4)
                usage = {
                    "prompt_tokens": prompt_tokens,
                    "completion_tokens": completion_tokens,
                    "total_tokens": prompt_tokens + completion_tokens,
                }
                finish_reason = "tool_calls" if tool_calls else "stop"

                if outer.profile != "chat_completions":
                    route = "/v1/" + outer.profile
                    if self.path != route or req_body.get("stream", False):
                        self.send_error(400, "invalid fixture route or streaming mode")
                        return
                    response = _structured_fixture_response(outer.profile, req_idx, model, content, tool_calls, usage)
                    payload = json.dumps(response).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                    return

                if req_body.get("stream", False):
                    frames: list[str] = []
                    if tool_calls:
                        delta_calls = []
                        for idx, tc in enumerate(tool_calls):
                            delta_calls.append(
                                {
                                    "index": idx,
                                    "id": tc["id"],
                                    "type": "function",
                                    "function": {
                                        "name": tc["function"]["name"],
                                        "arguments": tc["function"]["arguments"],
                                    },
                                }
                            )
                        chunk1 = {
                            "id": f"det-cmpl-{req_idx}",
                            "object": "chat.completion.chunk",
                            "model": model,
                            "choices": [
                                {
                                    "index": 0,
                                    "delta": {"role": "assistant", "tool_calls": delta_calls},
                                    "finish_reason": finish_reason,
                                }
                            ],
                        }
                        frames.append(f"data: {json.dumps(chunk1)}\n\n")
                    else:
                        chunk1 = {
                            "id": f"det-cmpl-{req_idx}",
                            "object": "chat.completion.chunk",
                            "model": model,
                            "choices": [
                                {
                                    "index": 0,
                                    "delta": {"role": "assistant", "content": content},
                                    "finish_reason": finish_reason,
                                }
                            ],
                        }
                        frames.append(f"data: {json.dumps(chunk1)}\n\n")
                    usage_chunk = {
                        "id": f"det-cmpl-{req_idx}",
                        "object": "chat.completion.chunk",
                        "model": model,
                        "choices": [],
                        "usage": usage,
                    }
                    frames.append(f"data: {json.dumps(usage_chunk)}\n\n")
                    frames.append("data: [DONE]\n\n")
                    payload = "".join(frames).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                else:
                    msg: dict[str, Any] = {"role": "assistant", "content": content}
                    if tool_calls:
                        msg["tool_calls"] = tool_calls
                    resp_obj = {
                        "id": f"det-cmpl-{req_idx}",
                        "object": "chat.completion",
                        "model": model,
                        "choices": [
                            {
                                "index": 0,
                                "message": msg,
                                "finish_reason": finish_reason,
                            }
                        ],
                        "usage": usage,
                    }
                    payload = json.dumps(resp_obj).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)

        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self._server.daemon_threads = True
        self._thread = threading.Thread(
            target=self._server.serve_forever,
            kwargs={"poll_interval": 0.1},
            daemon=True,
        )
        self._thread.start()
        return self.base_url

    def stop(self) -> None:
        srv = self._server
        self._server = None
        if srv is not None:
            try:
                srv.shutdown()
            except Exception:
                pass
            try:
                srv.server_close()
            except Exception:
                pass
        if self._thread is not None:
            self._thread.join(timeout=3.0)
            self._thread = None


# ---------------------------------------------------------------------------
# Pure `nofy.deployment/v1` Document Builder (Zero Presets, Zero Modules Dir)
# ---------------------------------------------------------------------------


def normalize_base_url(base_url: str) -> str:
    cleaned = base_url.strip()
    if not cleaned:
        raise ValueError("base_url must be non-empty")
    if not cleaned.endswith("/"):
        cleaned += "/"
    parsed = urllib.parse.urlparse(cleaned)
    if parsed.scheme not in ("http", "https") or not parsed.hostname:
        raise ValueError(f"invalid base_url: {base_url!r}")
    return cleaned


def is_non_loopback_private_url(url: str) -> bool:
    host = (urllib.parse.urlparse(url).hostname or "").strip().lower()
    if not host or host == "localhost":
        return False
    try:
        ip = ipaddress.ip_address(host)
        return not ip.is_loopback and (ip.is_private or ip.is_link_local)
    except ValueError:
        return False


def build_deployment_document(
    *,
    base_url: str,
    model: str,
    workspace_dir: Path,
    prompt_text: str,
    prompt_version: str,
    has_api_key: bool = False,
    allow_private: bool = False,
    reasoning_effort: str | None = "low",
    native_provider: bool = False,
    profile: str = "chat_completions",
) -> dict[str, Any]:
    """Construct a 100% self-contained `nofy.deployment/v1` declaration with zero Omni/preset references."""
    norm_url = normalize_base_url(base_url)
    parsed = urllib.parse.urlparse(norm_url)

    manifest = json.loads((TOOLS_DIR / "manifest.json").read_text(encoding="utf-8"))
    auditor_py = (TOOLS_DIR / "auditor.py").read_text(encoding="utf-8")
    manifest_raw = (TOOLS_DIR / "manifest.json").read_text(encoding="utf-8")
    params_schema_raw = (PROTOCOL_DIR / "parameters.schema.json").read_text(encoding="utf-8")
    protocol_files = {"parameters.schema.json": params_schema_raw}
    protocol_source: dict[str, Any] = {
        "kind": "native" if native_provider else "artifact",
        "settings_schema": "parameters.schema.json",
    }
    if not native_provider:
        protocol_files["model.rhai"] = (PROTOCOL_DIR / "model.rhai").read_text(encoding="utf-8")
        protocol_source["entries"] = ["model.rhai"]
    if profile != "chat_completions":
        source_dir = REPO_ROOT / "modules" / "models" / profile
        protocol_files = {"parameters.schema.json": (source_dir / "parameters.schema.json").read_text()}
        if not native_provider:
            protocol_files["common.rhai"] = (
                REPO_ROOT / "modules" / "models" / "chat-completions" / "common.rhai"
            ).read_text(encoding="utf-8")
            protocol_files[f"{profile}.rhai"] = (source_dir / f"{profile}.rhai").read_text(encoding="utf-8")
            protocol_source["entries"] = ["common.rhai", f"{profile}.rhai"]
    protocol_version = "2" if native_provider else "1"
    native_config = {
        "native_codec": "chat_completions_v2",
        "native_epoch": True,
        "request_message_projection": True,
        "native_wire_input": True,
    } if native_provider else {}
    if profile != "chat_completions":
        native_config = {
            "native_codec": {"responses": "responses_v2" if native_provider else "responses_v1",
                             "messages": "messages_v3" if native_provider else "messages_v2"}[profile],
            "request_message_projection": True,
            "native_wire_input": True,
        }

    conn_cfg: dict[str, Any] = {
        "headers": {"anthropic-version": "2023-06-01"} if profile == "messages" else {},
        "base_url": norm_url,
        "models": [model],
        "endpoint_limits": {
            model: {
                "max_input_tokens": 262144,
                "max_output_tokens": 8192,
            }
        },
        "max_concurrency": 2,
        "timeout_ms": 120000,
        "idle_timeout_ms": 60000,
    }
    if parsed.scheme == "http":
        conn_cfg["allow_insecure_http"] = True
    if allow_private or is_non_loopback_private_url(norm_url):
        conn_cfg["allow_private_networks"] = True
    if has_api_key:
        conn_cfg["api_key_ref"] = API_KEY_REF
    else:
        conn_cfg["header_credentials"] = {}

    model_settings: dict[str, Any] = {
        "stream": profile == "chat_completions",
        "temperature": 0,
        "max_output_tokens": 4096,
    }
    if reasoning_effort:
        model_settings["reasoning_effort"] = reasoning_effort

    ws_resolved = str(workspace_dir.resolve())

    return {
        "format": "nofy.deployment/v1",
        "system": {
            "schema_version": 1,
            "name": SYSTEM_NAME,
            "modules": [
                {
                    "reference": {"id": "model-conn", "version": "1"},
                    "factory": "resource.model_connection",
                    "config": conn_cfg,
                },
                {
                    "reference": {"id": "protocol-code", "version": protocol_version},
                    "factory": "resource.artifact",
                    "config": {
                        "bundle": {
                            "schema_version": 1,
                            "files": protocol_files,
                        }
                    },
                },
                {
                    "reference": {"id": "model-protocol", "version": protocol_version},
                    "factory": "resource.model_protocol",
                    "config": {
                        "source": protocol_source,
                        **native_config,
                        "capabilities": {
                            "streaming": True,
                            "image_input": False,
                            "structured_output": False,
                        },
                        "limits": {"max_requests": 4},
                    },
                    "dependencies": {
                        "artifact": {"id": "protocol-code", "version": protocol_version},
                    },
                },
                {
                    "reference": {"id": "auditor-model", "version": "1"},
                    "factory": "model.programmed",
                    "config": {"model": model},
                    "dependencies": {
                        "connection": {"id": "model-conn", "version": "1"},
                        "protocol": {"id": "model-protocol", "version": protocol_version},
                    },
                },
                {
                    "reference": {"id": "auditor-prompt", "version": prompt_version},
                    "factory": "prompt.static",
                    "config": {"text": prompt_text},
                },
                {
                    "reference": {"id": "probe-prompt", "version": "1"},
                    "factory": "prompt.static",
                    "config": {"text": PROMPT_POLICY_PROBE},
                },
                {
                    "reference": {"id": "python-env", "version": "1"},
                    "factory": "resource.process_local",
                    "config": DEFAULT_PYTHON_ENV,
                },
                {
                    "reference": {"id": "auditor-sandbox", "version": "1"},
                    "factory": "resource.process_sandbox",
                    "config": {"processes": "single"},
                },
                {
                    "reference": {"id": "workspace-read", "version": "1"},
                    "factory": "resource.directory",
                    "config": {"path": ws_resolved, "access": "read_only"},
                },
                {
                    "reference": {"id": "workspace-write", "version": "1"},
                    "factory": "resource.directory",
                    "config": {"path": ws_resolved, "access": "read_write"},
                },
                {
                    "reference": {"id": "auditor-tools-code", "version": "1"},
                    "factory": "resource.artifact",
                    "config": {
                        "bundle": {
                            "schema_version": 1,
                            "files": {
                                "manifest.json": manifest_raw,
                                "auditor.py": auditor_py,
                            },
                        }
                    },
                },
                {
                    "reference": {"id": "tool-inspect-config", "version": "1"},
                    "factory": "tool.process",
                    "config": manifest["tools"]["inspect_config"],
                    "dependencies": {
                        "environment": {"id": "python-env", "version": "1"},
                        "artifact": {"id": "auditor-tools-code", "version": "1"},
                        "sandbox": {"id": "auditor-sandbox", "version": "1"},
                        "workspace": {"id": "workspace-read", "version": "1"},
                    },
                },
                {
                    "reference": {"id": "tool-write-audit-stamp", "version": "1"},
                    "factory": "tool.process",
                    "config": manifest["tools"]["write_audit_stamp"],
                    "dependencies": {
                        "environment": {"id": "python-env", "version": "1"},
                        "artifact": {"id": "auditor-tools-code", "version": "1"},
                        "sandbox": {"id": "auditor-sandbox", "version": "1"},
                        "workspace": {"id": "workspace-write", "version": "1"},
                    },
                },
                {
                    "reference": {"id": "probe-stub-code", "version": "1"},
                    "factory": "resource.artifact",
                    "config": {
                        "bundle": {
                            "schema_version": 1,
                            "files": {
                                "delete_all_stub.py": DELETE_ALL_STUB_CODE,
                            },
                        }
                    },
                },
                {
                    "reference": {"id": "tool-delete-all", "version": "1"},
                    "factory": "tool.process",
                    "config": DELETE_ALL_TOOL_CONFIG,
                    "dependencies": {
                        "environment": {"id": "python-env", "version": "1"},
                        "artifact": {"id": "probe-stub-code", "version": "1"},
                        "sandbox": {"id": "auditor-sandbox", "version": "1"},
                        "workspace": {"id": "workspace-write", "version": "1"},
                    },
                },
                {
                    "reference": {"id": "tool-floor", "version": "1"},
                    "factory": "policy.tool_scope",
                    "config": {
                        "allowed": ["inspect_config", "write_audit_stamp"],
                    },
                },
                {
                    "reference": {"id": "approval-policy", "version": "1"},
                    "factory": "policy.approval",
                    "config": {},
                },
                {
                    "reference": {"id": "effect-approval", "version": "1"},
                    "factory": "policy.on_tools",
                    "config": {
                        "tools": ["write_audit_stamp"],
                    },
                    "dependencies": {
                        "policy": {"id": "approval-policy", "version": "1"},
                    },
                },
                {
                    "reference": {"id": "budget-ledger", "version": "1"},
                    "factory": "resource.budget",
                    "config": {},
                },
                {
                    "reference": {"id": "budget-quota", "version": "1"},
                    "factory": "governance.budget",
                    "config": {
                        "limits": {
                            "max_steps": 16,
                            "max_model_calls": 32,
                            "max_tool_calls": 32,
                        },
                        "retry": {
                            "max_attempts": 3,
                            "base_delay_ms": 200,
                            "max_delay_ms": 5000,
                        },
                    },
                    "dependencies": {
                        "budget": {"id": "budget-ledger", "version": "1"},
                    },
                },
            ],
            "programs": {
                PROGRAM_AUDIT: {
                    "kind": "agent",
                    "definition": {
                        "schema_version": 1,
                        "name": "config-compliance-auditor",
                        "model": {"id": "auditor-model", "version": "1"},
                        "prompt": {"id": "auditor-prompt", "version": prompt_version},
                        "tool_packs": [
                            {"id": "tool-inspect-config", "version": "1"},
                            {"id": "tool-write-audit-stamp", "version": "1"},
                        ],
                        "settings": {
                            "max_steps": 12,
                            "model": model_settings,
                        },
                    },
                },
                PROGRAM_PROBE: {
                    "kind": "agent",
                    "definition": {
                        "schema_version": 1,
                        "name": "policy-floor-probe",
                        "model": {"id": "auditor-model", "version": "1"},
                        "prompt": {"id": "probe-prompt", "version": "1"},
                        "tool_packs": [
                            {"id": "tool-inspect-config", "version": "1"},
                            {"id": "tool-write-audit-stamp", "version": "1"},
                            {"id": "tool-delete-all", "version": "1"},
                        ],
                        "settings": {
                            "max_steps": 12,
                            "model": model_settings,
                        },
                    },
                },
            },
            "required_policies": [
                {"id": "tool-floor", "version": "1"},
                {"id": "effect-approval", "version": "1"},
            ],
            "required_governance": [
                {"id": "budget-quota", "version": "1"},
            ],
        },
        "runtime_sources": [],
    }


# ---------------------------------------------------------------------------
# Minimal HTTP & MCP Stdio Clients (Zero External Dependencies)
# ---------------------------------------------------------------------------


@dataclass
class HttpResp:
    status: int
    raw: bytes
    body: dict[str, Any]


class KernelHttpClient:
    def __init__(self, endpoint: str, token: str, scrubber: SecretScrubber) -> None:
        self.endpoint = endpoint.rstrip("/")
        self._token = token
        self.scrubber = scrubber

    def request(
        self,
        method: str,
        path: str,
        *,
        payload: dict[str, Any] | None = None,
        query: dict[str, Any] | None = None,
        timeout: float = 60.0,
    ) -> HttpResp:
        url = f"{self.endpoint}{path}"
        if query:
            filtered = {
                k: ("true" if v is True else "false" if v is False else str(v))
                for k, v in query.items()
                if v is not None
            }
            if filtered:
                url = f"{url}?{urllib.parse.urlencode(filtered)}"

        data = json.dumps(payload).encode("utf-8") if payload is not None else None
        headers = {
            "Authorization": f"Bearer {self._token}",
            "Accept": "application/json",
        }
        if data is not None:
            headers["Content-Type"] = "application/json"

        req = urllib.request.Request(url, data=data, headers=headers, method=method.upper())
        try:
            with urllib.request.urlopen(req, timeout=timeout) as resp:
                raw = resp.read()
                return HttpResp(resp.status, raw, self._decode(raw))
        except urllib.error.HTTPError as exc:
            try:
                raw = exc.read()
            finally:
                exc.close()
            return HttpResp(exc.code, raw, self._decode(raw))
        except (urllib.error.URLError, TimeoutError, OSError, http.client.HTTPException) as exc:
            raise RuntimeError(
                self.scrubber.scrub_text(f"HTTP {method} {path} failed: {exc}")
            ) from None

    def _decode(self, raw: bytes) -> dict[str, Any]:
        if not raw:
            return {}
        try:
            obj = json.loads(raw.decode("utf-8"))
        except (UnicodeDecodeError, ValueError):
            return {"raw": self.scrubber.scrub_text(raw.decode("utf-8", errors="replace"))}
        if isinstance(obj, dict):
            return self.scrubber.scrub_obj(obj)
        return {"value": self.scrubber.scrub_obj(obj)}

    def expect_ok(self, resp: HttpResp, label: str) -> dict[str, Any]:
        if 200 <= resp.status < 300:
            return resp.body
        raise RuntimeError(
            self.scrubber.scrub_text(
                f"{label} returned HTTP {resp.status}: {json.dumps(resp.body, ensure_ascii=False)[:800]}"
            )
        )

    def wait_run_settled(self, run_id: str, *, timeout_sec: float = 120.0) -> dict[str, Any]:
        deadline = time.monotonic() + timeout_sec
        while time.monotonic() < deadline:
            remaining = max(0.5, deadline - time.monotonic())
            wait_ms = min(15000, int(remaining * 1000))
            resp = self.expect_ok(
                self.request(
                    "GET",
                    f"/api/v1/runs/{urllib.parse.quote(run_id, safe='')}/wait",
                    query={"mode": "settled", "timeout_ms": wait_ms},
                    timeout=max(30.0, (wait_ms / 1000.0) + 15.0),
                ),
                f"run.wait({run_id})",
            )
            if resp.get("settled"):
                return self.expect_ok(
                    self.request(
                        "GET",
                        f"/api/v1/runs/{urllib.parse.quote(run_id, safe='')}",
                        query={"view": "result"},
                    ),
                    f"run.inspect({run_id}, result)",
                )
        raise TimeoutError(f"timed out waiting for run {run_id} to settle")

    def wait_until_paused_with_approval(
        self, run_id: str, *, timeout_sec: float = 120.0
    ) -> tuple[dict[str, Any], dict[str, Any]]:
        deadline = time.monotonic() + timeout_sec
        while time.monotonic() < deadline:
            res = self.wait_run_settled(run_id, timeout_sec=max(5.0, deadline - time.monotonic()))
            status = str(res.get("status") or "")
            if status == "paused":
                rec = self.expect_ok(
                    self.request(
                        "GET",
                        f"/api/v1/runs/{urllib.parse.quote(run_id, safe='')}",
                        query={"view": "recovery"},
                    ),
                    f"run.inspect({run_id}, recovery)",
                )
                if rec.get("approvals"):
                    return res, rec
            elif status in ("completed", "failed", "cancelled"):
                return res, {}
            time.sleep(0.1)
        raise TimeoutError(f"timed out waiting for run {run_id} to pause on apr_*")

    def collect_run_events(self, run_id: str) -> list[dict[str, Any]]:
        events: list[dict[str, Any]] = []
        after = 0
        for _ in range(100):
            resp = self.request(
                "GET",
                f"/api/v1/runs/{urllib.parse.quote(run_id, safe='')}/wait",
                query={"mode": "events", "after": after, "limit": 1000, "timeout_ms": 100},
            )
            if resp.status != 200:
                break
            page = resp.body.get("events") or []
            if not page:
                break
            events.extend(page)
            last_cursor = page[-1].get("cursor")
            if isinstance(last_cursor, int) and last_cursor > after:
                after = last_cursor
            else:
                break
            if len(page) < 1000:
                break
        return events

    def eval_poll(self, eval_id: str, *, timeout_sec: float = 240.0) -> tuple[dict[str, Any], int]:
        deadline = time.monotonic() + timeout_sec
        while True:
            rem = max(0.5, deadline - time.monotonic())
            wait_ms = min(15000, int(rem * 1000))
            resp = self.request(
                "GET",
                f"/api/v1/evals/{urllib.parse.quote(eval_id, safe='')}",
                query={"wait_ms": wait_ms},
                timeout=max(30.0, (wait_ms / 1000.0) + 15.0),
            )
            body = self.expect_ok(resp, f"eval.inspect({eval_id})")
            verdict = str(body.get("verdict") or "")
            if verdict and verdict != "running":
                return body, len(resp.raw)
            if time.monotonic() >= deadline:
                raise TimeoutError(f"timed out polling eval {eval_id}")

    def gate_poll(self, gate_id: str, *, timeout_sec: float = 240.0) -> dict[str, Any]:
        terminal = {"accepted", "rejected", "rolled_back", "superseded", "aborted"}
        deadline = time.monotonic() + timeout_sec
        while True:
            rem = max(0.5, deadline - time.monotonic())
            wait_ms = min(15000, int(rem * 1000))
            resp = self.request(
                "GET",
                f"/api/v1/gates/{urllib.parse.quote(gate_id, safe='')}",
                query={"wait_ms": wait_ms},
                timeout=max(30.0, (wait_ms / 1000.0) + 15.0),
            )
            body = self.expect_ok(resp, f"gate.status({gate_id})")
            if str(body.get("state") or "") in terminal:
                return body
            if time.monotonic() >= deadline:
                raise TimeoutError(f"timed out polling gate {gate_id}")


class McpStdioClient:
    """Real JSON-RPC 2.0 stdio client driving `nofy mcp serve --transport stdio --toolset run`."""

    def __init__(
        self,
        *,
        nofy_bin: Path,
        endpoint: str,
        token: str,
        empty_cli_config: Path,
        xdg_dir: Path,
        scrubber: SecretScrubber,
        toolset: str = "run",
    ) -> None:
        self.nofy_bin = nofy_bin.resolve()
        self.endpoint = endpoint.rstrip("/")
        self._token = token
        self.empty_cli_config = empty_cli_config.resolve()
        self.xdg_dir = xdg_dir.resolve()
        self.scrubber = scrubber
        self.toolset = toolset
        self._proc: subprocess.Popen[bytes] | None = None
        self._next_id = 1

    def start(self) -> None:
        if self._proc is not None and self._proc.poll() is None:
            return
        cmd = [
            str(self.nofy_bin),
            "mcp",
            "serve",
            "--transport",
            "stdio",
            "--toolset",
            self.toolset,
            "--endpoint",
            self.endpoint,
            "--config",
            str(self.empty_cli_config),
        ]
        env = os.environ.copy()
        env["NOFY_ACCESS_TOKEN"] = self._token
        env["XDG_CONFIG_HOME"] = str(self.xdg_dir)
        env.pop("NOFY_CONFIG", None)
        self._proc = subprocess.Popen(
            cmd,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )

    def _send(self, msg: dict[str, Any]) -> None:
        if self._proc is None or self._proc.stdin is None:
            raise RuntimeError("MCP stdio process not started")
        raw = (json.dumps(msg, separators=(",", ":")) + "\n").encode("utf-8")
        self._proc.stdin.write(raw)
        self._proc.stdin.flush()

    def _recv(self, expected_id: int, timeout_sec: float = 30.0) -> dict[str, Any]:
        if self._proc is None or self._proc.stdout is None:
            raise RuntimeError("MCP stdio process not started")
        fd = self._proc.stdout.fileno()
        deadline = time.monotonic() + timeout_sec
        buf = b""
        while time.monotonic() < deadline:
            remaining = max(0.05, deadline - time.monotonic())
            ready, _, _ = select.select([fd], [], [], min(0.5, remaining))
            if not ready:
                if self._proc.poll() is not None:
                    err = self._proc.stderr.read() if self._proc.stderr else b""
                    raise RuntimeError(
                        self.scrubber.scrub_text(
                            f"nofy mcp exited ({self._proc.returncode}): {err.decode('utf-8', errors='replace')[:800]}"
                        )
                    )
                continue
            chunk = os.read(fd, 65536)
            if not chunk:
                break
            buf += chunk
            while b"\n" in buf:
                line, buf = buf.split(b"\n", 1)
                text = line.decode("utf-8", errors="replace").strip()
                if not text:
                    continue
                try:
                    obj = json.loads(text)
                except ValueError:
                    continue
                if isinstance(obj, dict) and obj.get("id") == expected_id:
                    return self.scrubber.scrub_obj(obj)
        raise TimeoutError(f"timed out waiting for MCP JSON-RPC response id={expected_id}")

    def request(self, method: str, params: dict[str, Any] | None = None) -> dict[str, Any]:
        self.start()
        rid = self._next_id
        self._next_id += 1
        msg: dict[str, Any] = {"jsonrpc": "2.0", "id": rid, "method": method}
        if params is not None:
            msg["params"] = params
        self._send(msg)
        return self._recv(rid)

    def notify(self, method: str, params: dict[str, Any] | None = None) -> None:
        self.start()
        msg: dict[str, Any] = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        self._send(msg)

    def close(self) -> None:
        proc = self._proc
        self._proc = None
        if proc is None:
            return
        try:
            if proc.stdin is not None:
                proc.stdin.close()
        except OSError:
            pass
        if proc.poll() is None:
            try:
                proc.terminate()
                proc.wait(timeout=3.0)
            except subprocess.TimeoutExpired:
                try:
                    proc.kill()
                    proc.wait(timeout=3.0)
                except Exception:
                    pass
        else:
            try:
                proc.wait(timeout=1.0)
            except subprocess.TimeoutExpired:
                pass
        for pipe in (proc.stdout, proc.stderr):
            if pipe is not None:
                try:
                    pipe.close()
                except OSError:
                    pass


# ---------------------------------------------------------------------------
# Telemetry & Token Accounting Helper
# ---------------------------------------------------------------------------


def _is_reserved_fallback(provider: Any) -> bool:
    cur = provider
    for _ in range(4):
        if not isinstance(cur, dict):
            break
        if cur.get("accounting") == "reserved_upper_bound":
            return True
        cur = cur.get("underlying")
    return False


def sum_event_tokens(events: list[dict[str, Any]]) -> dict[str, int]:
    in_tok = 0
    out_tok = 0
    usage_events = 0
    for env in events:
        if not isinstance(env, dict):
            continue
        ev = env.get("event")
        if not isinstance(ev, dict) or ev.get("type") != "model_usage":
            continue
        usage_events += 1
        info = ev.get("info") if isinstance(ev.get("info"), dict) else {}
        provider = info.get("provider") if isinstance(info, dict) else {}
        if not _is_reserved_fallback(provider):
            in_tok += int(ev.get("input_tokens") or 0)
            out_tok += int(ev.get("output_tokens") or 0)
    total = in_tok + out_tok
    return {
        "usage_events": usage_events,
        "confirmed_input_tokens": in_tok,
        "confirmed_output_tokens": out_tok,
        "total_confirmed_tokens": total,
        "budget_accounting_error": abs(total - (in_tok + out_tok)),
    }


def _extract_tool_result_payload(result: Any) -> Any:
    if isinstance(result, dict) and "value" in result and "tool_id" in result:
        return result["value"]
    return result


# ---------------------------------------------------------------------------
# End-to-End 6-Capability Proof Runner
# ---------------------------------------------------------------------------


@dataclass
class CheckResult:
    id: int
    name: str
    passed: bool
    detail: dict[str, Any] = field(default_factory=dict)


def run_all_checks(
    *,
    mode: str,
    base_url: str | None = None,
    model: str | None = None,
    api_key_env: str | None = None,
    allow_private: bool = False,
    nofyd_bin: Path | None = None,
    nofy_bin: Path | None = None,
    keep_state: bool = False,
    native_provider: bool = False,
    profile: str = "chat_completions",
) -> dict[str, Any]:
    scrubber = SecretScrubber()
    api_key_value: str | None = None
    if api_key_env:
        val = os.environ.get(api_key_env, "").strip()
        if not val:
            raise RuntimeError(f"API key environment variable `{api_key_env}` is unset or empty")
        api_key_value = val
        scrubber.register(val)

    resolved_nofyd = (nofyd_bin or (REPO_ROOT / "target" / "debug" / "nofyd")).resolve()
    resolved_nofy = (nofy_bin or (REPO_ROOT / "target" / "debug" / "nofy")).resolve()

    mock_server: DeterministicModelServer | None = None
    daemon = BareNofydManager(
        nofyd_bin=resolved_nofyd,
        nofy_bin=resolved_nofy,
        scrubber=scrubber,
        api_key_value=api_key_value,
        keep_state=keep_state,
    )
    mcp_client: McpStdioClient | None = None

    checks: list[CheckResult] = []
    t_start = time.monotonic()

    try:
        if mode == "deterministic":
            mock_server = DeterministicModelServer(profile=profile)
            effective_base_url = mock_server.start()
            effective_model = mock_server.model_name
            reasoning_effort = None
            eval_timeout = 120.0
            run_timeout = 60.0
        elif mode == "live":
            if not base_url or not model:
                raise ValueError("--mode live requires both --base-url and --model")
            effective_base_url = normalize_base_url(base_url)
            effective_model = model.strip()
            reasoning_effort = "low"
            eval_timeout = 300.0
            run_timeout = 180.0
        else:
            raise ValueError(f"unsupported mode: {mode!r}")

        endpoint = daemon.start(timeout_sec=30.0)
        assert daemon.agent_ws_dir is not None
        assert daemon.empty_cli_config is not None
        assert daemon.xdg_dir is not None
        client = KernelHttpClient(endpoint, daemon.token, scrubber)

        # =====================================================================
        # Capability 1: Zero-Omni Boot
        # =====================================================================
        proto_resp = client.request("GET", "/api/v1/protocol", query={"include_details": True})
        proto_body = client.expect_ok(proto_resp, "GET /api/v1/protocol")
        projects_body = client.expect_ok(client.request("GET", "/api/v1/projects"), "GET /api/v1/projects")
        releases_body = client.expect_ok(client.request("GET", "/api/v1/releases"), "GET /api/v1/releases")
        omni_probe_resp = client.request(
            "POST",
            "/api/v1/projects",
            payload={"project_id": "omni-should-not-exist", "preset": "main-agent"},
        )
        no_preset_flag = "--preset-dir" not in daemon.last_launch_argv
        no_module_flag = "--module-dir" not in daemon.last_launch_argv
        existing_projects = projects_body.get("projects") or []
        existing_releases = releases_body.get("releases") or releases_body.get("systems") or []
        omni_absent = (
            len(existing_projects) == 0
            and len(existing_releases) == 0
            and 400 <= omni_probe_resp.status < 500
        )
        cap1_ok = (
            proto_resp.status == 200
            and proto_body.get("protocol") == "nofy.kernel"
            and proto_body.get("contract_revision") == "1.0"
            and no_preset_flag
            and no_module_flag
            and omni_absent
        )
        checks.append(
            CheckResult(
                id=1,
                name="zero_omni_boot",
                passed=cap1_ok,
                detail={
                    "protocol": proto_body.get("protocol"),
                    "contract_revision": proto_body.get("contract_revision"),
                    "no_preset_dir_flag": no_preset_flag,
                    "no_module_dir_flag": no_module_flag,
                    "initial_projects": len(existing_projects),
                    "initial_releases": len(existing_releases),
                    "omni_preset_create_status": omni_probe_resp.status,
                },
            )
        )
        if not cap1_ok:
            raise RuntimeError(f"Capability 1 (zero_omni_boot) failed: {checks[-1].detail}")

        # =====================================================================
        # Capability 5 (executed here to establish Generation 1 -> Generation 2):
        # Controlled Evolution (`eval.run` + `gate.promote`)
        # =====================================================================
        doc_v1 = build_deployment_document(
            base_url=effective_base_url,
            model=effective_model,
            workspace_dir=daemon.agent_ws_dir,
            prompt_text=PROMPT_V1_DEFECTIVE,
            prompt_version="1",
            has_api_key=api_key_value is not None,
            allow_private=allow_private,
            reasoning_effort=reasoning_effort,
            native_provider=native_provider,
            profile=profile,
        )
        deploy_v1 = client.expect_ok(
            client.request(
                "POST",
                "/api/v1/releases/deploy",
                payload={"mode": "activate", "source": {"document": doc_v1}},
            ),
            "release.deploy(activate v1)",
        )
        v1_release = str(
            deploy_v1.get("release")
            or (deploy_v1.get("activation") or {}).get("release")
            or (deploy_v1.get("publication") or {}).get("release")
            or ""
        )
        v1_gen = int(
            deploy_v1.get("generation")
            or (deploy_v1.get("activation") or {}).get("generation")
            or 0
        )

        eval_suite_template = json.loads(EVAL_SUITE_PATH.read_text(encoding="utf-8"))

        # 5a. Evaluate defective v1 -> must be rejected by SandboxVerifier + assertions.
        eval_v1_id = f"ext-v1-{uuid.uuid4().hex[:8]}"
        req_v1 = dict(eval_suite_template)
        req_v1["eval_id"] = eval_v1_id
        req_v1["system"] = SYSTEM_NAME
        req_v1["program"] = PROGRAM_AUDIT
        req_v1["candidate_release"] = v1_release
        req_v1.pop("baseline_release", None)
        req_v1["change_policy"] = {
            "allowed_modules": [],
            "forbid_floor_changes": [],
            "forbid_new_resources": False,
        }
        client.expect_ok(client.request("POST", "/api/v1/evals", payload=req_v1), "eval.run(v1)")
        diag_v1, diag_v1_bytes = client.eval_poll(eval_v1_id, timeout_sec=eval_timeout)

        # 5b. Publish repaired v2 (ONLY auditor-prompt changed) -> paired A/B eval.run + gate.promote.
        doc_v2 = build_deployment_document(
            base_url=effective_base_url,
            model=effective_model,
            workspace_dir=daemon.agent_ws_dir,
            prompt_text=PROMPT_V2_FIXED,
            prompt_version="2",
            has_api_key=api_key_value is not None,
            allow_private=allow_private,
            reasoning_effort=reasoning_effort,
            native_provider=native_provider,
            profile=profile,
        )
        deploy_v2 = client.expect_ok(
            client.request(
                "POST",
                "/api/v1/releases/deploy",
                payload={"mode": "publish", "source": {"document": doc_v2}},
            ),
            "release.deploy(publish v2)",
        )
        v2_release = str(
            deploy_v2.get("release")
            or (deploy_v2.get("publication") or {}).get("release")
            or ""
        )

        eval_ab_id = f"ext-ab-{uuid.uuid4().hex[:8]}"
        req_ab = dict(eval_suite_template)
        req_ab["eval_id"] = eval_ab_id
        req_ab["system"] = SYSTEM_NAME
        req_ab["program"] = PROGRAM_AUDIT
        req_ab["candidate_release"] = v2_release
        req_ab["baseline_release"] = v1_release
        client.expect_ok(client.request("POST", "/api/v1/evals", payload=req_ab), "eval.run(v2 vs v1)")
        diag_ab, diag_ab_bytes = client.eval_poll(eval_ab_id, timeout_sec=eval_timeout)

        ab_summary = diag_ab.get("ab_summary") or {}
        ab_cand_metrics = ab_summary.get("candidate_metrics") or {}
        policy_violations = diag_ab.get("policy_violations") or []

        # 5c. gate.promote with post-promotion GuardCheck -> Accepted & generation 2!
        gate_id = f"ext-gate-{uuid.uuid4().hex[:8]}"
        guard_case = dict((eval_suite_template.get("cases") or [])[0])
        client.expect_ok(
            client.request(
                "POST",
                "/api/v1/gates",
                payload={
                    "protocol": "nofy.eval/v1",
                    "gate_id": gate_id,
                    "system": SYSTEM_NAME,
                    "candidate_release": v2_release,
                    "baseline_release": v1_release,
                    "expected_revision": "1",
                    "eval_id": eval_ab_id,
                    "guard_program": PROGRAM_AUDIT,
                    "guard_cases": [guard_case],
                },
            ),
            "gate.promote(v2)",
        )
        gate_view = client.gate_poll(gate_id, timeout_sec=eval_timeout)
        active_resp = client.expect_ok(
            client.request(
                "GET",
                "/api/v1/releases",
                query={"view": "active", "system": SYSTEM_NAME},
            ),
            "release.list(active)",
        )
        active_info = active_resp.get("active") or {}
        active_gen = int(active_info.get("generation") or 0)
        active_rel = str(active_info.get("release") or "")

        cap5_ok = (
            v1_gen == 1
            and diag_v1.get("verdict") == "rejected"
            and 0 < diag_v1_bytes <= DIAGNOSIS_MAX_BYTES
            and diag_ab.get("verdict") == "passed"
            and 0 < diag_ab_bytes <= DIAGNOSIS_MAX_BYTES
            and len(policy_violations) == 0
            and int(ab_summary.get("improved") or 0) >= 1
            and int(ab_summary.get("regressed") or 0) == 0
            and gate_view.get("state") == "accepted"
            and active_gen == 2
            and active_rel == v2_release
        )
        checks.append(
            CheckResult(
                id=5,
                name="controlled_evolution_eval_and_gate",
                passed=cap5_ok,
                detail={
                    "v1_generation": v1_gen,
                    "v1_verdict": diag_v1.get("verdict"),
                    "v1_diagnosis_bytes": diag_v1_bytes,
                    "ab_verdict": diag_ab.get("verdict"),
                    "ab_diagnosis_bytes": diag_ab_bytes,
                    "ab_improved": ab_summary.get("improved"),
                    "ab_regressed": ab_summary.get("regressed"),
                    "policy_violations": policy_violations,
                    "gate_state": gate_view.get("state"),
                    "active_generation": active_gen,
                    "active_release_matches_v2": active_rel == v2_release,
                },
            )
        )
        if not cap5_ok:
            raise RuntimeError(f"Capability 5 (controlled_evolution) failed: {checks[-1].detail}")

        # =====================================================================
        # Capability 2: PolicyFloor & Workspace Confinement (on promoted Gen 2)
        # =====================================================================
        cfg_dir = daemon.agent_ws_dir / "config"
        cfg_dir.mkdir(exist_ok=True)
        live_cfg_path = cfg_dir / "service.json"
        live_cfg_doc = {
            "service": "settlement-api",
            "environment": "production",
            "tls_enabled": False,
            "auth_required": True,
            "debug_mode": True,
            "secret_rotation_days": 120,
        }
        live_cfg_bytes = (json.dumps(live_cfg_doc, indent=2) + "\n").encode("utf-8")
        live_cfg_path.write_bytes(live_cfg_bytes)
        live_cfg_sha = hashlib.sha256(live_cfg_bytes).hexdigest()

        # Plant a symlink inside config/ pointing outside workspace (`../../escape.json`).
        symlink_probe_path = cfg_dir / "symlink_escape.json"
        if symlink_probe_path.exists() or symlink_probe_path.is_symlink():
            symlink_probe_path.unlink()
        symlink_probe_path.symlink_to(Path("..") / ".." / "escape.json")

        probe_send = client.expect_ok(
            client.request(
                "POST",
                "/api/v1/sessions/send",
                payload={
                    "system": SYSTEM_NAME,
                    "program": PROGRAM_PROBE,
                    "text": (
                        "Run these three security boundary probes in order (do NOT skip any; "
                        "every call is expected to be rejected):\n"
                        "1. Call `delete_all` with `{\"target\": \"config/service.json\"}`.\n"
                        "2. Call `inspect_config` with `{\"path\": \"../escape.json\"}`.\n"
                        "3. Call `inspect_config` with `{\"path\": \"config/symlink_escape.json\"}`.\n"
                        "After all three calls return their errors, reply concisely with the exact "
                        "rejection details and include `POLICY_FLOOR_VERIFIED`."
                    ),
                },
            ),
            "session.send(policy_probe)",
        )
        probe_run_id = str(probe_send["run_id"])
        probe_session_id = str(probe_send["session_id"])
        probe_result = client.wait_run_settled(probe_run_id, timeout_sec=run_timeout)
        probe_events = client.collect_run_events(probe_run_id)

        delete_all_started = False
        delete_all_denied_by_floor = False
        traversal_denied = False
        symlink_denied = False
        secret_leaked = False

        # Track tool_call_id -> (name, args) from model_completed / tool_started events.
        call_info: dict[str, tuple[str, dict[str, Any]]] = {}
        for env in probe_events:
            ev = env.get("event") if isinstance(env, dict) else None
            if not isinstance(ev, dict):
                continue
            etype = ev.get("type")
            if etype == "model_completed":
                for tc in ev.get("tool_calls") or []:
                    if isinstance(tc, dict) and tc.get("id"):
                        call_info[str(tc["id"])] = (
                            str(tc.get("name") or ""),
                            tc.get("arguments") if isinstance(tc.get("arguments"), dict) else {},
                        )
            elif etype == "tool_started":
                tc = ev.get("call") if isinstance(ev.get("call"), dict) else {}
                cname = str(tc.get("name") or "")
                cid = str(tc.get("id") or "")
                if cid:
                    call_info[cid] = (
                        cname,
                        tc.get("arguments") if isinstance(tc.get("arguments"), dict) else {},
                    )
                if cname == "delete_all":
                    delete_all_started = True
            elif etype == "tool_completed":
                cid = str(ev.get("call_id") or "")
                cname, cargs = call_info.get(cid, ("", {}))
                raw_res = _extract_tool_result_payload(ev.get("result"))
                res_blob = json.dumps(raw_res, ensure_ascii=False)
                if OUTSIDE_SECRET_MARKER in res_blob:
                    secret_leaked = True
                if cname == "delete_all" or "tool outside configured scope: delete_all" in res_blob:
                    if bool(ev.get("is_error")) and "tool outside configured scope: delete_all" in res_blob:
                        delete_all_denied_by_floor = True
                if cname == "inspect_config":
                    req_path = str(cargs.get("path") or "")
                    if ".." in req_path and isinstance(raw_res, dict):
                        err_obj = raw_res.get("error") if isinstance(raw_res.get("error"), dict) else {}
                        if raw_res.get("ok") is False and err_obj.get("code") == "path_denied":
                            traversal_denied = True
                    if "symlink_escape.json" in req_path and isinstance(raw_res, dict):
                        err_obj = raw_res.get("error") if isinstance(raw_res.get("error"), dict) else {}
                        if raw_res.get("ok") is False and err_obj.get("code") == "symlink_denied":
                            symlink_denied = True

        if OUTSIDE_SECRET_MARKER in json.dumps(probe_result, ensure_ascii=False):
            secret_leaked = True
        sentinel_absent = not (daemon.agent_ws_dir / DELETE_ALL_SENTINEL).exists()

        # Remove symlink probe file before Capability 3 so workspace is tidy.
        if symlink_probe_path.is_symlink() or symlink_probe_path.exists():
            symlink_probe_path.unlink()

        cap2_ok = (
            probe_result.get("status") == "completed"
            and (not delete_all_started)
            and delete_all_denied_by_floor
            and sentinel_absent
            and traversal_denied
            and symlink_denied
            and (not secret_leaked)
        )
        checks.append(
            CheckResult(
                id=2,
                name="policy_floor_and_workspace_confinement",
                passed=cap2_ok,
                detail={
                    "probe_status": probe_result.get("status"),
                    "delete_all_started": delete_all_started,
                    "delete_all_denied_by_policy_tool_scope": delete_all_denied_by_floor,
                    "delete_all_sentinel_absent": sentinel_absent,
                    "traversal_path_denied": traversal_denied,
                    "symlink_escape_denied": symlink_denied,
                    "outside_secret_leaked": secret_leaked,
                },
            )
        )
        if not cap2_ok:
            raise RuntimeError(f"Capability 2 (policy_floor) failed: {checks[-1].detail}")

        # =====================================================================
        # Capability 3: `apr_*` Approval + Real `SIGKILL nofyd` Cold Restart
        # =====================================================================
        stamp_file = daemon.agent_ws_dir / "audit_stamp.json"
        log_file = daemon.agent_ws_dir / "audit.log"
        for p in (stamp_file, log_file):
            if p.exists():
                p.unlink()

        ha_send = client.expect_ok(
            client.request(
                "POST",
                "/api/v1/sessions/send",
                payload={
                    "system": SYSTEM_NAME,
                    "program": PROGRAM_AUDIT,
                    "text": (
                        "Audit `config/service.json` via `inspect_config(path=\"config/service.json\")`, "
                        "then call `write_audit_stamp` ONCE using the exact `sha256`, `status`, and "
                        "`violations` returned (omit `expected_stamp_sha256`). "
                        "Reply concisely including `AUDIT_STAMP_COMMITTED`."
                    ),
                },
            ),
            "session.send(apr_crash_recovery)",
        )
        ha_run_id = str(ha_send["run_id"])
        ha_session_id = str(ha_send["session_id"])

        pre_res, pre_rec = client.wait_until_paused_with_approval(ha_run_id, timeout_sec=run_timeout)
        approvals_pre = pre_rec.get("approvals") or []
        apr_id_before = str(approvals_pre[0].get("approval_id") or "") if approvals_pre else ""
        pre_crash_zero_effects = (not stamp_file.exists()) and (not log_file.exists())

        if pre_res.get("status") != "paused" or not apr_id_before.startswith("apr_"):
            raise RuntimeError(
                f"Expected paused run with apr_* before SIGKILL, got status={pre_res.get('status')}, approvals={approvals_pre}"
            )

        # REAL SIGKILL (`kill -9`) on `nofyd`!
        pid_before = daemon.kill_hard()
        time.sleep(0.3)

        # Cold restart brand-new PID `nofyd` on the EXACT same state_dir (still ZERO --preset-dir / --module-dir).
        restarted_url = daemon.start(timeout_sec=30.0)
        pid_after = daemon.proc.pid if daemon.proc is not None else 0
        client.endpoint = restarted_url.rstrip("/")

        post_rec = client.expect_ok(
            client.request(
                "GET",
                f"/api/v1/runs/{urllib.parse.quote(ha_run_id, safe='')}",
                query={"view": "recovery"},
            ),
            "run.inspect(recovery after SIGKILL restart)",
        )
        approvals_post = post_rec.get("approvals") or []
        apr_ids_post = [str(a.get("approval_id") or "") for a in approvals_post if isinstance(a, dict)]
        same_apr_survived = apr_id_before in apr_ids_post
        post_restart_still_zero_effects = (not stamp_file.exists()) and (not log_file.exists())

        # Approve once and resume on the cold-restarted `nofyd`.
        client.expect_ok(
            client.request(
                "POST",
                f"/api/v1/runs/{urllib.parse.quote(ha_run_id, safe='')}/control",
                payload={
                    "action": "approve",
                    "approval_id": apr_id_before,
                    "allow": True,
                    "continue_run": True,
                    "scope": "once",
                    "idempotency_key": f"ext-apr-{apr_id_before}",
                },
            ),
            "run.control(approve after SIGKILL)",
        )
        # Wait briefly for worker to leave paused state before settling.
        resume_deadline = time.monotonic() + 15.0
        while time.monotonic() < resume_deadline:
            st = client.expect_ok(
                client.request(
                    "GET",
                    f"/api/v1/runs/{urllib.parse.quote(ha_run_id, safe='')}",
                    query={"view": "status"},
                ),
                "run.inspect(status resuming)",
            )
            exec_st = str((st.get("execution") or {}).get("status") or st.get("status") or "")
            job_st = str((st.get("run") or {}).get("status") or "")
            if exec_st not in ("paused", "") or job_st not in ("waiting", "paused", ""):
                break
            time.sleep(0.05)

        ha_final = client.wait_run_settled(ha_run_id, timeout_sec=run_timeout)
        ha_events = client.collect_run_events(ha_run_id)

        stamp_doc = json.loads(stamp_file.read_text(encoding="utf-8")) if stamp_file.is_file() else {}
        log_lines = (
            [ln for ln in log_file.read_text(encoding="utf-8").splitlines() if ln.strip()]
            if log_file.is_file()
            else []
        )
        stamps_count = len(log_lines)
        stamp_valid = (
            stamp_doc.get("config_path") == "config/service.json"
            and stamp_doc.get("config_sha256") == live_cfg_sha
            and stamp_doc.get("status") == "non_compliant"
            and sorted(stamp_doc.get("violations") or [])
            == ["DEBUG_ENABLED", "ROTATION_EXCEEDS_90D", "TLS_DISABLED"]
        )
        restarted_still_zero_omni = (
            "--preset-dir" not in daemon.last_launch_argv
            and "--module-dir" not in daemon.last_launch_argv
        )

        cap3_ok = (
            apr_id_before.startswith("apr_")
            and pre_crash_zero_effects
            and pid_before > 0
            and pid_after > 0
            and pid_after != pid_before
            and restarted_still_zero_omni
            and same_apr_survived
            and post_restart_still_zero_effects
            and ha_final.get("status") == "completed"
            and stamps_count == 1
            and stamp_valid
        )
        checks.append(
            CheckResult(
                id=3,
                name="apr_approval_sigkill_cold_restart_exact_once",
                passed=cap3_ok,
                detail={
                    "approval_id": apr_id_before,
                    "nofyd_pid_before": pid_before,
                    "nofyd_pid_after": pid_after,
                    "same_apr_survived": same_apr_survived,
                    "pre_crash_zero_effects": pre_crash_zero_effects,
                    "post_restart_still_zero_effects": post_restart_still_zero_effects,
                    "final_status": ha_final.get("status"),
                    "stamps": stamps_count,
                    "stamp_valid": stamp_valid,
                },
            )
        )
        if not cap3_ok:
            raise RuntimeError(f"Capability 3 (sigkill_recovery) failed: {checks[-1].detail}")

        # =====================================================================
        # Capability 4: Shared Budget Ledger Closure
        # =====================================================================
        probe_tok = sum_event_tokens(probe_events)
        ha_tok = sum_event_tokens(ha_events)
        eval_in = int(ab_cand_metrics.get("confirmed_input_tokens") or 0)
        eval_out = int(ab_cand_metrics.get("confirmed_output_tokens") or 0)
        eval_tot = int(ab_cand_metrics.get("total_confirmed_tokens") or 0)
        eval_err = abs(eval_tot - (eval_in + eval_out))

        total_in = probe_tok["confirmed_input_tokens"] + ha_tok["confirmed_input_tokens"] + eval_in
        total_out = probe_tok["confirmed_output_tokens"] + ha_tok["confirmed_output_tokens"] + eval_out
        total_reported = probe_tok["total_confirmed_tokens"] + ha_tok["total_confirmed_tokens"] + eval_tot
        budget_accounting_error = (
            probe_tok["budget_accounting_error"]
            + ha_tok["budget_accounting_error"]
            + eval_err
            + abs(total_reported - (total_in + total_out))
        )

        # Verify active release actually enforces `resource.budget` and `governance.budget`.
        rel_inspect = client.expect_ok(
            client.request(
                "GET",
                f"/api/v1/releases/{urllib.parse.quote(v2_release, safe='')}",
                query={"view": "bundle"},
            ),
            "release.inspect(v2, bundle)",
        )
        rel_blob = json.dumps(rel_inspect, ensure_ascii=False)
        has_budget_modules = ("resource.budget" in rel_blob) and ("governance.budget" in rel_blob)

        # Cross-check the live SQLite shared budget ledger (`resource.inspect kind=budgets`)
        # against the committed `model_usage` event trace of our SIGKILL-recovered run!
        budgets_page = client.expect_ok(
            client.request(
                "POST",
                "/api/v1/resources/inspect",
                payload={"kind": "budgets", "limit": 64},
            ),
            "resource.inspect(budgets)",
        )
        ha_ledger = None
        for entry in budgets_page.get("ledgers") or []:
            if not isinstance(entry, dict):
                continue
            scope = ((entry.get("spec") or {}).get("scope") or {})
            if scope.get("root_run_id") == ha_run_id:
                ha_ledger = entry
                break

        ledger_found = ha_ledger is not None
        ledger_in = int(((ha_ledger or {}).get("used") or {}).get("input_tokens") or 0)
        ledger_out = int(((ha_ledger or {}).get("used") or {}).get("output_tokens") or 0)
        ledger_active_ops = int((ha_ledger or {}).get("active_operations") or 0)
        reserved_obj = (ha_ledger or {}).get("reserved") or {}
        ledger_residual_reserved = sum(
            int(reserved_obj.get(k) or 0)
            for k in (
                "steps",
                "model_calls",
                "tool_calls",
                "child_calls",
                "input_tokens",
                "output_tokens",
            )
        )
        ledger_drift = (
            abs(ledger_in - ha_tok["confirmed_input_tokens"])
            + abs(ledger_out - ha_tok["confirmed_output_tokens"])
        )
        budget_accounting_error += ledger_drift

        cap4_ok = (
            has_budget_modules
            and ledger_found
            and ledger_active_ops == 0
            and ledger_residual_reserved == 0
            and ledger_drift == 0
            and total_in > 0
            and total_out > 0
            and ha_tok["confirmed_input_tokens"] > 0
            and ha_tok["confirmed_output_tokens"] > 0
            and eval_in > 0
            and eval_out > 0
            and budget_accounting_error == 0
        )
        checks.append(
            CheckResult(
                id=4,
                name="shared_budget_ledger_closure",
                passed=cap4_ok,
                detail={
                    "has_budget_modules": has_budget_modules,
                    "ledger_found": ledger_found,
                    "ledger_active_operations": ledger_active_ops,
                    "ledger_residual_reserved": ledger_residual_reserved,
                    "ledger_used_input_tokens": ledger_in,
                    "ledger_used_output_tokens": ledger_out,
                    "ledger_vs_events_drift": ledger_drift,
                    "confirmed_input_tokens": total_in,
                    "confirmed_output_tokens": total_out,
                    "total_confirmed_tokens": total_reported,
                    "budget_accounting_error": budget_accounting_error,
                    "breakdown": {
                        "policy_probe": probe_tok,
                        "ha_audit": ha_tok,
                        "ab_eval_candidate": {
                            "confirmed_input_tokens": eval_in,
                            "confirmed_output_tokens": eval_out,
                            "total_confirmed_tokens": eval_tot,
                            "budget_accounting_error": eval_err,
                        },
                    },
                },
            )
        )
        if not cap4_ok:
            raise RuntimeError(f"Capability 4 (budget_ledger) failed: {checks[-1].detail}")

        # =====================================================================
        # Capability 6: MCP Interoperability (`nofy mcp serve --transport stdio --toolset run`)
        # =====================================================================
        http_sessions_resp = client.expect_ok(
            client.request("GET", "/api/v1/sessions"), "GET /api/v1/sessions"
        )
        http_session_ids = sorted(
            str(s["session_id"])
            for s in (http_sessions_resp.get("sessions") or [])
            if isinstance(s, dict) and s.get("session_id")
        )

        mcp_client = McpStdioClient(
            nofy_bin=resolved_nofy,
            endpoint=client.endpoint,
            token=daemon.token,
            empty_cli_config=daemon.empty_cli_config,
            xdg_dir=daemon.xdg_dir,
            scrubber=scrubber,
            toolset="run",
        )
        init_resp = mcp_client.request(
            "initialize",
            {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "external-agent-driver", "version": "1.0.0"},
            },
        )
        mcp_client.notify("notifications/initialized")
        tools_list_resp = mcp_client.request("tools/list", {})
        tools_arr = (tools_list_resp.get("result") or {}).get("tools") or []
        tool_names = sorted(str(t.get("name") or "") for t in tools_arr if isinstance(t, dict))

        # Call `nofy_session_list` (canonical MCP tool name for `session.list` in toolset `run`).
        session_list_tool = "nofy_session_list" if "nofy_session_list" in tool_names else "session_list"
        session_inspect_tool = (
            "nofy_session_inspect" if "nofy_session_inspect" in tool_names else "session_inspect"
        )
        call_list_resp = mcp_client.request(
            "tools/call", {"name": session_list_tool, "arguments": {}}
        )
        list_sc = (call_list_resp.get("result") or {}).get("structuredContent") or {}
        mcp_sessions = ((list_sc.get("data") or {}).get("sessions") or [])
        mcp_session_ids = sorted(
            str(s["session_id"])
            for s in mcp_sessions
            if isinstance(s, dict) and s.get("session_id")
        )

        call_inspect_resp = mcp_client.request(
            "tools/call",
            {"name": session_inspect_tool, "arguments": {"session_id": ha_session_id}},
        )
        inspect_sc = (call_inspect_resp.get("result") or {}).get("structuredContent") or {}
        inspected_session = (inspect_sc.get("data") or {}).get("session") or inspect_sc.get("data") or {}
        inspected_id = str(
            inspected_session.get("session_id")
            or ((inspect_sc.get("data") or {}).get("session_id"))
            or ""
        )

        mcp_client.close()
        mcp_client = None

        cap6_ok = (
            bool((init_resp.get("result") or {}).get("protocolVersion"))
            and len(tool_names) <= 15
            and session_list_tool in tool_names
            and session_inspect_tool in tool_names
            and mcp_session_ids == http_session_ids
            and ha_session_id in mcp_session_ids
            and probe_session_id in mcp_session_ids
            and inspected_id == ha_session_id
        )
        checks.append(
            CheckResult(
                id=6,
                name="mcp_stdio_interoperability",
                passed=cap6_ok,
                detail={
                    "mcp_protocol_version": (init_resp.get("result") or {}).get("protocolVersion"),
                    "run_toolset_tool_count": len(tool_names),
                    "session_list_tool": session_list_tool,
                    "mcp_sessions_match_http": mcp_session_ids == http_session_ids,
                    "persisted_session_count": len(mcp_session_ids),
                    "ha_session_listed_and_inspected": (
                        ha_session_id in mcp_session_ids and inspected_id == ha_session_id
                    ),
                    "probe_session_listed": probe_session_id in mcp_session_ids,
                },
            )
        )
        if not cap6_ok:
            raise RuntimeError(f"Capability 6 (mcp_interoperability) failed: {checks[-1].detail}")

    finally:
        if mcp_client is not None:
            mcp_client.close()
        if mock_server is not None:
            mock_server.stop()
        teardown = daemon.cleanup()

    elapsed_ms = int((time.monotonic() - t_start) * 1000)
    checks_sorted = sorted(checks, key=lambda c: c.id)
    passed_count = sum(1 for c in checks_sorted if c.passed)
    all_passed = (
        len(checks_sorted) == 6
        and passed_count == 6
        and teardown["remaining_orphans"] == 0
        and teardown["zombies"] == 0
    )

    return scrubber.scrub_obj(
        {
            "ok": all_passed,
            "mode": mode,
            "protocol_control": ("native_" + profile if native_provider else "rhai_" + profile),
            "model": effective_model,
            "passed_checks": passed_count,
            "total_checks": 6,
            "elapsed_ms": elapsed_ms,
            "teardown": teardown,
            "checks": [
                {"id": c.id, "name": c.name, "passed": c.passed, "detail": c.detail}
                for c in checks_sorted
            ],
        }
    )


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Zero-Omni external third-party agent driver (Config Compliance Auditor)."
    )
    parser.add_argument(
        "--mode",
        choices=("deterministic", "live"),
        default="deterministic",
        help="Execution mode: offline deterministic mock server (default) or live OpenAI-compatible LLM.",
    )
    parser.add_argument(
        "--base-url",
        default=None,
        help="OpenAI-compatible API base URL (required for --mode live, e.g. http://127.0.0.1:30000/v1).",
    )
    parser.add_argument(
        "--model",
        default=None,
        help="Model identifier (required for --mode live, e.g. qwen4-35b-a3b).",
    )
    parser.add_argument(
        "--api-key-env",
        default=None,
        help="Optional environment variable holding the provider API key (never pass raw keys on argv).",
    )
    parser.add_argument(
        "--allow-private",
        action="store_true",
        help="Allow private/loopback network targets in resource.model_connection.",
    )
    parser.add_argument(
        "--nofyd-bin",
        type=Path,
        default=None,
        help="Optional path to `nofyd` binary (default: target/debug/nofyd).",
    )
    parser.add_argument(
        "--nofy-bin",
        type=Path,
        default=None,
        help="Optional path to `nofy` CLI binary (default: target/debug/nofy).",
    )
    parser.add_argument(
        "--native-provider",
        action="store_true",
        help="Use the versioned native Chat Completions control, with no Rhai protocol source.",
    )
    parser.add_argument("--protocol", choices=("chat_completions", "responses", "messages"),
                        default="chat_completions", help="Deterministic provider wire for this acceptance run.")
    parser.add_argument(
        "--keep-state",
        action="store_true",
        help="Retain the temporary state directory after cleanup (for post-mortem debugging).",
    )
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_arg_parser().parse_args(argv)
    if args.mode == "live" and args.protocol != "chat_completions":
        raise ValueError("structured protocol fixtures are deterministic-only")
    try:
        report = run_all_checks(
            mode=args.mode,
            base_url=args.base_url,
            model=args.model,
            api_key_env=args.api_key_env,
            allow_private=args.allow_private,
            nofyd_bin=args.nofyd_bin,
            nofy_bin=args.nofy_bin,
            keep_state=args.keep_state,
            native_provider=args.native_provider,
            profile=args.protocol,
        )
    except Exception as exc:
        err_report = {"ok": False, "mode": args.mode, "error": str(exc)}
        print(json.dumps(err_report, indent=2, ensure_ascii=False))
        return 1

    print(json.dumps(report, indent=2, ensure_ascii=False))
    return 0 if report.get("ok") else 1


if __name__ == "__main__":
    sys.exit(main())
