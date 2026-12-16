"""Negative controls for the two release scripts' executable assertions."""
import os
from pathlib import Path
import subprocess
import unittest


class ReleaseAssertions(unittest.TestCase):
    def run_check(self, script, **environment):
        library = Path(__file__).resolve().parents[1] / "release-assertions.sh"
        return subprocess.run(["bash", "-c", 'source "$1"\n' + script, "release-check", str(library)],
                              env={**os.environ, **environment}, text=True, capture_output=True).returncode

    def test_filtered_binary_must_execute_each_required_test(self):
        command = 'cargo() { printf "%s\\n" "$RESULT"; return "$CODE"; }\nrun_http_tests wanted wanted'
        for output, code, expected in [("running 0 tests", 0, 1), ("test unwanted ... ok", 0, 1),
                                       ("test wanted ... ignored", 0, 1), ("test wanted ... ok", 1, 1),
                                       ("test wanted ... ok", 0, 0)]:
            with self.subTest(output=output, code=code):
                self.assertEqual(self.run_check(command, RESULT=output, CODE=str(code)), expected)

    def test_smoke_requires_cli_success_and_exact_structured_identity(self):
        cli = ('cli=emit; url=local; work=.\n'
               'emit() { printf "%s\\n" "$RESULT"; return "$CODE"; }\n'
               'step session run describe && expect_field session_id sess-1')
        for output, code, expected in [
            ('{"protocol":"nofy.kernel","status":"ok","data":{"session_id":"sess-1"}}', 0, 0),
            ('{"protocol":"nofy.kernel","status":"ok","data":{"session_id":"sess-1"}}', 2, 1),
            ('{"protocol":"nofy.kernel","status":"ok","data":{"session_id":"sess-10"}}', 0, 1),
            ('{"protocol":"nofy.kernel","status":"ok","data":{"other":"sess-1"}}', 0, 1),
            ('{"protocol":"nofy.kernel","status":"error","data":{"session_id":"sess-1","status":"ok"}}', 0, 1),
        ]:
            with self.subTest(output=output, code=code):
                self.assertEqual(self.run_check(cli, RESULT=output, CODE=str(code)), expected)
