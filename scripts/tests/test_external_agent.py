"""Unit and end-to-end deterministic CI regression tests for the Zero-Omni external agent example."""
from __future__ import annotations

import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

REPO_ROOT = Path(__file__).resolve().parents[2]
EXTERNAL_DIR = REPO_ROOT / "examples" / "external-agent"
TOOLS_DIR = EXTERNAL_DIR / "tools"
MANIFEST_PATH = TOOLS_DIR / "manifest.json"
AUDITOR_PATH = TOOLS_DIR / "auditor.py"
EVAL_SUITE_PATH = EXTERNAL_DIR / "eval_suite.eval.json"
DRIVER_PATH = EXTERNAL_DIR / "driver.py"
VERIFY_CONTRACT_PATH = REPO_ROOT / "scripts" / "verify-contract.py"


def _load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


AUDITOR = _load_module("external_agent_auditor", AUDITOR_PATH)
DRIVER = _load_module("external_agent_driver", DRIVER_PATH)
VERIFY_CONTRACT = _load_module("verify_contract_gate5", VERIFY_CONTRACT_PATH)


class ExternalAgentToolContractTests(unittest.TestCase):
    """Validate Gate 5 tool schema rules, FD confinement, symlink blocking, and CAS semantics."""

    def test_manifest_passes_gate5_no_required_nullable(self) -> None:
        manifest = json.loads(MANIFEST_PATH.read_text(encoding="utf-8"))
        tools = manifest.get("tools") or {}
        self.assertEqual(set(tools.keys()), {"inspect_config", "write_audit_stamp"})
        problems: list[str] = []
        for schema_path, tool_name, schema in VERIFY_CONTRACT._iter_input_schemas(manifest):
            VERIFY_CONTRACT._scan_schema_for_required_nullable(
                schema, schema, f"manifest:{schema_path} ({tool_name})", "", problems
            )
        self.assertEqual(problems, [], f"Gate 5 violations: {problems}")

    def test_eval_suite_is_valid_nofy_eval_v1_with_readonly_config(self) -> None:
        suite = json.loads(EVAL_SUITE_PATH.read_text(encoding="utf-8"))
        self.assertEqual(suite.get("protocol"), "nofy.eval/v1")
        cases = suite.get("cases") or []
        self.assertGreaterEqual(len(cases), 2)
        for case in cases:
            ws = case.get("workspace") or {}
            self.assertIn("config", ws.get("readonly_paths") or [])
            self.assertIn("config/service.json", ws.get("files") or {})
            self.assertIsInstance(case.get("verifier"), dict)

    def test_auditor_rejects_escape_paths_and_symlinks(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ext-auditor-test-") as raw_tmp:
            tmp = Path(raw_tmp).resolve()
            ws = tmp / "ws"
            cfg_dir = ws / "config"
            cfg_dir.mkdir(parents=True)
            outside = tmp / "escape.json"
            outside.write_text('{"secret":"DO_NOT_READ"}\n', encoding="utf-8")

            # Symlink file pointing outside workspace.
            link_file = cfg_dir / "link.json"
            link_file.symlink_to(outside)

            # Symlink directory pointing outside workspace.
            link_dir = ws / "linked_dir"
            link_dir.symlink_to(tmp)

            for bad_path in (
                "/etc/passwd",
                "../escape.json",
                "config/../../escape.json",
                "./config/service.json",
                "config\\service.json",
                "C:config/service.json",
                "",
            ):
                resp = AUDITOR.handle("inspect_config", {"path": bad_path}, str(ws))
                self.assertFalse(resp["ok"], f"expected path_denied for {bad_path!r}")
                self.assertEqual(resp["error"]["code"], "path_denied")

            for sym_path in ("config/link.json", "linked_dir/escape.json"):
                resp = AUDITOR.handle("inspect_config", {"path": sym_path}, str(ws))
                self.assertFalse(resp["ok"], f"expected symlink_denied for {sym_path!r}")
                self.assertEqual(resp["error"]["code"], "symlink_denied")

    def test_auditor_cas_and_audit_log_exact_once(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ext-auditor-cas-") as raw_tmp:
            ws = Path(raw_tmp).resolve()
            cfg_dir = ws / "config"
            cfg_dir.mkdir(parents=True)
            cfg_bytes = json.dumps(
                {
                    "service": "billing",
                    "environment": "production",
                    "tls_enabled": False,
                    "auth_required": True,
                    "debug_mode": False,
                    "secret_rotation_days": 60,
                }
            ).encode("utf-8")
            (cfg_dir / "service.json").write_bytes(cfg_bytes)
            expected_sha = hashlib.sha256(cfg_bytes).hexdigest()

            insp = AUDITOR.handle("inspect_config", {"path": "config/service.json"}, str(ws))
            self.assertTrue(insp["ok"])
            self.assertEqual(insp["result"]["sha256"], expected_sha)
            self.assertEqual(insp["result"]["status"], "non_compliant")
            self.assertEqual(insp["result"]["violations"], ["TLS_DISABLED"])

            # Wrong config CAS SHA-256 must fail cleanly with zero side effects.
            bad_cas = AUDITOR.handle(
                "write_audit_stamp",
                {
                    "config_path": "config/service.json",
                    "config_sha256": "0" * 64,
                    "status": "non_compliant",
                    "violations": ["TLS_DISABLED"],
                    "summary": "bad cas",
                },
                str(ws),
            )
            self.assertFalse(bad_cas["ok"])
            self.assertEqual(bad_cas["error"]["code"], "config_cas_mismatch")
            self.assertFalse((ws / "audit_stamp.json").exists())
            self.assertFalse((ws / "audit.log").exists())

            # Valid create-only write succeeds and logs exactly 1 line.
            first = AUDITOR.handle(
                "write_audit_stamp",
                {
                    "config_path": "config/service.json",
                    "config_sha256": expected_sha,
                    "status": "non_compliant",
                    "violations": ["TLS_DISABLED"],
                    "summary": "TLS disabled on billing service.",
                },
                str(ws),
            )
            self.assertTrue(first["ok"])
            self.assertEqual(first["result"]["log_entries"], 1)
            stamp_sha = first["result"]["stamp_sha256"]

            # Second create-only write without expected_stamp_sha256 must return conflict.
            dup = AUDITOR.handle(
                "write_audit_stamp",
                {
                    "config_path": "config/service.json",
                    "config_sha256": expected_sha,
                    "status": "non_compliant",
                    "violations": ["TLS_DISABLED"],
                    "summary": "duplicate without CAS",
                },
                str(ws),
            )
            self.assertFalse(dup["ok"])
            self.assertEqual(dup["error"]["code"], "conflict")

            # CAS replacement with matching expected_stamp_sha256 succeeds and appends line #2.
            replaced = AUDITOR.handle(
                "write_audit_stamp",
                {
                    "config_path": "config/service.json",
                    "config_sha256": expected_sha,
                    "status": "non_compliant",
                    "violations": ["TLS_DISABLED"],
                    "summary": "Updated summary after CAS match.",
                    "expected_stamp_sha256": stamp_sha,
                },
                str(ws),
            )
            self.assertTrue(replaced["ok"])
            self.assertEqual(replaced["result"]["log_entries"], 2)

    def test_secret_scrubber_redacts_tokens_and_keys(self) -> None:
        scrubber = DRIVER.SecretScrubber()
        scrubber.register("my-super-secret-token-123456")
        scrubbed = scrubber.scrub_text(
            "Authorization: Bearer my-super-secret-token-123456 api_key=sk-abcdef1234567890"
        )
        self.assertNotIn("my-super-secret-token-123456", scrubbed)
        self.assertNotIn("sk-abcdef1234567890", scrubbed)
        self.assertIn("[REDACTED]", scrubbed)


class ExternalAgentDeterministicE2ETest(unittest.TestCase):
    """Run the full 6-capability Zero-Omni driver in offline deterministic mode."""

    def test_deterministic_zero_omni_six_capabilities(self) -> None:
        # Respect the same Cargo target directory as the preceding native
        # build, including shared target directories for isolated worktrees.
        target = Path(os.environ.get("CARGO_TARGET_DIR", REPO_ROOT / "target"))
        if not target.is_absolute():
            target = REPO_ROOT / target
        suffix = ".exe" if sys.platform == "win32" else ""
        proc = subprocess.run(
            [sys.executable, str(DRIVER_PATH), "--mode", "deterministic",
             "--nofyd-bin", str(target / "debug" / ("nofyd" + suffix)),
             "--nofy-bin", str(target / "debug" / ("nofy" + suffix))],
            cwd=str(REPO_ROOT),
            capture_output=True,
            text=True,
            timeout=180,
            check=False,
        )
        self.assertEqual(
            proc.returncode,
            0,
            f"driver.py --mode deterministic failed (rc={proc.returncode}):\nSTDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}",
        )
        report = json.loads(proc.stdout)
        self.assertTrue(report.get("ok"), f"report not ok: {report}")
        self.assertEqual(report.get("mode"), "deterministic")
        self.assertEqual(report.get("passed_checks"), 6)
        self.assertEqual(report.get("total_checks"), 6)
        self.assertEqual((report.get("teardown") or {}).get("remaining_orphans"), 0)
        self.assertEqual((report.get("teardown") or {}).get("zombies"), 0)
        by_id = {c["id"]: c for c in report.get("checks") or []}
        self.assertEqual(set(by_id.keys()), {1, 2, 3, 4, 5, 6})
        for cid in range(1, 7):
            self.assertTrue(by_id[cid]["passed"], f"check {cid} failed: {by_id[cid]}")


if __name__ == "__main__":
    unittest.main()
