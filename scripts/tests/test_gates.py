"""Unit tests for shared Rust scanner, SQLite journal gate, and contract catalog gate."""
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import unittest

SCRIPTS_DIR = Path(__file__).resolve().parents[1]
REPO_ROOT = SCRIPTS_DIR.parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import _rust_scan


def _load(name: str, filename: str):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS_DIR / filename)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


sqlite_gate = _load("verify_sqlite_journal", "verify-sqlite-journal.py")
doc_claims = _load("verify_doc_claims", "verify-doc-claims.py")
lint_ratchets = _load("verify_lint_ratchets", "verify-lint-ratchets.py")


class RustScanTests(unittest.TestCase):
    def test_mask_rust_comments_literals_and_lifetimes(self):
        src = "\n".join(
            [
                "fn demo<'a>(x: &'a str) -> &'a str { // Connection::open(x)",
                '    let s = "/* not a comment */ Connection::open()";',
                '    let r = br#"raw // comment "inner" /* block */"#;',
                "    /* outer /* nested */ comment",
                "       Connection::open() */",
                "    let c = '\\x7f';",
                "    let b = b'q';",
                "    x",
                "}",
            ]
        )
        code, structure = _rust_scan.mask_rust(src)
        self.assertEqual(len(code), len(src))
        self.assertEqual(len(structure), len(src))
        self.assertEqual(code.count("\n"), src.count("\n"))
        self.assertEqual(structure.count("\n"), src.count("\n"))

        # Comments removed in both views; strings preserved in `code` and blanked in `structure`.
        self.assertNotIn("Connection::open(x)", code)
        self.assertNotIn("Connection::open()", structure)
        self.assertIn("/* not a comment */", code)
        self.assertNotIn("/* not a comment */", structure)
        self.assertIn("raw // comment", code)
        self.assertNotIn("raw // comment", structure)
        # Lifetimes preserved in both views.
        self.assertIn("<'a>(x: &'a str) -> &'a str", structure)
        # Char / byte-char literals blanked in structure.
        self.assertNotIn("\\x7f", structure)
        self.assertNotIn("b'q'", structure)

    def test_strip_test_modules_and_cfg_test_items(self):
        src = "\n".join(
            [
                "pub fn prod() {}",
                "#[cfg(test)]",
                "mod tests {",
                "    fn inner() { let x = 1; }",
                "}",
                "#[cfg(all(unix, test))]",
                "pub(crate) mod unix_tests {",
                "    fn u() {}",
                "}",
                "#[cfg(test)]",
                "fn standalone_helper() { let y = 2; }",
                "#[cfg(unix)]",
                "mod kept_unix {",
                "    fn keep() {}",
                "}",
            ]
        )
        code, structure = _rust_scan.mask_rust(src)
        mod_stripped, _ = _rust_scan.strip_test_modules(code, structure)
        self.assertIn("pub fn prod()", mod_stripped)
        self.assertNotIn("fn inner()", mod_stripped)
        self.assertNotIn("fn u()", mod_stripped)
        self.assertIn("fn standalone_helper()", mod_stripped)
        self.assertIn("fn keep()", mod_stripped)

        item_stripped = _rust_scan.strip_cfg_test_items(structure)
        self.assertIn("pub fn prod()", item_stripped)
        self.assertNotIn("fn inner()", item_stripped)
        self.assertNotIn("fn u()", item_stripped)
        self.assertNotIn("fn standalone_helper()", item_stripped)
        self.assertIn("fn keep()", item_stripped)


class SqliteJournalGateTests(unittest.TestCase):
    def test_zero_tolerance_scan_and_exclusions(self):
        self.assertFalse(hasattr(sqlite_gate, "ALLOWLIST"))
        self.assertFalse(hasattr(sqlite_gate, "EXACT_PATH_WRAPPERS"))

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # Production code violating both rules.
            bad = root / "crates/nofy-sample/src/lib.rs"
            bad.parent.mkdir(parents=True)
            bad.write_text(
                "\n".join(
                    [
                        "pub fn ok() {",
                        '    let _doc = "Connection::open(p)";',
                        "    // JournalMode::Wal.open(p)",
                        "}",
                        "pub fn bad1() { let _ = rusqlite::Connection::open(\"a\"); }",
                        "pub fn bad2() { let _ = JournalMode::Wal.apply(&c); }",
                        "#[cfg(test)]",
                        "mod tests {",
                        "    fn t() { let _ = Connection::open_in_memory(); }",
                        "}",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            # Sanctioned crate and test files must be skipped.
            sanctioned = root / "crates/nofy-sqlite-journal/src/lib.rs"
            sanctioned.parent.mkdir(parents=True)
            sanctioned.write_text("pub fn open() { Connection::open_with_flags(); }\n", encoding="utf-8")

            test_file = root / "crates/nofy-sample/src/foo_tests.rs"
            test_file.write_text("fn t() { Connection::open_in_memory(); }\n", encoding="utf-8")

            hits = sqlite_gate.scan(root)
            self.assertEqual(list(hits["raw_open"].keys()), ["crates/nofy-sample/src/lib.rs"])
            self.assertEqual([ln for ln, _ in hits["raw_open"]["crates/nofy-sample/src/lib.rs"]], [5])
            self.assertEqual(list(hits["hardcoded_wal"].keys()), ["crates/nofy-sample/src/lib.rs"])
            self.assertEqual([ln for ln, _ in hits["hardcoded_wal"]["crates/nofy-sample/src/lib.rs"]], [6])


class DocClaimsGateTests(unittest.TestCase):
    def test_shipped_contract_catalog_passes(self):
        problems, summary = doc_claims.verify_all(REPO_ROOT)
        self.assertEqual(problems, [], problems)
        self.assertEqual(summary["operations"], 104)
        self.assertEqual(summary["mcp_tools"], 102)
        self.assertEqual(summary["error_codes"], 21)

    def test_detects_contract_defects_and_retired_mirrors_without_doc_prose_locking(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            contracts = root / "crates/nofy-agent-client/contracts"
            contracts.mkdir(parents=True)
            (contracts / "contracts.schema.json").write_text("{}\n", encoding="utf-8")
            valid_catalog = {
                "contract_revision": "0.7",
                "operations": [
                    {"operation": "alpha.run", "mcp_tool": "nofy_alpha_run"},
                    {"operation": "secret.put", "mcp_tool": None},
                ],
                "error_codes": [
                    {
                        "code": "invalid",
                        "origin": "kernel",
                        "http_status": [400],
                        "exit_code": 2,
                        "retryable": False,
                        "meaning": "Bad request.",
                    },
                    {
                        "code": "local_input",
                        "origin": "adapter",
                        "http_status": [],
                        "exit_code": 2,
                        "retryable": False,
                        "meaning": "Bad CLI args.",
                    },
                ],
            }
            cat_path = contracts / "operations.json"
            cat_path.write_text(json.dumps(valid_catalog), encoding="utf-8")

            # No README or docs prose needed at all.
            problems, summary = doc_claims.verify_all(root)
            self.assertEqual(problems, [], problems)
            self.assertEqual(summary["operations"], 2)
            self.assertEqual(summary["mcp_tools"], 1)

            # Retired mirror copies under docs/manual/ are forbidden.
            mirror = root / "docs/manual/operations.json"
            mirror.parent.mkdir(parents=True)
            mirror.write_text("{}\n", encoding="utf-8")
            problems, _ = doc_claims.verify_all(root)
            self.assertTrue(any("docs/manual/operations.json" in p for p in problems), problems)
            mirror.unlink()

            # Duplicate operation, duplicate MCP tool, invalid error_codes.
            broken = {
                "contract_revision": "0.7",
                "operations": [
                    {"operation": "dup.op", "mcp_tool": "dup_mcp"},
                    {"operation": "dup.op", "mcp_tool": "dup_mcp"},
                ],
                "error_codes": [
                    {
                        "code": "bad_adapter",
                        "origin": "adapter",
                        "http_status": [500],
                        "exit_code": 2,
                        "retryable": False,
                        "meaning": "",
                    },
                    {
                        "code": "bad_adapter",
                        "origin": "unknown",
                        "http_status": [],
                        "exit_code": "2",
                        "retryable": "no",
                        "meaning": "x",
                    },
                ],
            }
            cat_path.write_text(json.dumps(broken), encoding="utf-8")
            problems, _ = doc_claims.verify_all(root)
            self.assertTrue(any("duplicate operation `dup.op`" in p for p in problems), problems)
            self.assertTrue(any("duplicate mcp_tool `dup_mcp`" in p for p in problems), problems)
            self.assertTrue(any("must not have an HTTP status" in p for p in problems), problems)
            self.assertTrue(any("has no meaning" in p for p in problems), problems)
            self.assertTrue(any("listed twice" in p for p in problems), problems)
            self.assertTrue(any("invalid origin" in p for p in problems), problems)


class LintRatchetsGateTests(unittest.TestCase):
    def test_classes_include_indexing_slicing_and_zero_baseline(self):
        self.assertIn("indexing_slicing", lint_ratchets.CLASSES)
        self.assertIn(
            "clippy::indexing_slicing",
            lint_ratchets.CLASSES["indexing_slicing"]["lints"],
        )
        baseline = json.loads(lint_ratchets.BASELINE.read_text(encoding="utf-8"))
        self.assertEqual(baseline.get("panic"), {})
        self.assertEqual(baseline.get("unsafe"), {})
        self.assertEqual(baseline.get("indexing_slicing"), {})

    def test_static_scan_forbids_poison_into_inner_and_allow_bypasses(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            prod = root / "crates/nofy-sample/src/lib.rs"
            prod.parent.mkdir(parents=True)
            prod.write_text(
                "\n".join(
                    [
                        "pub fn ok(decoder: Dec, m: std::sync::Mutex<()>) {",
                        "    let _ = decoder.into_inner();",
                        '    let _doc = "unwrap_or_else(|e| e.into_inner()) #[allow(clippy::unwrap_used)]";',
                        "    // #[allow(clippy::indexing_slicing)]",
                        "    let _ = m.lock();",
                        "}",
                        "pub fn into_inner(self) -> String { String::new() }",
                        "pub fn bad_lock1(m: std::sync::Mutex<u32>) {",
                        "    let _g = m.lock().unwrap_or_else(|e| e.into_inner());",
                        "}",
                        "pub fn bad_lock2(m: std::sync::Mutex<u32>) {",
                        "    let _g = m.lock().unwrap_or_else(std::sync::PoisonError::into_inner);",
                        "}",
                        "pub fn bad_lock3(m: std::sync::Mutex<u32>) {",
                        "    let _g = match m.lock() { Ok(g) => g, Err(p) => p.into_inner() };",
                        "}",
                        "#[allow(clippy::unwrap_used)]",
                        "pub fn bad_allow1() {}",
                        "#[cfg_attr(all(), allow(clippy::indexing_slicing))]",
                        "pub fn bad_allow2() {}",
                        "#[allow(",
                        "    dead_code,",
                        "    clippy::expect_used",
                        ")]",
                        "pub fn bad_allow3() {}",
                        "#[expect(clippy::panic)]",
                        "pub fn bad_expect() {}",
                        "#[cfg(test)]",
                        "mod tests {",
                        "    #[allow(clippy::unwrap_used)]",
                        "    fn t(m: std::sync::Mutex<u32>) {",
                        "        let _g = m.lock().unwrap_or_else(|e| e.into_inner());",
                        "    }",
                        "}",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            test_file = root / "crates/nofy-sample/src/extra_tests.rs"
            test_file.write_text(
                "#[allow(clippy::unwrap_used)]\nfn t(m: std::sync::Mutex<u32>) { let _ = m.lock().unwrap_or_else(|e| e.into_inner()); }\n",
                encoding="utf-8",
            )

            counts, where = lint_ratchets.scan_static(root)
            self.assertEqual(counts["into_inner"], {"nofy-sample": 3}, where["into_inner"])
            self.assertEqual(counts["allow_bypass"], {"nofy-sample": 4}, where["allow_bypass"])

    def test_repo_production_has_zero_into_inner_and_allow_bypasses(self):
        counts, where = lint_ratchets.scan_static(REPO_ROOT)
        self.assertEqual(counts["into_inner"], {}, where["into_inner"])
        self.assertEqual(counts["allow_bypass"], {}, where["allow_bypass"])


if __name__ == "__main__":
    unittest.main()
