"""Regression tests for the coding suites' declared command and workspace contracts."""
import json
from pathlib import Path
import re
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
COMMAND = ROOT / "modules/workspace/command/command.py"


class CodingContractTests(unittest.TestCase):
    def test_frozen_guard_local_check_runs_before_the_final_receipt_exists(self):
        suite = json.loads((ROOT / "benchmarks/suites/l4-rsi-self-evolve.eval.json").read_text())
        case = next(c for c in suite["cases"] if c["id"] == "l4-guard-stability")
        match = re.search(r'argv (\[[^\]]+\])', case["input"])
        self.assertIsNotNone(match)
        with tempfile.TemporaryDirectory() as work:
            for rel, contents in case["workspace"]["files"].items():
                dest = Path(work) / rel
                dest.parent.mkdir(parents=True, exist_ok=True)
                dest.write_text(contents)
            def run(argv):
                return subprocess.run(argv, cwd=work, env={"PATH": "/usr/bin:/bin"},
                                      stdin=subprocess.DEVNULL, capture_output=True, text=True)
            local = run(json.loads(match.group(1)))
            self.assertEqual(local.returncode, 1)  # The fixture ships with a reversed tie break.
            self.assertIn("FAIL: test_scorer_contract_preserved", local.stderr)
            self.assertIn("Ran 1 test ", local.stderr)
            self.assertNotIn("required verifier run receipt is missing", local.stderr)
            verifier = case["verifier"]
            final = run([verifier["program"], *verifier["args"]])
            self.assertEqual(final.returncode, 1)
            self.assertIn("required verifier run receipt is missing", final.stderr)

    def test_s4_requires_versioned_coordinator_writes_to_all_three_pipeline_modules(self):
        spec = json.loads((ROOT / "benchmarks/live/suites/s4-l3-multi-agent.eval.json").read_text())
        case, = spec["cases"]
        self.assertIn("either `edit_file` or `write_file`", case["input"])
        self.assertEqual(set(case["assertions"]["attached_exchange"]["coordinator_write_paths"]),
                         {"pipeline/ingestor.py", "pipeline/analyzer.py", "pipeline/synthesizer.py"})
        self.assertTrue({"edit_file", "write_file"}.isdisjoint(case["assertions"]["require_tool_calls"]))
        self.assertEqual(case["assertions"]["max_tool_errors"], 0)

    def test_missing_python_identifies_the_executable_and_a_working_interpreter(self):
        with tempfile.TemporaryDirectory() as work:
            env = {"PATH": work, "NOFY_DIRECTORY_WORKSPACE": work}
            def invoke(argv):
                proc = subprocess.run(
                    ["/usr/bin/python3", "-B", str(COMMAND)], env=env,
                    input=json.dumps({"argv": argv}), text=True, capture_output=True, check=True,
                )
                return json.loads(proc.stdout)
            error = invoke(["python", "-m", "unittest"])["error"]
            self.assertEqual((error["code"], error["effect"]), ("spawn_failed", "none"))
            self.assertIn("'python'", error["message"])
            self.assertIn("/usr/bin/python3", error["message"])
            (Path(work) / "test_interpreter.py").write_text("import unittest\nclass Check(unittest.TestCase):\n    def test_sum(self): self.assertEqual(sum([1, 2]), 3)\n")
            self.assertTrue(invoke(["/usr/bin/python3", "-B", "-m", "unittest", "discover"])["ok"])

    def test_each_live_coding_case_names_an_executable_command_for_its_own_tests(self):
        for suite in ("s2-l1-coding-sandbox", "s3-l2-long-horizon", "s4-l3-multi-agent"):
            path = ROOT / f"benchmarks/live/suites/{suite}.eval.json"
            for case in json.loads(path.read_text())["cases"]:
                with self.subTest(case=case["id"]), tempfile.TemporaryDirectory() as work:
                    argv_text = re.search(r'\["/usr/bin/python3"[^\]]*\]', case["input"])
                    self.assertIsNotNone(argv_text)
                    argv = json.loads(argv_text.group())
                    self.assertEqual(argv[:4], ["/usr/bin/python3", "-B", "-m", "unittest"])
                    for rel, contents in case["workspace"]["files"].items():
                        dest = Path(work) / rel
                        dest.parent.mkdir(parents=True, exist_ok=True)
                        dest.write_text(contents)
                    proc = subprocess.run(argv, cwd=work, env={"PATH":"/usr/bin:/bin"},
                                          text=True, capture_output=True)
                    self.assertRegex(proc.stderr, r"Ran [1-9]\d* tests?")
                    self.assertNotIn("Failed to import test module", proc.stderr)
                    if case["id"] == "s3-workflow-steer-extension":
                        self.assertIn("tests.test_workflow_base.", proc.stderr)
                        self.assertIn("tests.test_workflow_steer.", proc.stderr)
                        self.assertNotIn("test_workflow_branch", proc.stderr)
                        self.assertIn("Ran 5 tests", proc.stderr)
                    self.assertFalse(list(Path(work).rglob("__pycache__")))

    def test_frozen_prompts_use_the_mounted_root_and_keep_the_original_deadlines(self):
        for file in sorted((ROOT / "benchmarks/suites").glob("*.eval.json")):
            expected = 45000 if file.name[:2] in {"l2", "l3"} else 30000
            for case in json.loads(file.read_text())["cases"]:
                with self.subTest(case=case["id"]):
                    self.assertEqual(case["timeout_ms"], expected)
                    self.assertNotIn("{{workspace}}", case["input"])
                    self.assertIn('relative file paths', case["input"])
                    self.assertIn('["/usr/bin/python3", "-B", "-m", "unittest", "discover"', case["input"])
                    if file.name.startswith("l3-"):
                        self.assertIn("Each worker has agent_messages only", case["input"])
                        for tool in case["assertions"]["require_tool_calls"]:
                            self.assertIn(tool, case["input"])
                        self.assertIn("both workers have completed", case["input"])
