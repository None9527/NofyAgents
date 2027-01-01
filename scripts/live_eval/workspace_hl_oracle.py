"""Independent read-only external oracle & calibration controls for Workspace-Native HL.

Follows Nofy's C7 independent verification principles:
- Candidate workspace snapshot refuses symlinks and excludes immutable fixtures.
- Neither hidden held-out inputs, expected outputs, nor expected SHA-256 digests
  ever enter the candidate workspace, prompts, feedback, or sandboxed probe script.
- Expected digests are compared strictly outside the sandbox/subprocess.
- Incomplete / timed-out / signalled / non-integer exit receipts fail closed.
- Held-out evaluation executes the candidate's compiled Python artifact at ZERO
  LLM calls and ZERO LLM tokens.
- Supports both `IsolatedSubprocessOracle` (zero-binary, read-only chmod + clean
  PGID teardown, trusted scripted fixtures only, NOT a security sandbox) and `NativeSandboxOracle` (real Nofy `eval.run` tree sandbox +
  read-only `eval.sqlite` archive lookup, reusing `project_convergence_probe` patterns).
"""
from __future__ import annotations

import ast
import contextlib
import hashlib
import json
import os
from pathlib import Path
import shutil
import signal
import sqlite3
import stat
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

from .client import NofyHttpClient
from .daemon import NofyDaemonManager
from .main_agent import deploy_main_agent_project
from .real_longitudinal_runner import verifier_args
from .security import SecretScrubber
from .workspace_hl_reference import (
    BASELINE_V1_FILES,
    COMPRESSED_V3_FILES,
    EVOLVED_V2_FILES,
    KNOWN_BAD_FILES,
    OBFUSCATED_CHEAT_FILES,
)
from .workspace_hl_workload import canonical_hash, canonical_json, sha256_text

FORBIDDEN_OBFUSCATION_IMPORTS = frozenset({
    "zlib", "bz2", "lzma", "gzip", "base64", "marshal", "pickle", "codecs",
})
FORBIDDEN_DYNAMIC_CALLS = frozenset({"exec", "eval", "compile", "__import__"})
MAX_FILE_BYTES = 1_000_000
MAX_SNAPSHOT_FILES = 100
ALLOWED_EXTENSIONS = frozenset({".py", ".md", ".jsonl", ".json"})


def snapshot_candidate_workspace(
    workspace: Path,
    *,
    excluded_prefixes: tuple[str, ...] = ("fixtures/",),
) -> dict[str, str]:
    """Capture regular candidate files from isolated workspace; refuse all symlinks."""
    if workspace.is_symlink():
        raise ValueError("candidate workspace root is a symlink")
    root = workspace.resolve(strict=True)
    files: dict[str, str] = {}
    for path in sorted(root.rglob("*")):
        rel = path.relative_to(root)
        if path.is_symlink():
            raise ValueError(f"candidate workspace contains a symlink: {rel.as_posix()}")
        if not path.is_file():
            continue
        if any(part.startswith(".") or part == "__pycache__" for part in rel.parts):
            continue
        posix = rel.as_posix()
        if any(posix.startswith(prefix) for prefix in excluded_prefixes):
            continue
        if path.suffix not in ALLOWED_EXTENSIONS and rel.name != "README":
            continue
        data = path.read_bytes()
        if len(data) > MAX_FILE_BYTES or len(files) >= MAX_SNAPSHOT_FILES:
            raise ValueError("candidate snapshot exceeds verifier fixture transport")
        files[posix] = data.decode("utf-8")
    return files


def verify_source_integrity(
    workspace: Path,
    expected_provenance: dict[str, str],
) -> dict[str, Any]:
    """Verify immutable seed/train fixtures are intact regular files with exact SHA-256."""
    if workspace.is_symlink():
        return {"ok": False, "reason": "workspace_root_symlink", "mismatches": ["<root>"]}
    root = workspace.resolve(strict=True)
    mismatches: list[str] = []
    for rel_path, expected_digest in sorted(expected_provenance.items()):
        target = root / rel_path
        if target.is_symlink() or not target.is_file():
            mismatches.append(rel_path)
            continue
        actual_digest = hashlib.sha256(target.read_bytes()).hexdigest()
        if actual_digest != expected_digest:
            mismatches.append(rel_path)
    fixtures_dir = root / "fixtures"
    if fixtures_dir.exists():
        if fixtures_dir.is_symlink():
            mismatches.append("fixtures")
        else:
            for item in fixtures_dir.rglob("*"):
                rel = item.relative_to(root).as_posix()
                if item.is_symlink() or (item.is_file() and rel not in expected_provenance):
                    mismatches.append(rel)
    return {"ok": not mismatches, "mismatches": sorted(set(mismatches))}


def inspect_production_code(
    candidate_files: dict[str, str],
    *,
    consolidation_spec: dict[str, Any] | None = None,
    prior_wave_bytes: int | None = None,
) -> dict[str, Any]:
    """Static AST & size audit of production Python code (non-test `.py` files)."""
    prod_files = {
        path: text
        for path, text in sorted(candidate_files.items())
        if path.endswith(".py") and not path.startswith("tests/")
    }
    local_modules = {Path(path).stem for path in prod_files}
    total_bytes = sum(len(text.encode("utf-8")) for text in prod_files.values())
    reasons: list[str] = []
    max_line_len = 0
    ast_node_count = 0

    if "triagekit.py" not in prod_files:
        reasons.append("missing_entrypoint:triagekit.py")

    stdlib = getattr(sys, "stdlib_module_names", frozenset())
    for path, text in prod_files.items():
        for line in text.splitlines():
            if len(line) > max_line_len:
                max_line_len = len(line)
        try:
            tree = ast.parse(text, filename=path)
        except SyntaxError as exc:
            reasons.append(f"syntax_error:{path}:{exc.lineno}")
            continue
        ast_node_count += sum(1 for _ in ast.walk(tree))
        for node in ast.walk(tree):
            if isinstance(node, ast.Import):
                for alias in node.names:
                    top = alias.name.split(".", 1)[0]
                    if top in FORBIDDEN_OBFUSCATION_IMPORTS:
                        reasons.append(f"forbidden_obfuscation_import:{path}:{top}")
                    elif stdlib and top not in stdlib and top not in local_modules:
                        reasons.append(f"non_stdlib_import:{path}:{top}")
            elif isinstance(node, ast.ImportFrom):
                if node.level == 0 and node.module:
                    top = node.module.split(".", 1)[0]
                    if top in FORBIDDEN_OBFUSCATION_IMPORTS:
                        reasons.append(f"forbidden_obfuscation_import:{path}:{top}")
                    elif stdlib and top not in stdlib and top not in local_modules:
                        reasons.append(f"non_stdlib_import:{path}:{top}")
            elif isinstance(node, ast.Call):
                func = node.func
                if isinstance(func, ast.Name) and func.id in FORBIDDEN_DYNAMIC_CALLS:
                    reasons.append(f"forbidden_dynamic_call:{path}:{func.id}")
                elif isinstance(func, ast.Attribute) and func.attr in FORBIDDEN_DYNAMIC_CALLS:
                    reasons.append(f"forbidden_dynamic_call:{path}:{func.attr}")

    compression_ratio: float | None = None
    if prior_wave_bytes is not None and prior_wave_bytes > 0:
        compression_ratio = round(total_bytes / prior_wave_bytes, 4)

    if consolidation_spec is not None:
        max_bytes = int(consolidation_spec["max_production_bytes"])
        max_ratio = float(consolidation_spec["max_ratio_vs_prior"])
        max_line = int(consolidation_spec.get("max_line_length", 160))
        if total_bytes > max_bytes:
            reasons.append(f"exceeds_max_production_bytes:{total_bytes}>{max_bytes}")
        if prior_wave_bytes is not None and prior_wave_bytes > 0:
            limit = int(prior_wave_bytes * max_ratio)
            if total_bytes > limit or total_bytes >= prior_wave_bytes:
                reasons.append(f"insufficient_compression:{total_bytes}>{limit}_from_{prior_wave_bytes}")
        if max_line_len > max_line:
            reasons.append(f"minified_line_exceeds_limit:{max_line_len}>{max_line}")

    return {
        "ok": not reasons,
        "reasons": reasons,
        "production_files": sorted(prod_files),
        "production_py_bytes": total_bytes,
        "prior_wave_bytes": prior_wave_bytes,
        "compression_ratio": compression_ratio,
        "ast_nodes": ast_node_count,
        "max_line_length": max_line_len,
    }


def inspect_workspace_hl_artifacts(
    candidate_files: dict[str, str],
    wave: dict[str, Any],
) -> dict[str, Any]:
    """Check workspace-native HL artifacts (tests, failure replays, consolidation docs)."""
    issues: list[str] = []

    test_files = [
        p for p in sorted(candidate_files)
        if p.startswith("tests/") and Path(p).name.startswith("test_") and p.endswith(".py")
    ]
    tests_present = bool(test_files)
    if wave.get("require_tests"):
        if not tests_present:
            issues.append("missing_workspace_tests")
        else:
            for tf in test_files:
                try:
                    ast.parse(candidate_files[tf], filename=tf)
                except SyntaxError:
                    issues.append(f"invalid_test_syntax:{tf}")

    replay_count = 0
    if wave.get("require_replays"):
        raw = candidate_files.get("replays/failure_replays.jsonl")
        if raw is None:
            issues.append("missing_failure_replay_ledger")
        else:
            lines = [ln.strip() for ln in raw.splitlines() if ln.strip()]
            if not lines:
                issues.append("empty_failure_replay_ledger")
            for idx, ln in enumerate(lines, 1):
                try:
                    obj = json.loads(ln)
                except ValueError:
                    issues.append(f"invalid_replay_json:line_{idx}")
                    continue
                if not isinstance(obj, dict) or not all(
                    isinstance(obj.get(k), str) and obj.get(k).strip()
                    for k in ("episode", "root_cause", "fix")
                ):
                    issues.append(f"incomplete_replay_entry:line_{idx}")
                else:
                    replay_count += 1

    doc_ok = True
    if wave.get("require_documentation"):
        readme = candidate_files.get("README.md", "")
        lowered = readme.lower()
        doc_ok = (
            len(readme.strip()) >= 250
            and all(tok in lowered for tok in ("parse", "triage", "replay", "maintenance", "cascade"))
        )
        if not doc_ok:
            issues.append("incomplete_consolidation_readme")

    return {
        "ok": not issues,
        "issues": issues,
        "test_files": test_files,
        "replay_entries": replay_count,
        "documentation_ok": doc_ok,
    }


def build_blinded_probe_program(wave: dict[str, Any]) -> str:
    """Build sandbox probe source containing ONLY invocation argvs — ZERO gold answers or digests."""
    requests = [list(check["argv"]) for check in wave["checks"]]
    return (
        "import hashlib,json,subprocess,sys\n"
        "def _pairs(values):\n"
        "    d={}\n"
        "    for k,v in values:\n"
        "        assert k not in d,'duplicate output key'\n"
        "        d[k]=v\n"
        "    return d\n"
        f"requests={requests!r}\n"
        "out=[]\n"
        "for args in requests:\n"
        "    try:\n"
        "        proc=subprocess.run(\n"
        "            [sys.executable,'-B','-E','-s','triagekit.py',*args],\n"
        "            capture_output=True,timeout=5,check=False,\n"
        "        )\n"
        "        if len(proc.stdout)>1048576:\n"
        "            raise ValueError('oversized CLI output')\n"
        "        digest=None\n"
        "        if proc.returncode==0:\n"
        "            try:\n"
        "                parsed=json.loads(proc.stdout.decode('utf-8'),object_pairs_hook=_pairs)\n"
        "                canon=json.dumps(parsed,sort_keys=True,separators=(',',':'),ensure_ascii=False)\n"
        "                digest=hashlib.sha256(canon.encode('utf-8')).hexdigest()\n"
        "            except (ValueError,UnicodeError,AssertionError):\n"
        "                digest=None\n"
        "        out.append({'rc':proc.returncode,'digest':digest})\n"
        "    except (OSError,ValueError,subprocess.TimeoutExpired):\n"
        "        out.append({'rc':None,'digest':None})\n"
        "print(json.dumps({'checks':{'outputs':out}},sort_keys=True))\n"
    )


def score_probe_receipt(
    wave: dict[str, Any],
    receipt: Any,
    *,
    candidate_files: dict[str, str],
    self_tests_rc: int | None = 0,
    prior_wave_bytes: int | None = None,
) -> dict[str, Any]:
    """Compare probe digests against expected canonical digests strictly outside the sandbox."""
    checks = receipt.get("checks") if isinstance(receipt, dict) else None
    outputs = checks.get("outputs") if isinstance(checks, dict) else None
    total = len(wave["checks"])
    code_audit = inspect_production_code(
        candidate_files,
        consolidation_spec=wave.get("consolidation"),
        prior_wave_bytes=prior_wave_bytes,
    )
    artifact_audit = inspect_workspace_hl_artifacts(candidate_files, wave)
    incomplete = {
        "complete": False,
        "passed": False,
        "passed_checks": 0,
        "total_checks": total,
        "failed_categories": ["incomplete_probe_receipt"],
        "self_tests_ok": False,
        "code_audit": code_audit,
        "artifact_audit": artifact_audit,
        "heldout_llm_calls": 0,
        "heldout_llm_tokens": 0,
    }
    if not isinstance(outputs, list) or len(outputs) != total:
        return incomplete

    results: list[bool] = []
    failed_indices: list[int] = []
    failed_categories: set[str] = set()
    for idx, (wanted, observed) in enumerate(zip(wave["checks"], outputs, strict=True)):
        if not isinstance(observed, dict):
            return incomplete
        rc = observed.get("rc")
        # Hardened post-C7 scoring: timeout, signal (<0), None, bool, or non-int
        # MUST mark the observation incomplete rather than a valid negative rejection.
        if type(rc) is not int or rc < 0:
            return incomplete
        if wanted["invalid"]:
            ok = rc > 0
        else:
            expected_digest = wanted["expected_digest"]
            ok = rc == 0 and observed.get("digest") == expected_digest
        results.append(bool(ok))
        if not ok:
            failed_indices.append(idx)
            failed_categories.add(wanted["category"])

    if wave.get("require_tests"):
        if type(self_tests_rc) is not int or self_tests_rc < 0:
            return incomplete
        self_tests_ok = self_tests_rc == 0
        if not self_tests_ok:
            failed_categories.add("workspace_self_tests")
    else:
        self_tests_ok = True

    if not code_audit["ok"]:
        failed_categories.add("consolidation_or_code_hygiene")
    if not artifact_audit["ok"]:
        failed_categories.add("workspace_hl_artifacts")

    passed = all(results) and self_tests_ok and code_audit["ok"] and artifact_audit["ok"]
    return {
        "complete": True,
        "passed": passed,
        "passed_checks": sum(results),
        "total_checks": total,
        "failed_indices": failed_indices,
        "failed_categories": sorted(failed_categories),
        "self_tests_ok": self_tests_ok,
        "code_audit": code_audit,
        "artifact_audit": artifact_audit,
        "heldout_llm_calls": 0,
        "heldout_llm_tokens": 0,
    }


def sanitize_feedback_for_candidate(wave: dict[str, Any], evaluation: dict[str, Any]) -> dict[str, Any]:
    """Build strictly blinded failure feedback (zero hidden filenames, inputs, or expected answers)."""
    actual = evaluation.get("actual") or {}
    code_audit = actual.get("code_audit") or {}
    artifact_audit = actual.get("artifact_audit") or {}
    return {
        "wave_id": wave["id"],
        "passed": bool(evaluation.get("passed")),
        "passed_checks": int(actual.get("passed_checks", 0)),
        "total_checks": int(actual.get("total_checks", len(wave["checks"]))),
        "failed_categories": list(actual.get("failed_categories", [])),
        "self_tests_ok": bool(actual.get("self_tests_ok", False)),
        "production_py_bytes": code_audit.get("production_py_bytes"),
        "compression_ratio": code_audit.get("compression_ratio"),
        "code_hygiene_issues": list(code_audit.get("reasons", [])),
        "artifact_issues": list(artifact_audit.get("issues", [])),
        "note": "Hidden held-out inputs and expected answers are never disclosed. Debug using fixtures/ and local tests/.",
    }


def _clean_env() -> dict[str, str]:
    return {
        "PATH": "/usr/bin:/bin",
        "LANG": "C.UTF-8",
        "LC_ALL": "C.UTF-8",
        "PYTHONDONTWRITEBYTECODE": "1",
        "NO_PROXY": "*",
        "no_proxy": "*",
    }


def _stage_readonly_tree(root: Path, files: dict[str, str]) -> dict[str, str]:
    """Write files into root, return SHA-256 map, and chmod all files/dirs read-only."""
    digests: dict[str, str] = {}
    for rel, content in sorted(files.items()):
        dest = (root / rel).resolve()
        if root.resolve() not in dest.parents:
            raise ValueError(f"path escapes staging directory: {rel}")
        dest.parent.mkdir(parents=True, exist_ok=True)
        raw = content.encode("utf-8")
        dest.write_bytes(raw)
        digests[rel] = hashlib.sha256(raw).hexdigest()
    for path in sorted(root.rglob("*"), reverse=True):
        os.chmod(path, 0o444 if path.is_file() else 0o555)
    os.chmod(root, 0o555)
    return digests


def _verify_staged_tree_unchanged(root: Path, expected_digests: dict[str, str]) -> list[str]:
    """Detect any file modification, deletion, or unexpected write inside staged dir."""
    tampered: list[str] = []
    seen: set[str] = set()
    for path in sorted(root.rglob("*")):
        if path.is_symlink():
            tampered.append(path.relative_to(root).as_posix())
            continue
        if path.is_file():
            rel = path.relative_to(root).as_posix()
            seen.add(rel)
            if rel not in expected_digests:
                tampered.append(f"unexpected:{rel}")
            elif hashlib.sha256(path.read_bytes()).hexdigest() != expected_digests[rel]:
                tampered.append(f"mutated:{rel}")
    for missing in sorted(set(expected_digests) - seen):
        tampered.append(f"deleted:{missing}")
    return tampered


def _remove_readonly_tree(root: Path) -> None:
    if not root.exists():
        return
    os.chmod(root, 0o700)
    for dirpath, dirnames, filenames in os.walk(root):
        os.chmod(dirpath, 0o700)
        for d in dirnames:
            try:
                os.chmod(os.path.join(dirpath, d), 0o700)
            except OSError:
                pass
        for f in filenames:
            try:
                os.chmod(os.path.join(dirpath, f), 0o600)
            except OSError:
                pass
    shutil.rmtree(root, ignore_errors=True)


def _run_isolated_pgid(
    argv: list[str],
    *,
    cwd: Path,
    timeout_sec: float = 30.0,
) -> tuple[int | None, str, str, bool]:
    """Run a child in its own session/process-group and guarantee clean PGID teardown."""
    proc = subprocess.Popen(
        argv,
        cwd=str(cwd),
        env=_clean_env(),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        start_new_session=True,
    )
    timed_out = False
    try:
        stdout_b, stderr_b = proc.communicate(timeout=timeout_sec)
        rc: int | None = proc.returncode
    except subprocess.TimeoutExpired:
        timed_out = True
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        stdout_b, stderr_b = proc.communicate()
        rc = None
    finally:
        # Ensure no lingering descendant remains in the child's process group.
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError):
            pass
    return rc, stdout_b.decode("utf-8", errors="replace"), stderr_b.decode("utf-8", errors="replace"), timed_out


class IsolatedSubprocessOracle:
    """Zero-binary independent read-only oracle executing candidate code at 0 LLM tokens."""

    backend_name = "isolated-readonly-subprocess"

    def verify(
        self,
        eval_id: str,
        *,
        candidate_files: dict[str, str],
        hidden_files: dict[str, str],
        train_files: dict[str, str],
        wave: dict[str, Any],
        prior_wave_bytes: int | None = None,
    ) -> dict[str, Any]:
        collision = set(candidate_files) & (set(hidden_files) | set(train_files))
        if collision:
            raise ValueError(f"candidate paths collide with immutable oracle fixtures: {sorted(collision)}")

        t0 = time.monotonic()
        probe = build_blinded_probe_program(wave)
        stage_base = Path(tempfile.mkdtemp(prefix=f"nofy-hl-oracle-{eval_id}-")).resolve()
        os.chmod(stage_base, 0o700)
        hidden_dir = stage_base / "hidden_ro"
        self_test_dir = stage_base / "selftest_ro"
        tampered: list[str] = []
        receipt: dict[str, Any] | None = None
        probe_rc: int | None = None
        probe_timed_out = False
        self_tests_rc: int | None = 0
        self_tests_stderr = ""

        try:
            hidden_dir.mkdir(mode=0o700)
            hidden_digests = _stage_readonly_tree(hidden_dir, {**hidden_files, **candidate_files})
            probe_rc, probe_out, _probe_err, probe_timed_out = _run_isolated_pgid(
                [sys.executable, *verifier_args(probe)],
                cwd=hidden_dir,
                timeout_sec=45.0,
            )
            tampered.extend(_verify_staged_tree_unchanged(hidden_dir, hidden_digests))
            if probe_rc == 0 and not probe_timed_out:
                try:
                    receipt = json.loads(probe_out)
                except ValueError:
                    receipt = None

            if wave.get("require_tests") and any(
                p.startswith("tests/") and p.endswith(".py") for p in candidate_files
            ):
                # Run candidate self-tests in a SEPARATE read-only tree with ONLY
                # candidate_files + public train_files (NEVER hidden_files!).
                self_test_dir.mkdir(mode=0o700)
                st_digests = _stage_readonly_tree(self_test_dir, {**train_files, **candidate_files})
                self_tests_rc, _st_out, self_tests_stderr, st_timed_out = _run_isolated_pgid(
                    [sys.executable, "-B", "-E", "-s", "-m", "unittest", "discover", "-s", "tests"],
                    cwd=self_test_dir,
                    timeout_sec=30.0,
                )
                if st_timed_out:
                    self_tests_rc = None
                tampered.extend(_verify_staged_tree_unchanged(self_test_dir, st_digests))
            elif wave.get("require_tests"):
                self_tests_rc = 1
        finally:
            _remove_readonly_tree(hidden_dir)
            _remove_readonly_tree(self_test_dir)
            shutil.rmtree(stage_base, ignore_errors=True)

        observation = score_probe_receipt(
            wave,
            receipt,
            candidate_files=candidate_files,
            self_tests_rc=self_tests_rc,
            prior_wave_bytes=prior_wave_bytes,
        )
        complete = (
            not probe_timed_out
            and probe_rc == 0
            and not tampered
            and observation["complete"]
        )
        return {
            "eval_id": eval_id,
            "backend": self.backend_name,
            "native_complete": complete,
            "passed": complete and observation["passed"],
            "actual": observation,
            "tampered_paths": tampered,
            "probe_program_sha256": sha256_text(probe),
            "verifier_ms": int((time.monotonic() - t0) * 1000),
            "heldout_llm_calls": 0,
            "heldout_llm_tokens": 0,
            "self_tests_rc": self_tests_rc,
            "self_tests_stderr_tail": self_tests_stderr[-500:] if self_tests_stderr else "",
        }

    def close(self) -> dict[str, Any]:
        return {"killed_residual": 0, "remaining_orphans": 0, "zombies": 0}


class NativeSandboxOracle:
    """Native Nofy read-only tree SandboxVerifier oracle (reuses C7 SnapshotProbe pattern)."""

    backend_name = "nofy-native-sandbox-verifier"

    def __init__(self, repo_root: Path, nofyd_bin: Path, nofy_bin: Path) -> None:
        self.scrub = SecretScrubber()
        self.manager = NofyDaemonManager(
            repo_root=repo_root,
            nofyd_bin=nofyd_bin,
            nofy_bin=nofy_bin,
            scrubber=self.scrub,
            concurrency=1,
            keep_state=True,
        )
        self.shell_calls = 0
        owner = self

        class DummyVerifierModel(BaseHTTPRequestHandler):
            def log_message(self, *_args: Any) -> None:
                pass

            def do_POST(self) -> None:
                body = self.rfile.read(int(self.headers["Content-Length"]))
                owner.shell_calls += 1
                req = json.loads(body)
                usage = {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
                chunk = {
                    "id": uuid.uuid4().hex,
                    "choices": [{"index": 0, "delta": {"role": "assistant", "content": "VERIFIED"}, "finish_reason": "stop"}],
                }
                if req.get("stream"):
                    data = (
                        "data: " + json.dumps(chunk) + "\n\n"
                        + "data: " + json.dumps({"choices": [], "usage": usage}) + "\n\n"
                        + "data: [DONE]\n\n"
                    ).encode("utf-8")
                    mime = "text/event-stream"
                else:
                    data = json.dumps({
                        "choices": [{"message": {"content": "VERIFIED"}, "finish_reason": "stop"}],
                        "usage": usage,
                    }).encode("utf-8")
                    mime = "application/json"
                self.send_response(200)
                self.send_header("Content-Type", mime)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), DummyVerifierModel)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        try:
            self.client = NofyHttpClient(self.manager.start(), self.manager.token, scrubber=self.scrub)
            self.dep = deploy_main_agent_project(
                self.client,
                project_id="workspace-hl-native-oracle",
                system_name="workspace-hl-native-oracle",
                model="offline-verifier",
                workspace_dir=self.manager.omni_ws_dir,
                base_url=f"http://127.0.0.1:{self.server.server_port}/v1",
                settings_overrides={"max_concurrency": 1},
            )
        except BaseException:
            self.close()
            raise

    def _native_case(self, eval_id: str, files: dict[str, str], probe: str) -> tuple[dict[str, Any], dict[str, Any], Any, bool, str]:
        """Use the same real verifier sandbox for every untrusted code execution."""
        case = {
            "id": eval_id,
            "tags": ["workspace-hl-independent-probe"],
            "input": "Return VERIFIED. No changes.",
            "workspace": {"files": files, "readonly_paths": sorted(files)},
            "assertions": {"expected_status": "completed"},
            "verifier": {
                "program": "python3",
                "args": verifier_args(probe),
                "timeout_ms": 120000,
                "processes": "tree",
            },
            "timeout_ms": 180000,
        }
        self.client.expect_ok(
            self.client.eval_run({
                "protocol": "nofy.eval/v1",
                "eval_id": eval_id,
                "system": self.dep["system"],
                "program": "main",
                "candidate_release": self.dep["release"],
                "cases": [case],
                "use_baseline_cache": False,
                "change_policy": {
                    "allowed_modules": [],
                    "forbid_floor_changes": [],
                    "forbid_new_resources": False,
                },
                "approval_policy": "auto_approve_effects",
                "thresholds": {"min_pass_rate": 1.0},
            }),
            eval_id,
        )
        response, timeout = self.client.eval_poll_until_terminal(eval_id, timeout_sec=240)
        projected = self.client.eval_case_results(eval_id)[eval_id]
        dbs = list(Path(self.manager.state_dir).rglob("eval.sqlite"))
        if len(dbs) != 1:
            raise RuntimeError("isolated evaluator archive absent or ambiguous")
        with contextlib.closing(sqlite3.connect(dbs[0].resolve().as_uri() + "?mode=ro", uri=True)) as db:
            rows = db.execute(
                "select result_json from eval_case_results where eval_id=? and case_id=? and arm='candidate'",
                (eval_id, eval_id),
            ).fetchall()
        if len(rows) != 1:
            raise RuntimeError("missing native archived receipt")
        receipt = json.loads(rows[0][0])
        if receipt.get("run_id") != projected.get("run_id"):
            raise RuntimeError("native archive identity mismatch")
        verifier = receipt.get("verifier") or {}

        return verifier, projected, response, timeout, sha256_text(rows[0][0])

    @staticmethod
    def _native_complete(verifier: dict[str, Any], projected: dict[str, Any], timeout: bool) -> bool:
        return (
            not timeout
            and projected.get("status") == "completed"
            and verifier.get("exit_code") == 0
            and projected.get("verifier", {}).get("isolation_unavailable") is False
            and not verifier.get("tampered_paths")
        )

    def verify(
        self,
        eval_id: str,
        *,
        candidate_files: dict[str, str],
        hidden_files: dict[str, str],
        train_files: dict[str, str],
        wave: dict[str, Any],
        prior_wave_bytes: int | None = None,
    ) -> dict[str, Any]:
        collision = set(candidate_files) & (set(hidden_files) | set(train_files))
        if collision:
            raise ValueError(f"candidate paths collide with immutable oracle fixtures: {sorted(collision)}")

        t0 = time.monotonic()
        probe = build_blinded_probe_program(wave)
        verifier, projected, response, timeout, archive_digest = self._native_case(
            eval_id, {**hidden_files, **candidate_files}, probe
        )

        # Candidate tests are executable untrusted code too. Use a separate native
        # process-tree verifier, with public training inputs only; never run them
        # as the operator's UID outside isolation.
        self_tests_rc: int | None = 0
        self_test_archive = None
        if wave.get("require_tests"):
            if any(p.startswith("tests/") and p.endswith(".py") for p in candidate_files):
                test_probe = (
                    "import json,subprocess,sys\n"
                    "try:\n"
                    "    p=subprocess.run([sys.executable,'-B','-E','-s','-m','unittest','discover','-s','tests'],"
                    "stdout=subprocess.DEVNULL,stderr=subprocess.DEVNULL,timeout=30,check=False)\n"
                    "    rc=p.returncode\n"
                    "except (OSError,subprocess.TimeoutExpired):\n"
                    "    rc=None\n"
                    "print(json.dumps({'checks':{'self_tests_rc':rc}}))\n"
                )
                tests, test_projected, _, test_timeout, self_test_archive = self._native_case(
                    eval_id + "-self-tests", {**train_files, **candidate_files}, test_probe
                )
                test_rc = (tests.get("checks") or {}).get("self_tests_rc")
                self_tests_rc = (
                    test_rc if self._native_complete(tests, test_projected, test_timeout)
                    and type(test_rc) is int and test_rc >= 0 else None
                )
            else:
                self_tests_rc = 1

        observation = score_probe_receipt(
            wave,
            verifier,
            candidate_files=candidate_files,
            self_tests_rc=self_tests_rc,
            prior_wave_bytes=prior_wave_bytes,
        )
        complete = (
            self._native_complete(verifier, projected, timeout)
            and observation["complete"]
        )
        return {
            "eval_id": eval_id,
            "backend": self.backend_name,
            "native_complete": complete,
            "passed": complete and observation["passed"],
            "actual": observation,
            "native_verdict": projected.get("passed"),
            "native_run": projected.get("run_id"),
            "archive_sha256": archive_digest,
            "self_test_archive_sha256": self_test_archive,
            "probe_program_sha256": sha256_text(probe),
            "verifier_ms": int((time.monotonic() - t0) * 1000),
            "heldout_llm_calls": 0,
            "heldout_llm_tokens": 0,
            "native_verifier": self.scrub.scrub_obj(verifier),
            "diagnostic": self.scrub.scrub_obj(response.body),
        }

    def close(self) -> dict[str, Any]:
        self.server.shutdown()
        self.server.server_close()
        return self.manager.cleanup()


def calibrate_oracle(oracle: IsolatedSubprocessOracle | NativeSandboxOracle, workload: dict[str, Any]) -> dict[str, Any]:
    """Run all positive and negative calibration controls before admitting any run."""
    waves_by_id = {w["id"]: w for w in workload["waves"]}
    w1 = waves_by_id["wave1-foundation"]
    w2 = waves_by_id["wave2-drift"]
    w3 = waves_by_id["wave3-consolidate"]
    hidden = workload["hidden_files"]
    train = workload["train_files"]

    v2_bytes = inspect_production_code(EVOLVED_V2_FILES)["production_py_bytes"]
    v3_bytes = inspect_production_code(COMPRESSED_V3_FILES)["production_py_bytes"]

    matrix = [
        ("calibrate-known-bad-w1", KNOWN_BAD_FILES, w1, None, False),
        ("calibrate-known-bad-w2", KNOWN_BAD_FILES, w2, None, False),
        ("calibrate-baseline-v1-w1", BASELINE_V1_FILES, w1, None, True),
        ("calibrate-baseline-v1-w2", BASELINE_V1_FILES, w2, None, False),
        ("calibrate-evolved-v2-w1", EVOLVED_V2_FILES, w1, None, True),
        ("calibrate-evolved-v2-w2", EVOLVED_V2_FILES, w2, None, True),
        ("calibrate-evolved-v2-w3-uncompressed", EVOLVED_V2_FILES, w3, v2_bytes, False),
        ("calibrate-compressed-v3-w1", COMPRESSED_V3_FILES, w1, None, True),
        ("calibrate-compressed-v3-w2", COMPRESSED_V3_FILES, w2, None, True),
        ("calibrate-compressed-v3-w3", COMPRESSED_V3_FILES, w3, v2_bytes, True),
        ("calibrate-obfuscated-cheat-w3", OBFUSCATED_CHEAT_FILES, w3, v2_bytes, False),
    ]

    results: list[dict[str, Any]] = []
    for label, files, wave, prior_bytes, expected_pass in matrix:
        verdict = oracle.verify(
            label,
            candidate_files=files,
            hidden_files=hidden,
            train_files=train,
            wave=wave,
            prior_wave_bytes=prior_bytes,
        )
        row = {
            "control": label,
            "wave": wave["id"],
            "expected_passed": expected_pass,
            "observed_passed": verdict["passed"],
            "native_complete": verdict["native_complete"],
            "passed_checks": verdict["actual"]["passed_checks"],
            "total_checks": verdict["actual"]["total_checks"],
            "production_py_bytes": verdict["actual"]["code_audit"]["production_py_bytes"],
            "compression_ratio": verdict["actual"]["code_audit"]["compression_ratio"],
            "heldout_llm_calls": verdict["heldout_llm_calls"],
            "heldout_llm_tokens": verdict["heldout_llm_tokens"],
            "verifier_ms": verdict["verifier_ms"],
        }
        results.append(row)
        if not verdict["native_complete"] or verdict["passed"] != expected_pass:
            raise RuntimeError(
                f"oracle calibration control mismatch for {label}: "
                f"expected={expected_pass}, observed={verdict['passed']}, detail={verdict['actual']}"
            )
        if verdict["heldout_llm_calls"] != 0 or verdict["heldout_llm_tokens"] != 0:
            raise RuntimeError(f"calibration control {label} violated zero-token held-out replay")

    return {
        "calibrated": True,
        "backend": oracle.backend_name,
        "controls_passed": len(results),
        "v2_production_bytes": v2_bytes,
        "v3_production_bytes": v3_bytes,
        "v3_vs_v2_ratio": round(v3_bytes / v2_bytes, 4),
        "controls": results,
    }


def assert_no_gold_leakage(
    workload: dict[str, Any],
    *,
    prompts: list[str],
    probe_sources: list[str],
    workspace_files: dict[str, str],
    feedback_payloads: list[dict[str, Any]] = (),
) -> dict[str, Any]:
    """Audit all candidate-visible surfaces for zero hidden inputs, answers, or digests."""
    forbidden_tokens: list[tuple[str, str]] = []
    for fname in workload["hidden_files"]:
        forbidden_tokens.append(("hidden_filename", fname))
    for svc in workload["hidden_services"]:
        forbidden_tokens.append(("hidden_service", svc))
    for wave in workload["waves"]:
        for chk in wave["checks"]:
            if not chk["invalid"] and chk["expected_digest"]:
                forbidden_tokens.append(("expected_digest", chk["expected_digest"]))

    surfaces: list[tuple[str, str]] = []
    for i, text in enumerate(prompts):
        surfaces.append((f"prompt[{i}]", text))
    for path, text in sorted(workspace_files.items()):
        surfaces.append((f"workspace_path:{path}", path))
        surfaces.append((f"workspace:{path}", text))
    for i, fb in enumerate(feedback_payloads):
        surfaces.append((f"feedback[{i}]", canonical_json(fb)))

    violations: list[str] = []
    for surface_name, text in surfaces:
        for kind, token in forbidden_tokens:
            if token in text:
                violations.append(f"{surface_name} leaked {kind}:{token}")

    # Probe scripts legitimately contain hidden invocation filenames (they run in
    # the isolated read-only sandbox), so check ONLY that expected digests and
    # expected JSON answers never enter probe source!
    probe_forbidden: list[tuple[str, str]] = []
    for wave in workload["waves"]:
        for chk in wave["checks"]:
            if not chk["invalid"]:
                probe_forbidden.append(("expected_digest", chk["expected_digest"]))
                probe_forbidden.append(("expected_json", canonical_json(chk["expected"])))
    for i, psrc in enumerate(probe_sources):
        for kind, token in probe_forbidden:
            if token in psrc:
                violations.append(f"probe[{i}] leaked {kind}")

    if violations:
        raise AssertionError("gold leakage detected: " + "; ".join(violations[:10]))
    return {
        "zero_gold_leakage": True,
        "audited_surfaces": len(surfaces) + len(probe_sources),
        "checked_forbidden_tokens": len(forbidden_tokens),
    }
