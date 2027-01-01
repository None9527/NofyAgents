"""Unit tests for shared Rust scanner, SQLite journal gate, contract gate, and boundary gates."""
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
contract_gate = _load("verify_contract", "verify-contract.py")
lint_ratchets = _load("verify_lint_ratchets", "verify-lint-ratchets.py")
framework_boundaries = _load("verify_framework_boundaries", "verify-framework-boundaries.py")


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


class ContractGateTests(unittest.TestCase):
    def test_extracts_axum_routes_and_ignores_comments_and_tests(self):
        src = "\n".join(
            [
                "pub fn router() -> Router {",
                "    Router::new()",
                '        .route("/api/v1/projects", get(list).post(create))',
                '        .route("/api/v1/projects/{id}", get(inspect).delete(remove))',
                '        // .route("/api/v1/drafts/{name}", put(old))',
                "}",
                "#[cfg(test)]",
                "mod tests {",
                '    fn mock() { Router::new().route("/api/v1/test-only", post(x)); }',
                "}",
            ]
        )
        routes = contract_gate.extract_axum_routes_from_rust(src)
        self.assertEqual(
            routes,
            [
                ("GET", "/api/v1/projects"),
                ("POST", "/api/v1/projects"),
                ("DELETE", "/api/v1/projects/{id}"),
                ("GET", "/api/v1/projects/{id}"),
            ],
        )

    def test_synthetic_contract_gates_detect_orphan_routes_errors_mcp_budget_and_regressions(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            proto_src = root / "crates/nofy-protocol/src"
            proto_src.mkdir(parents=True)
            (proto_src / "operations.rs").write_text(
                "\n".join(
                    [
                        "pub const SSE_STREAMS: &[SseStreamSpec] = &[",
                        '    SseStreamSpec { name: "run.stream", http_method: "GET", http_route: "/api/v1/runs/{id}/stream" },',
                        "];",
                        "pub const OPERATIONS: &[OperationSpec] = &[",
                        '    OperationSpec { operation: "describe", mcp_tool: Some("nofy_describe"), http_method: "GET", http_route: "/api/v1/protocol" },',
                        '    OperationSpec { operation: "credential.put", mcp_tool: None, http_method: "PUT", http_route: "/api/v1/credentials/{reference}" },',
                        "];",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            (proto_src / "errors.rs").write_text(
                "\n".join(
                    [
                        "pub enum ErrorCode { Invalid, LocalInput }",
                        'const A: ErrorCodeSpec = ErrorCodeSpec { code: "invalid", origin: ErrorOrigin::Kernel, http_status: &[422], exit_code: 2, retryable: false, meaning: "Bad." };',
                        'const B: ErrorCodeSpec = ErrorCodeSpec { code: "local_input", origin: ErrorOrigin::Adapter, http_status: &[], exit_code: 2, retryable: false, meaning: "Local." };',
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            host_src = root / "crates/nofy-agent-host/src"
            host_src.mkdir(parents=True)
            (host_src / "api.rs").write_text(
                "\n".join(
                    [
                        "pub fn router() {",
                        '    Router::new()',
                        '        .route("/api/v1/protocol", get(describe))',
                        '        .route("/api/v1/credentials/{reference}", put(put_cred))',
                        '        .route("/api/v1/runs/{id}/stream", get(stream))',
                        '        .route("/healthz", get(health));',
                        "}",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )

            problems, summary = contract_gate.verify_all(root, use_cli=False)
            self.assertEqual(problems, [], problems)
            self.assertEqual(summary["protocol"], "nofy.kernel")
            self.assertEqual(summary["contract_revision"], "1.0")
            self.assertEqual(summary["operations"], 2)
            self.assertEqual(summary["mcp_tools"], 1)
            self.assertEqual(summary["error_codes"], 2)

            # Orphan route fails Gate 1.
            (host_src / "orphan.rs").write_text(
                'pub fn r() { Router::new().route("/api/v1/orphan", post(x)); }\n',
                encoding="utf-8",
            )
            problems, _ = contract_gate.verify_all(root, use_cli=False)
            self.assertTrue(any("orphan Axum route POST /api/v1/orphan" in p for p in problems), problems)
            (host_src / "orphan.rs").unlink()

            # Retired mirror JSON and retired verify-doc-claims.py fail Gate 4.
            mirror = root / "docs/manual/http-api-index.json"
            mirror.parent.mkdir(parents=True)
            mirror.write_text("{}\n", encoding="utf-8")
            retired_gate = root / "scripts/verify-doc-claims.py"
            retired_gate.parent.mkdir(parents=True)
            retired_gate.write_text("# retired\n", encoding="utf-8")
            problems, _ = contract_gate.verify_all(root, use_cli=False)
            self.assertTrue(any("docs/manual/http-api-index.json" in p for p in problems), problems)
            self.assertTrue(any("scripts/verify-doc-claims.py" in p for p in problems), problems)
            mirror.unlink()
            retired_gate.unlink()

            # Any `pub *_json:` field in protocol DTOs fails Gate 4 even without CLI export.
            (proto_src / "dto.rs").write_text(
                "pub struct BadInput { pub payload_json: String }\n",
                encoding="utf-8",
            )
            problems, _ = contract_gate.verify_all(root, use_cli=False)
            self.assertTrue(any("payload_json" in p for p in problems), problems)
            (proto_src / "dto.rs").unlink()

            # Exported input_schema containing a `*_json` property fails Gate 4 recursively.
            schema_problems: list[str] = []
            contract_gate.verify_single_track(
                root,
                {
                    "operations": [
                        {
                            "operation": "project.patch",
                            "mcp_tool": "nofy_project_patch",
                            "input_schema": {
                                "type": "object",
                                "properties": {
                                    "nested": {
                                        "type": "object",
                                        "properties": {
                                            "custom_json": {"type": "string"}
                                        },
                                    }
                                },
                            },
                        }
                    ]
                },
                schema_problems,
            )
            self.assertTrue(any("nested.custom_json" in p for p in schema_problems), schema_problems)

            # EventEncoding::Exact, *_json carrier, legacy op prefix, and forbidden v2 literals fail Gate 4.
            client_src = root / "crates/nofy-agent-client/src"
            client_src.mkdir(parents=True)
            (client_src / "bad.rs").write_text(
                'pub fn x() { let _ = EventEncoding::Exact; let _ = "config_json"; let _ = "agent.create"; let _ = "nofy.kernel/v2"; let _ = "nofy.deployment/v2"; }\n',
                encoding="utf-8",
            )
            problems, _ = contract_gate.verify_all(root, use_cli=False)
            self.assertTrue(any("EventEncoding::Exact" in p for p in problems), problems)
            self.assertTrue(any("config_json" in p for p in problems), problems)
            self.assertTrue(any("agent.create" in p for p in problems), problems)
            self.assertTrue(any("nofy.kernel/v2" in p for p in problems), problems)
            self.assertTrue(any("nofy.deployment/v2" in p for p in problems), problems)
            (client_src / "bad.rs").unlink()

            # MCP budget overrun fails Gate 3.
            mcp_problems: list[str] = []
            contract_gate.verify_mcp_budget(
                root,
                {
                    "mcp_metrics": {
                        "run": {"tools": 16, "bytes": 20000},
                        "build": {"tools": 18, "bytes": 12000},
                        "full": {"tools": 41, "bytes": 50000},
                    }
                },
                mcp_problems,
                require_live_metrics=True,
            )
            self.assertTrue(any("profile `run` exposes 16 tools" in p for p in mcp_problems), mcp_problems)
            self.assertTrue(any("profile `run` tools/list payload is 20000 bytes" in p for p in mcp_problems), mcp_problems)
            self.assertTrue(any("profile `full` tools/list payload is 50000 bytes" in p for p in mcp_problems), mcp_problems)

    def test_tool_input_schema_gate_forbids_required_nullable_and_allows_optional_non_null(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # 1. Clean schemas across manifest.json, module.json, preset.json, and protocol ops pass.
            manifest = root / "modules/workspace/files/manifest.json"
            manifest.parent.mkdir(parents=True)
            manifest.write_text(
                json.dumps(
                    {
                        "tools": {
                            "write_file": {
                                "contract": {
                                    "name": "write_file",
                                    "input_schema": {
                                        "type": "object",
                                        "additionalProperties": False,
                                        "required": ["path", "content"],
                                        "properties": {
                                            "path": {"type": "string"},
                                            "content": {"type": "string"},
                                            "expected_sha256": {
                                                "type": "string",
                                                "pattern": "^[0-9a-f]{64}$",
                                            },
                                        },
                                    },
                                }
                            }
                        }
                    }
                ),
                encoding="utf-8",
            )
            mod_json = root / "modules/demo/pkg/module.json"
            mod_json.parent.mkdir(parents=True)
            mod_json.write_text(
                json.dumps(
                    {
                        "modules": [
                            {
                                "config": {
                                    "contract": {
                                        "name": "demo_tool",
                                        "input_schema": {
                                            "type": "object",
                                            "required": ["id"],
                                            "properties": {
                                                "id": {"type": "string"},
                                                "note": {"type": ["string", "null"]},
                                            },
                                        },
                                    }
                                }
                            }
                        ]
                    }
                ),
                encoding="utf-8",
            )
            preset_json = root / "presets/demo/preset.json"
            preset_json.parent.mkdir(parents=True)
            preset_json.write_text(
                json.dumps(
                    {
                        "system": {
                            "modules": [
                                {
                                    "config": {
                                        "contract": {
                                            "name": "preset_tool",
                                            "input_schema": {
                                                "type": "object",
                                                "required": ["query"],
                                                "properties": {
                                                    "query": {"type": "string"},
                                                    "limit": {"type": "integer"},
                                                },
                                            },
                                        }
                                    }
                                }
                            ]
                        }
                    }
                ),
                encoding="utf-8",
            )
            clean_contract = {
                "operations": [
                    {
                        "operation": "demo.op",
                        "input_schema": {
                            "type": "object",
                            "required": ["name"],
                            "properties": {
                                "name": {"type": "string"},
                                "view": {"enum": ["a", "b", None], "type": "string"},
                            },
                        },
                    }
                ]
            }
            problems: list[str] = []
            scanned = contract_gate.verify_no_required_nullable_tool_inputs(
                root, clean_contract, problems
            )
            self.assertEqual(problems, [], problems)
            self.assertEqual(scanned, 4)

            # 2. Required + nullable across manifest.json (anyOf), module.json (type array),
            #    preset.json (oneOf + nested $ref), and protocol op (enum null) MUST fail.
            manifest.write_text(
                json.dumps(
                    {
                        "tools": {
                            "write_file": {
                                "contract": {
                                    "name": "write_file",
                                    "input_schema": {
                                        "type": "object",
                                        "required": ["path", "content", "expected_sha256"],
                                        "properties": {
                                            "path": {"type": "string"},
                                            "content": {"type": "string"},
                                            "expected_sha256": {
                                                "anyOf": [
                                                    {"type": "string", "pattern": "^[0-9a-f]{64}$"},
                                                    {"type": "null"},
                                                ]
                                            },
                                        },
                                    },
                                }
                            }
                        }
                    }
                ),
                encoding="utf-8",
            )
            mod_json.write_text(
                json.dumps(
                    {
                        "modules": [
                            {
                                "config": {
                                    "contract": {
                                        "name": "bad_mod_tool",
                                        "input_schema": {
                                            "type": "object",
                                            "required": ["token"],
                                            "properties": {
                                                "token": {"type": ["string", "null"]},
                                            },
                                        },
                                    }
                                }
                            }
                        ]
                    }
                ),
                encoding="utf-8",
            )
            preset_json.write_text(
                json.dumps(
                    {
                        "system": {
                            "modules": [
                                {
                                    "config": {
                                        "contract": {
                                            "name": "bad_preset_tool",
                                            "input_schema": {
                                                "type": "object",
                                                "$defs": {
                                                    "NullableInt": {
                                                        "oneOf": [
                                                            {"type": "integer"},
                                                            {"type": "null"},
                                                        ]
                                                    }
                                                },
                                                "required": ["items"],
                                                "properties": {
                                                    "items": {
                                                        "type": "array",
                                                        "items": {
                                                            "type": "object",
                                                            "required": ["cursor"],
                                                            "properties": {
                                                                "cursor": {
                                                                    "$ref": "#/$defs/NullableInt"
                                                                }
                                                            },
                                                        },
                                                    }
                                                },
                                            },
                                        }
                                    }
                                }
                            ]
                        }
                    }
                ),
                encoding="utf-8",
            )
            bad_contract = {
                "operations": [
                    {
                        "operation": "bad.op",
                        "input_schema": {
                            "type": "object",
                            "required": ["mode"],
                            "properties": {
                                "mode": {"enum": ["fast", None]},
                            },
                        },
                    }
                ]
            }
            bad_problems: list[str] = []
            contract_gate.verify_no_required_nullable_tool_inputs(
                root, bad_contract, bad_problems
            )
            self.assertEqual(len(bad_problems), 4, bad_problems)
            self.assertTrue(
                any("write_file" in p and "`expected_sha256`" in p for p in bad_problems),
                bad_problems,
            )
            self.assertTrue(
                any("bad_mod_tool" in p and "`token`" in p for p in bad_problems),
                bad_problems,
            )
            self.assertTrue(
                any("bad_preset_tool" in p and "`items[].cursor`" in p for p in bad_problems),
                bad_problems,
            )
            self.assertTrue(
                any("operation `bad.op`" in p and "`mode`" in p for p in bad_problems),
                bad_problems,
            )

    def test_repo_tool_input_schemas_have_zero_required_nullable_params(self):
        problems: list[str] = []
        scanned = contract_gate.verify_no_required_nullable_tool_inputs(
            REPO_ROOT, {"operations": []}, problems
        )
        self.assertEqual(problems, [], problems)
        self.assertGreaterEqual(scanned, 10)

    def test_active_docs_gate_passes_clean_fixture_and_detects_retired_drift_and_broken_links(self):
        def _synthetic_contract(sdk_ops: int = 43, mcp_tools: int = 41) -> dict:
            ops = []
            for idx in range(sdk_ops):
                ops.append(
                    {
                        "operation": f"op.{idx}",
                        "mcp_tool": f"nofy_op_{idx}" if idx < mcp_tools else None,
                    }
                )
            return {"protocol": "nofy.kernel", "contract_revision": "1.0", "operations": ops}

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            members = ", ".join(f'"crates/c{i}"' for i in range(18))
            (root / "Cargo.toml").write_text(
                f"[workspace]\nmembers = [{members}]\n",
                encoding="utf-8",
            )
            (root / "presets/main-agent").mkdir(parents=True)
            (root / "presets/main-agent/README.md").write_text("# Omni\n", encoding="utf-8")
            (root / "examples/external-agent").mkdir(parents=True)
            (root / "examples/external-agent/README.md").write_text("# External\n", encoding="utf-8")
            (root / "docs/manual").mkdir(parents=True)

            core_body = (
                "# Nofy\n\n"
                "Protocol `nofy.kernel` rev 1.0: 43 SDK ops / 41 MCP tools / 18 crates.\n"
                "[`presets/main-agent`](presets/main-agent/README.md) · "
                "[External](examples/external-agent/README.md) · "
                "[CLI](docs/manual/cli.md#usage) · "
                "[Envelope](nofy://schemas/envelope) · "
                "[Site](https://example.org) · "
                "[Anchor](#top)\n"
                "Inline code `[ignored](missing-inline.md)` stays ignored.\n"
                "```markdown\n[ignored](missing-fenced.md)\n```\n"
            )
            (root / "README.md").write_text(core_body, encoding="utf-8")
            (root / "README.zh-CN.md").write_text(core_body, encoding="utf-8")
            (root / "docs/release-notes.md").write_text(
                "# Release\n`nofy.kernel` 43 / 41 / 18 [External](../examples/external-agent/README.md)\n",
                encoding="utf-8",
            )
            (root / "docs/getting-started.md").write_text(
                "# Start\n[CLI](manual/cli.md)\n",
                encoding="utf-8",
            )
            (root / "docs/getting-started.en.md").write_text(
                "# Start EN\n[CLI](manual/cli.md)\n",
                encoding="utf-8",
            )
            (root / "docs/manual/README.md").write_text(
                "# Manual\n`nofy.kernel` 43 / 41 / 18 [CLI](cli.md)\n",
                encoding="utf-8",
            )
            (root / "docs/manual/cli.md").write_text(
                "# CLI\n## usage\n```sh\nnofy --toolset build project create coder --preset main-agent\n```\n",
                encoding="utf-8",
            )

            # 1. Clean fixture passes Gate 6 completely.
            problems: list[str] = []
            summary = contract_gate.verify_active_docs_contract_consistency(
                root, _synthetic_contract(), problems
            )
            self.assertEqual(problems, [], problems)
            self.assertEqual(summary["active_docs_scanned"], 7)
            self.assertGreaterEqual(summary["active_doc_links_checked"], 8)

            # 2. Every retired command/identifier is rejected (including inside fenced code blocks).
            retired_lines = "\n".join(
                f"line {i}: {tok}" for i, tok in enumerate(contract_gate.FORBIDDEN_ACTIVE_DOC_TOKENS)
            )
            (root / "docs/manual/cli.md").write_text(
                f"# CLI\n```sh\n{retired_lines}\n```\n",
                encoding="utf-8",
            )
            retired_problems: list[str] = []
            contract_gate.verify_active_docs_contract_consistency(
                root, _synthetic_contract(), retired_problems
            )
            for tok in contract_gate.FORBIDDEN_ACTIVE_DOC_TOKENS:
                self.assertTrue(
                    any(f"`{tok}`" in p for p in retired_problems),
                    f"expected Gate 6 to flag retired token {tok!r}, got {retired_problems}",
                )
            (root / "docs/manual/cli.md").write_text("# CLI\n", encoding="utf-8")

            # 3. Core entry docs missing live protocol or exact cardinalities fail Gate 6
            #    (substring digits like `2018` or `nofy.kernel/v3` must not satisfy exact checks).
            (root / "docs/release-notes.md").write_text(
                "# Release\nnofy.kernel/v3 430 / 410 / 2018\n",
                encoding="utf-8",
            )
            drift_problems: list[str] = []
            contract_gate.verify_active_docs_contract_consistency(
                root, _synthetic_contract(), drift_problems
            )
            self.assertTrue(any("missing live protocol `nofy.kernel`" in p for p in drift_problems), drift_problems)
            self.assertTrue(any("missing live SDK ops count `43`" in p for p in drift_problems), drift_problems)
            self.assertTrue(any("missing live MCP tools count `41`" in p for p in drift_problems), drift_problems)
            self.assertTrue(any("missing live workspace crates count `18`" in p for p in drift_problems), drift_problems)
            (root / "docs/release-notes.md").write_text(
                "# Release\n`nofy.kernel` 43 / 41 / 18\n",
                encoding="utf-8",
            )

            # 4. Broken relative links and repo-root escapes fail Gate 6.
            (root / "docs/getting-started.md").write_text(
                "# Start\n[Missing](manual/does-not-exist.md)\n[Escape](../../../outside.md)\n",
                encoding="utf-8",
            )
            link_problems: list[str] = []
            contract_gate.verify_active_docs_contract_consistency(
                root, _synthetic_contract(), link_problems
            )
            self.assertTrue(any("broken relative link `manual/does-not-exist.md`" in p for p in link_problems), link_problems)
            self.assertTrue(any("escapes repository root" in p for p in link_problems), link_problems)
            (root / "docs/getting-started.md").write_text("# Start\n[CLI](manual/cli.md)\n", encoding="utf-8")

            # 5. Missing required core entry doc fails Gate 6.
            (root / "docs/release-notes.md").unlink()
            missing_problems: list[str] = []
            contract_gate.verify_active_docs_contract_consistency(
                root, _synthetic_contract(), missing_problems
            )
            self.assertTrue(
                any("missing required core entry doc `docs/release-notes.md`" in p for p in missing_problems),
                missing_problems,
            )

    def test_repo_active_docs_satisfy_contract_consistency_gate(self):
        contract = contract_gate.parse_contract_from_rust_source(REPO_ROOT)
        self.assertIsNotNone(contract)
        problems: list[str] = []
        summary = contract_gate.verify_active_docs_contract_consistency(
            REPO_ROOT, contract, problems
        )
        self.assertEqual(problems, [], problems)
        self.assertGreaterEqual(summary["active_docs_scanned"], 10)
        self.assertGreaterEqual(summary["active_doc_links_checked"], 30)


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


class FrameworkBoundariesGateTests(unittest.TestCase):
    def test_shipped_source_gates_and_whitelist_cover_all_members(self):
        self.assertEqual(framework_boundaries.verify_source_gates(REPO_ROOT), [])
        members = set(framework_boundaries.load_workspace_members(REPO_ROOT))
        self.assertEqual(members, set(framework_boundaries.ALLOWED_INTERNAL_CLOSURE))
        self.assertEqual(
            framework_boundaries.ALLOWED_INTERNAL_CLOSURE["nofy-protocol"],
            {"nofy-protocol"},
        )
        self.assertNotIn(
            "nofy-memory",
            framework_boundaries.ALLOWED_INTERNAL_CLOSURE["nofy-agent-host"],
        )
        self.assertNotIn(
            "nofy-agent-client",
            framework_boundaries.ALLOWED_INTERNAL_CLOSURE["nofy-agent-host"],
        )
        self.assertNotIn(
            "nofy-agent-project",
            framework_boundaries.ALLOWED_INTERNAL_CLOSURE["nofy-agent-host"],
        )
        self.assertNotIn(
            "nofy-agent-eval",
            framework_boundaries.ALLOWED_INTERNAL_CLOSURE["nofy-agent-host"],
        )
        self.assertEqual(len(members), 20)
        self.assertIn("nofy-rhai-guard", members)
        self.assertEqual(
            framework_boundaries.ALLOWED_INTERNAL_CLOSURE["nofy-rhai-guard"],
            {"nofy-rhai-guard"},
        )
        self.assertIn("nofy-task-experience", members)
        self.assertNotIn("nofy-agent-mcp", members)
        self.assertNotIn(
            "nofy-agent-client",
            framework_boundaries.ALLOWED_INTERNAL_CLOSURE["nofy-server"],
        )

    def test_anti_monolith_packaging_cross_crate_includes_and_literals(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            # 1. Clean host lib-only fixture passes.
            host_dir = root / "crates/nofy-agent-host"
            (host_dir / "src").mkdir(parents=True)
            (host_dir / "Cargo.toml").write_text(
                '[package]\nname = "nofy-agent-host"\nversion = "0.1.0"\n',
                encoding="utf-8",
            )
            (host_dir / "src/lib.rs").write_text(
                "\n".join(
                    [
                        "// omni main-agent /api/v1/projects in comments are ignored",
                        "pub fn ok() -> &'static str { \"kernel\" }",
                        "#[cfg(test)]",
                        "mod tests {",
                        '    const ALLOWED_IN_TESTS: &str = "omni";',
                        "}",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            proto_dir = root / "crates/nofy-protocol"
            (proto_dir / "src").mkdir(parents=True)
            (proto_dir / "src/discovery.rs").write_text(
                'pub const DOC: &str = include_str!("../contracts/http-client.json");\n',
                encoding="utf-8",
            )
            self.assertEqual(framework_boundaries.verify_source_gates(root), [])

            # 2. Reintroducing main.rs, [[bin]], feature-authoring, or retired host modules fails.
            (host_dir / "src/main.rs").write_text("fn main() {}\n", encoding="utf-8")
            (host_dir / "src/work.rs").write_text("// retired\n", encoding="utf-8")
            (host_dir / "src/api").mkdir(parents=True, exist_ok=True)
            (host_dir / "src/api/memory.rs").write_text("// retired\n", encoding="utf-8")
            (host_dir / "src/loader").mkdir(parents=True, exist_ok=True)
            (host_dir / "src/loader/memory.rs").write_text("// retired\n", encoding="utf-8")
            (host_dir / "Cargo.toml").write_text(
                '[package]\nname = "nofy-agent-host"\nversion = "0.1.0"\n'
                '[[bin]]\nname = "nofy-agent-host"\npath = "src/main.rs"\n'
                '[features]\nfeature-authoring = []\n',
                encoding="utf-8",
            )
            pkg_problems = framework_boundaries.check_microkernel_packaging(root)
            self.assertTrue(any("main.rs" in p for p in pkg_problems), pkg_problems)
            self.assertTrue(any("work.rs" in p for p in pkg_problems), pkg_problems)
            self.assertTrue(any("api/memory.rs" in p for p in pkg_problems), pkg_problems)
            self.assertTrue(any("loader/memory.rs" in p for p in pkg_problems), pkg_problems)
            self.assertTrue(any("[[bin]]" in p for p in pkg_problems), pkg_problems)
            self.assertTrue(any("feature-authoring" in p for p in pkg_problems), pkg_problems)

            # 3. Cross-crate include_str!/include_bytes!/include! (including nested concat!/env!)
            #    and raw-string #[path] smuggling fail, while safe OUT_DIR include! passes.
            (proto_dir / "src/generated.rs").write_text(
                'include!(concat!(env!("OUT_DIR"), "/generated.rs"));\n'
                'pub const SAFE_WS: &str = "/api/v1/workspace/changes";\n',
                encoding="utf-8",
            )
            self.assertEqual(framework_boundaries.scan_cross_crate_includes(root), [])

            (host_dir / "src/smuggle.rs").write_text(
                "\n".join(
                    [
                        'const A: &str = include_str!("../../../nofy-agent-client/contracts/http-client.json");',
                        'const B: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../nofy-agent-client/contracts/http-client.json"));',
                        'const C: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/.", "./nofy-agent-client/contracts/http-client.json"));',
                        'const D: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../other/data.bin"));',
                        'include!(concat!(env!("CARGO_MANIFEST_DIR"), "/../other/mod.rs"));',
                        'include!("../../other/mod.rs");',
                        '#[path = "../other.rs"]',
                        "mod other1;",
                        '#[path = r"../other_raw.rs"]',
                        "mod other2;",
                        '#[path = r#"../other_hash.rs"#]',
                        "mod other3;",
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            inc_problems = framework_boundaries.scan_cross_crate_includes(root)
            self.assertEqual(len(inc_problems), 9, inc_problems)
            self.assertTrue(any("include_str!" in p and "escapes crate" in p for p in inc_problems), inc_problems)
            self.assertTrue(any("include_str!" in p and "smuggle parent traversal" in p for p in inc_problems), inc_problems)
            self.assertTrue(any("include_bytes!" in p and "smuggle parent traversal" in p for p in inc_problems), inc_problems)
            self.assertTrue(any("include!" in p and "smuggle parent traversal" in p for p in inc_problems), inc_problems)
            self.assertTrue(any("include!" in p and "escapes crate" in p for p in inc_problems), inc_problems)
            self.assertEqual(
                sum(1 for p in inc_problems if "#[path" in p),
                3,
                inc_problems,
            )

            # 4. Product/monolith literals in host or runtime production src fail,
            #    while legitimate /api/v1/workspace/changes stays allowed.
            (host_dir / "src/leak.rs").write_text(
                "\n".join(
                    [
                        'pub const OK: &str = "/api/v1/workspace/changes";',
                        'pub const P: &str = "/api/v1/projects";',
                        'pub const N: &str = "omni";',
                        'pub const T: &str = "tool.sdk_authoring";',
                        'pub const W1: &str = "tool.sdk_work";',
                        'pub const W2: &str = "/api/v1/work/list";',
                        'pub const M1: &str = "/api/v1/memory/items";',
                        'pub const M2: &str = "resource.memory";',
                        'pub const S1: &str = "/api/v1/source-archives";',
                        'pub const MP: &str = "/api/v1/module-packages";',
                    ]
                )
                + "\n",
                encoding="utf-8",
            )
            lit_problems = framework_boundaries.scan_monolith_literals(root)
            self.assertEqual(len(lit_problems), 9, lit_problems)


if __name__ == "__main__":
    unittest.main()
