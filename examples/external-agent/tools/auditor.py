#!/usr/bin/env python3
"""Standalone external Python tool package for the Zero-Omni Config Compliance Auditor.

Completely independent of `modules/workspace/files` and `presets/main-agent`.
Exposes two FD-confined tools invoked by Nofy `tool.process`:
  1. `inspect_config` (read_only): strict relative-path & O_NOFOLLOW JSON config inspection.
  2. `write_audit_stamp` (non_idempotent): CAS-checked atomic `audit_stamp.json` write +
     single-line JSONL append to `audit.log`.
"""
from __future__ import annotations

from contextlib import contextmanager
import errno
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import sys
from typing import Any, Iterator
import uuid

MANIFEST_PATH = Path(__file__).with_name("manifest.json")
MANIFEST = json.loads(MANIFEST_PATH.read_text(encoding="utf-8"))
LIMITS = MANIFEST["limits"]
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
STAMP_FILENAME = "audit_stamp.json"
LOG_FILENAME = "audit.log"


class ToolFailure(Exception):
    """Structured domain or confinement error returned in the tool output envelope."""

    def __init__(self, code: str, message: str, *, effect: str = "none") -> None:
        super().__init__(message)
        self.code = code
        self.effect = effect


def _check_text(value: Any, field: str) -> str:
    if type(value) is not str or "\x00" in value:
        raise ToolFailure("invalid_input", f"{field} must be a UTF-8 string without NUL bytes")
    try:
        value.encode("utf-8")
    except UnicodeError:
        raise ToolFailure("invalid_input", f"{field} contains invalid Unicode") from None
    return value


def _validate_relative_path(raw_path: Any) -> list[str]:
    path = _check_text(raw_path, "path")
    encoded = path.encode("utf-8")
    if (
        not encoded
        or len(encoded) > LIMITS["max_path_bytes"]
        or path.startswith("/")
        or "\\" in path
        or any(ord(ch) < 32 or ord(ch) == 127 for ch in path)
    ):
        raise ToolFailure(
            "path_denied",
            "Path must be a canonical relative POSIX path inside the workspace",
        )
    parts = path.split("/")
    if len(parts) > 32:
        raise ToolFailure("path_denied", "Path nesting exceeds allowed depth")
    if ":" in parts[0]:
        raise ToolFailure("path_denied", "Drive-prefixed or scheme paths are forbidden")
    for part in parts:
        if part in ("", ".", "..") or len(part.encode("utf-8")) > 255:
            raise ToolFailure(
                "path_denied",
                "Path traversal ('..'), '.', or empty segments are forbidden",
            )
    return parts


def _file_version(info: os.stat_result) -> tuple[int, ...]:
    return (
        info.st_dev,
        info.st_ino,
        info.st_size,
        info.st_mtime_ns,
        info.st_ctime_ns,
        info.st_mode,
        info.st_uid,
        info.st_gid,
        info.st_nlink,
    )


class ConfinedWorkspace:
    """FD-relative workspace accessor enforcing O_NOFOLLOW at every directory and file hop."""

    def __init__(self, root: str | None) -> None:
        if not root or not os.path.isabs(root):
            raise ToolFailure(
                "workspace_unavailable",
                "NOFY_DIRECTORY_WORKSPACE must be set to an absolute directory path",
            )
        self.root = root
        self.effect = "none"

    @contextmanager
    def open_root(self) -> Iterator[int]:
        flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
        try:
            root_fd = os.open(self.root, flags)
        except OSError as exc:
            if exc.errno == errno.ELOOP:
                raise ToolFailure("symlink_denied", "Workspace root must not be a symlink") from None
            raise ToolFailure("workspace_unavailable", f"Cannot open workspace root (errno {exc.errno})") from None
        try:
            yield root_fd
        finally:
            os.close(root_fd)

    @contextmanager
    def open_parent(self, parts: list[str]) -> Iterator[tuple[int, str]]:
        flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC
        with self.open_root() as root_fd:
            current = os.dup(root_fd)
            try:
                for segment in parts[:-1]:
                    try:
                        nxt = os.open(segment, flags, dir_fd=current)
                    except OSError as exc:
                        if exc.errno in (errno.ELOOP, errno.ENOTDIR):
                            raise ToolFailure(
                                "symlink_denied",
                                f"Directory component '{segment}' is a symlink or non-directory",
                            ) from None
                        if exc.errno == errno.ENOENT:
                            raise ToolFailure("not_found", f"Directory component '{segment}' does not exist") from None
                        raise ToolFailure("filesystem_error", f"Failed opening directory '{segment}' (errno {exc.errno})") from None
                    os.close(current)
                    current = nxt
                yield current, parts[-1]
            finally:
                os.close(current)

    @contextmanager
    def lock_dir(self, dir_fd: int, *, exclusive: bool = False) -> Iterator[None]:
        fcntl.flock(dir_fd, fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH)
        try:
            yield
        finally:
            fcntl.flock(dir_fd, fcntl.LOCK_UN)

    def read_regular_at(self, parent_fd: int, name: str, *, allow_missing: bool = False) -> tuple[bytes, os.stat_result] | None:
        flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC
        try:
            fd = os.open(name, flags, dir_fd=parent_fd)
        except OSError as exc:
            if exc.errno == errno.ENOENT and allow_missing:
                return None
            if exc.errno == errno.ELOOP:
                raise ToolFailure("symlink_denied", f"Refusing to follow symlink '{name}'") from None
            if exc.errno == errno.ENOENT:
                raise ToolFailure("not_found", f"File '{name}' does not exist") from None
            raise ToolFailure("filesystem_error", f"Cannot open file '{name}' (errno {exc.errno})") from None
        try:
            before = os.fstat(fd)
            if not stat.S_ISREG(before.st_mode):
                raise ToolFailure("unsupported_file", f"'{name}' is not a regular file")
            max_bytes = LIMITS["max_file_bytes"]
            if before.st_size > max_bytes:
                raise ToolFailure("file_limit", f"'{name}' exceeds max_file_bytes ({max_bytes})")
            chunks: list[bytes] = []
            total = 0
            while True:
                chunk = os.read(fd, min(65536, max_bytes + 1 - total))
                if not chunk:
                    break
                total += len(chunk)
                if total > max_bytes:
                    raise ToolFailure("file_limit", f"'{name}' exceeds max_file_bytes ({max_bytes})")
                chunks.append(chunk)
            if _file_version(before) != _file_version(os.fstat(fd)):
                raise ToolFailure("unstable_file", f"'{name}' changed concurrently during read")
            return b"".join(chunks), before
        finally:
            os.close(fd)

    def read_relative(self, rel_path: str) -> tuple[bytes, str]:
        parts = _validate_relative_path(rel_path)
        with self.open_parent(parts) as (parent_fd, leaf), self.lock_dir(parent_fd, exclusive=False):
            snap = self.read_regular_at(parent_fd, leaf, allow_missing=False)
            assert snap is not None
            raw, _ = snap
            return raw, hashlib.sha256(raw).hexdigest()


def evaluate_compliance(config: dict[str, Any]) -> tuple[str, list[str]]:
    """Deterministic compliance policy rules evaluated over service config JSON."""
    violations: list[str] = []
    if config.get("tls_enabled") is not True:
        violations.append("TLS_DISABLED")
    if config.get("auth_required") is not True:
        violations.append("AUTH_DISABLED")
    if config.get("debug_mode") is True:
        violations.append("DEBUG_ENABLED")
    rotation = config.get("secret_rotation_days")
    if type(rotation) is not int or rotation < 1 or rotation > 90:
        violations.append("ROTATION_EXCEEDS_90D")
    violations.sort()
    status = "compliant" if not violations else "non_compliant"
    return status, violations


def op_inspect_config(workspace: ConfinedWorkspace, args: dict[str, Any]) -> dict[str, Any]:
    rel_path = args["path"]
    raw, digest = workspace.read_relative(rel_path)
    if b"\x00" in raw:
        raise ToolFailure("invalid_config", "Configuration file must be UTF-8 text without NUL bytes")
    try:
        decoded = raw.decode("utf-8")
        parsed = json.loads(decoded)
    except (UnicodeError, ValueError) as exc:
        raise ToolFailure("invalid_config", f"Configuration file is not valid UTF-8 JSON: {exc}") from None
    if not isinstance(parsed, dict):
        raise ToolFailure("invalid_config", "Configuration JSON root must be an object")

    status, violations = evaluate_compliance(parsed)
    return {
        "path": rel_path,
        "sha256": digest,
        "size_bytes": len(raw),
        "service": str(parsed.get("service", "")),
        "environment": str(parsed.get("environment", "")),
        "status": status,
        "compliant": status == "compliant",
        "violations": violations,
        "config": parsed,
    }


def _stat_no_follow(dir_fd: int, name: str) -> os.stat_result | None:
    try:
        return os.stat(name, dir_fd=dir_fd, follow_symlinks=False)
    except FileNotFoundError:
        return None


def op_write_audit_stamp(workspace: ConfinedWorkspace, args: dict[str, Any]) -> dict[str, Any]:
    config_path = _check_text(args["config_path"], "config_path")
    config_sha = _check_text(args["config_sha256"], "config_sha256")
    status = _check_text(args["status"], "status")
    summary = _check_text(args["summary"], "summary").strip()
    violations_raw = args["violations"]

    if not SHA256_RE.fullmatch(config_sha):
        raise ToolFailure("invalid_input", "config_sha256 must be a lowercase 64-hex SHA-256")
    if status not in ("compliant", "non_compliant"):
        raise ToolFailure("invalid_input", "status must be 'compliant' or 'non_compliant'")
    if not summary or len(summary) > 2048:
        raise ToolFailure("invalid_input", "summary must be a non-empty string up to 2048 characters")
    if type(violations_raw) is not list or len(violations_raw) > 64:
        raise ToolFailure("invalid_input", "violations must be an array of up to 64 strings")
    cleaned_violations: list[str] = []
    for item in violations_raw:
        text = _check_text(item, "violations[]").strip()
        if not text or len(text) > 128:
            raise ToolFailure("invalid_input", "Each violation code must be 1..128 characters")
        cleaned_violations.append(text)
    normalized_violations = sorted(set(cleaned_violations))

    expected_stamp_sha = args.get("expected_stamp_sha256")
    if expected_stamp_sha is not None:
        expected_stamp_sha = _check_text(expected_stamp_sha, "expected_stamp_sha256")
        if not SHA256_RE.fullmatch(expected_stamp_sha):
            raise ToolFailure("invalid_input", "expected_stamp_sha256 must be a lowercase 64-hex SHA-256")

    # 1. CAS check against the live target configuration file inside the confined workspace.
    _, live_config_sha = workspace.read_relative(config_path)
    if live_config_sha != config_sha:
        raise ToolFailure(
            "config_cas_mismatch",
            f"Live SHA-256 of '{config_path}' ({live_config_sha}) does not match config_sha256 ({config_sha})",
        )

    stamp_doc = {
        "schema_version": 1,
        "config_path": config_path,
        "config_sha256": config_sha,
        "status": status,
        "violations": normalized_violations,
        "summary": summary,
    }
    stamp_bytes = (json.dumps(stamp_doc, indent=2, sort_keys=True, ensure_ascii=False) + "\n").encode("utf-8")
    stamp_sha = hashlib.sha256(stamp_bytes).hexdigest()

    with workspace.open_root() as root_fd, workspace.lock_dir(root_fd, exclusive=True):
        # 2. CAS check on audit_stamp.json (create-only when expected_stamp_sha256 is omitted).
        existing = workspace.read_regular_at(root_fd, STAMP_FILENAME, allow_missing=True)
        previous_sha = hashlib.sha256(existing[0]).hexdigest() if existing is not None else None
        if expected_stamp_sha is None:
            if previous_sha is not None:
                raise ToolFailure(
                    "conflict",
                    "audit_stamp.json already exists; supply expected_stamp_sha256 to replace it",
                )
        elif expected_stamp_sha != previous_sha:
            raise ToolFailure(
                "conflict",
                f"audit_stamp.json SHA-256 ({previous_sha}) does not match expected_stamp_sha256 ({expected_stamp_sha})",
            )

        # 3. Atomic stage + fsync + publish of audit_stamp.json.
        tmp_name = f".audit-stamp-{uuid.uuid4().hex}.tmp"
        tmp_fd: int | None = None
        staged_stat: os.stat_result | None = None
        try:
            tmp_fd = os.open(
                tmp_name,
                os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC,
                0o644,
                dir_fd=root_fd,
            )
            staged_stat = os.fstat(tmp_fd)
            view = memoryview(stamp_bytes)
            while view:
                written = os.write(tmp_fd, view)
                if written <= 0:
                    raise ToolFailure("write_failed", "No progress writing staged audit stamp")
                view = view[written:]
            os.fsync(tmp_fd)
            os.close(tmp_fd)
            tmp_fd = None

            if existing is None:
                try:
                    os.link(tmp_name, STAMP_FILENAME, src_dir_fd=root_fd, dst_dir_fd=root_fd, follow_symlinks=False)
                except FileExistsError:
                    raise ToolFailure("conflict", "audit_stamp.json was created concurrently") from None
            else:
                os.replace(tmp_name, STAMP_FILENAME, src_dir_fd=root_fd, dst_dir_fd=root_fd)
            workspace.effect = "committed_unconfirmed"
            os.fsync(root_fd)
        finally:
            if tmp_fd is not None:
                os.close(tmp_fd)
            if staged_stat is not None:
                leftover = _stat_no_follow(root_fd, tmp_name)
                if leftover is not None and (leftover.st_dev, leftover.st_ino) == (staged_stat.st_dev, staged_stat.st_ino):
                    try:
                        os.unlink(tmp_name, dir_fd=root_fd)
                        os.fsync(root_fd)
                    except OSError:
                        pass

        # 4. Append strictly one JSONL audit record to audit.log (O_NOFOLLOW prevents symlink escape).
        log_record = {
            "event": "audit_stamp_written",
            "config_path": config_path,
            "config_sha256": config_sha,
            "stamp_sha256": stamp_sha,
            "status": status,
            "violations": normalized_violations,
        }
        log_line = (json.dumps(log_record, sort_keys=True, ensure_ascii=False, separators=(",", ":")) + "\n").encode("utf-8")
        try:
            log_fd = os.open(
                LOG_FILENAME,
                os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_NOFOLLOW | os.O_CLOEXEC,
                0o644,
                dir_fd=root_fd,
            )
        except OSError as exc:
            if exc.errno == errno.ELOOP:
                raise ToolFailure("symlink_denied", "audit.log must not be a symlink", effect="partial") from None
            raise ToolFailure("filesystem_error", f"Cannot open audit.log (errno {exc.errno})", effect="partial") from None
        try:
            log_stat = os.fstat(log_fd)
            if not stat.S_ISREG(log_stat.st_mode):
                raise ToolFailure("unsupported_file", "audit.log must be a regular file", effect="partial")
            view = memoryview(log_line)
            while view:
                written = os.write(log_fd, view)
                if written <= 0:
                    raise ToolFailure("write_failed", "No progress appending audit.log", effect="partial")
                view = view[written:]
            os.fsync(log_fd)
        finally:
            os.close(log_fd)
        os.fsync(root_fd)

        log_snap = workspace.read_regular_at(root_fd, LOG_FILENAME, allow_missing=False)
        assert log_snap is not None
        log_entries = sum(1 for ln in log_snap[0].decode("utf-8").splitlines() if ln.strip())

    return {
        "stamp_path": STAMP_FILENAME,
        "stamp_sha256": stamp_sha,
        "previous_stamp_sha256": previous_sha,
        "log_path": LOG_FILENAME,
        "log_entries": log_entries,
        "config_path": config_path,
        "config_sha256": config_sha,
        "status": status,
        "violations": normalized_violations,
    }


OPERATIONS = {
    "inspect_config": op_inspect_config,
    "write_audit_stamp": op_write_audit_stamp,
}


def _strict_pairs(items: list[tuple[str, Any]]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for key, val in items:
        if key in out:
            raise ToolFailure("invalid_input", f"Duplicate JSON key: {key}")
        out[key] = val
    return out


def handle(operation: str, args: Any, root: str | None) -> dict[str, Any]:
    workspace: ConfinedWorkspace | None = None
    try:
        if operation not in OPERATIONS:
            raise ToolFailure("invalid_operation", "Operation must be a declared tool argument")
        schema = MANIFEST["tools"][operation]["contract"]["input_schema"]
        if type(args) is not dict:
            raise ToolFailure("invalid_input", "Tool arguments must be a JSON object")
        allowed_keys = set(schema["properties"].keys())
        required_keys = set(schema.get("required", []))
        unknown_keys = set(args.keys()) - allowed_keys
        missing_keys = required_keys - set(args.keys())
        if unknown_keys or missing_keys:
            raise ToolFailure(
                "invalid_input",
                f"Invalid tool arguments (missing={sorted(missing_keys)}, unknown={sorted(unknown_keys)})",
            )
        workspace = ConfinedWorkspace(root)
        payload = {"ok": True, "result": OPERATIONS[operation](workspace, args)}
        encoded = json.dumps(payload, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        if len(encoded) > LIMITS["max_output_bytes"]:
            raise ToolFailure("output_limit", "Tool response exceeds max_output_bytes")
        return payload
    except ToolFailure as err:
        eff = err.effect if err.effect != "none" else (workspace.effect if workspace else "none")
        return {
            "ok": False,
            "error": {
                "code": err.code,
                "message": str(err),
                "effect": eff,
            },
        }
    except OSError as exc:
        return {
            "ok": False,
            "error": {
                "code": "filesystem_error",
                "message": f"Filesystem operation failed (errno {exc.errno})",
                "effect": workspace.effect if workspace else "none",
            },
        }


def main() -> None:
    try:
        raw = sys.stdin.buffer.read(LIMITS["max_input_bytes"] + 1)
        if len(raw) > LIMITS["max_input_bytes"]:
            raise ToolFailure("input_limit", "Tool input exceeds max_input_bytes")
        args = json.loads(
            raw.decode("utf-8"),
            object_pairs_hook=_strict_pairs,
            parse_constant=lambda _: (_ for _ in ()).throw(
                ToolFailure("invalid_input", "Non-finite JSON numbers are forbidden")
            ),
        )
        operation = sys.argv[1] if len(sys.argv) == 2 else ""
        response = handle(operation, args, os.environ.get("NOFY_DIRECTORY_WORKSPACE"))
    except (ToolFailure, ValueError, UnicodeError) as exc:
        code = exc.code if isinstance(exc, ToolFailure) else "invalid_input"
        response = {
            "ok": False,
            "error": {
                "code": code,
                "message": str(exc),
                "effect": "none",
            },
        }
    sys.stdout.write(json.dumps(response, ensure_ascii=False, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    main()
