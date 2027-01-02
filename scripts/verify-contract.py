#!/usr/bin/env python3
"""Verify the single Code-First `nofy.kernel` contract across all layers.

Enforces 6 structural gates:
1. Zero orphan routes: Axum routes mounted across `nofy-agent-host`, `nofy-server`
   extensions, and `nofy-agent-eval` must match `nofy-protocol` `OperationSpec` (43)
   + `SSE_STREAMS` (2) 1:1, allowing only explicit infrastructure probes (`/healthz`).
2. ErrorCode <-> HTTP Status <-> CLI Exit Code bidirectional closure in `nofy-protocol`.
3. MCP tool-tax budget ratchet: actual serialized `tools/list` metrics from
   `nofy contract export` must satisfy `run <= 15 tools / <= 16 KB`,
   `build <= 20 tools / <= 24 KB`, and `full <= 42 tools / <= 48 KB`, with zero
   per-tool `output_schema` inlining.
4. Single-track anti-regression ban: forbids retired JSON mirror copies, retired
   crates/paths, `EventEncoding::Exact`, legacy `*_json` contract carriers, and
   legacy `agent.*` / `draft.*` / `work.*` / `system.*` / `tool.sdk_*` identifiers.
5. Tool `input_schema` anti-pattern ban: forbids any LLM tool parameter across
   `modules/**/manifest.json`, `modules/**/module.json`, `presets/**/preset.json`,
   and `nofy-protocol` operations from being simultaneously `required` and nullable
   (`type` containing `"null"`, `anyOf`/`oneOf` containing `{"type":"null"}`, etc.).
6. Active entry-doc contract consistency & link gate: scans `README.md`,
   `README.zh-CN.md`, `docs/release-notes.md`, `docs/getting-started*.md`, and
   `docs/manual/*.md` to forbid retired commands/identifiers, enforce live
   contract numbers (`nofy.kernel`, 43, 41, 20) in core entry docs, and enforce
   zero broken relative Markdown links.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tomllib
from urllib.parse import unquote

_SCRIPTS_DIR = str(Path(__file__).resolve().parent)
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

import _rust_scan

ROOT = Path(__file__).resolve().parents[1]

EXPECTED_PROTOCOL = "nofy.kernel"
EXPECTED_CONTRACT_REVISION = "1.0"
EXPECTED_SDK_OPS = 43
EXPECTED_MCP_TOOLS = 41
EXPECTED_SSE_STREAMS = 2
EXPECTED_ERROR_CODES = 21
EXPECTED_WORKSPACE_CRATES = 20

ACTIVE_ENTRY_DOCS: tuple[str, ...] = (
    "README.md",
    "README.zh-CN.md",
    "docs/release-notes.md",
    "docs/getting-started.md",
    "docs/getting-started.en.md",
)

ACTIVE_MANUAL_DIR = "docs/manual"

CORE_ENTRY_DOCS: tuple[str, ...] = (
    "README.md",
    "README.zh-CN.md",
    "docs/release-notes.md",
    "docs/manual/README.md",
)

FORBIDDEN_ACTIVE_DOC_TOKENS: tuple[str, ...] = (
    "target/debug/nofy-agent-host",
    "nofy agent ",
    "nofy system ",
    "nofy draft ",
    "nofy work ",
    "tool.sdk_authoring",
    "tool.sdk_work",
    "tool.sdk_evolution",
    "tool.sdk_feature",
    "--dev-web-dist",
    "nofy.kernel/v1",
    "nofy.kernel/v2",
    "nofy.deployment/v2",
    "104 项操作",
    "102 个 MCP",
    "21 包",
)

INFRA_PROBE_ROUTES: set[tuple[str, str]] = {
    ("GET", "/healthz"),
}

MCP_BUDGETS: dict[str, tuple[int, int]] = {
    "run": (15, 16 * 1024),
    "build": (20, 24 * 1024),
    "full": (42, 48 * 1024),
}

RETIRED_CONTRACT_PATHS: tuple[tuple[str, str], ...] = (
    ("crates/nofy-protocol/contracts/http-client.json", "retired mirror contract JSON"),
    ("crates/nofy-agent-client/contracts/operations.json", "retired client contract JSON"),
    ("crates/nofy-agent-client/contracts/contracts.schema.json", "retired client schema JSON"),
    ("docs/manual/http-api-index.json", "retired manual HTTP API index mirror"),
    ("docs/manual/operations.json", "retired manual operations mirror"),
    ("docs/manual/contracts.schema.json", "retired manual schema mirror"),
    ("crates/nofy-agent-mcp", "retired standalone MCP crate (merged into nofy-cli)"),
    ("crates/nofy-server/src/extensions/work_sdk.rs", "retired transitional work_sdk extension"),
    ("crates/nofy-server/src/extensions/work_sdk", "retired transitional work_sdk module dir"),
    ("scripts/verify-doc-claims.py", "retired doc-claims gate (replaced by verify-contract.py)"),
)

FORBIDDEN_SINGLE_TRACK_LITERALS: tuple[str, ...] = (
    "tool.sdk_authoring",
    "tool.sdk_work",
    "tool.sdk_evolution",
    "tool.sdk_feature",
    "tool.agent_tasks",
    "resource.agent_tasks",
    "binding.agent_tasks",
    "nofy.client/v1",
    "nofy.kernel/v2",
    "nofy.deployment/v2",
    "/api/v1/drafts",
    "/api/v1/publish",
    "/api/v1/sessions/capabilities",
    "/api/v1/work/",
)

FORBIDDEN_LEGACY_PREFIXES: tuple[str, ...] = (
    "agent.",
    "draft.",
    "work.",
    "system.",
)

FORBIDDEN_JSON_CARRIER_FIELDS: tuple[str, ...] = (
    "native_json",
    "config_json",
    "definition_json",
    "module_json",
    "native_module_json",
    "deployment_json",
    "document_json",
    "arguments_json",
    "input_json",
    "patch_json",
    "source_json",
    "parameters_json",
    "limits_json",
    "policy_json",
    "receipt_json",
    "metadata_json",
)

ROUTE_SCAN_ROOTS: tuple[str, ...] = (
    "crates/nofy-agent-host/src",
    "crates/nofy-server/src/extensions",
    "crates/nofy-agent-eval/src",
)

SINGLE_TRACK_PREFIX_SCAN_ROOTS: tuple[str, ...] = (
    "crates/nofy-protocol/src",
    "crates/nofy-agent-client/src",
    "crates/nofy-cli/src",
    "crates/nofy-server/src/extensions/kernel_sdk.rs",
    "crates/nofy-server/src/extensions/kernel_sdk",
)

TOOL_SCHEMA_SCAN_GLOBS: tuple[tuple[str, str], ...] = (
    ("modules", "manifest.json"),
    ("modules", "module.json"),
    ("presets", "preset.json"),
)

PARAM_RE = re.compile(r"\{[^/}]+\}")
HTTP_METHOD_CALL_RE = re.compile(r"(?:^|[.\s:(,])(?:axum::routing::)?(get|post|put|delete|patch)\s*\(")
STRING_LIT_RE = re.compile(r'"((?:\\.|[^"\\])*)"')
FENCE_OPEN_RE = re.compile(r"^\s*(`{3,}|~{3,})")
MD_LINK_OR_CODE_RE = re.compile(
    r"!?\[(?:[^\[\]`\\]|\\.|`[^`\n]*`)*\]\(([^)\n]+)\)"
    r"|`[^`\n]+`"
)
URI_SCHEME_RE = re.compile(r"^[a-zA-Z][a-zA-Z0-9+.-]*:")


def is_test_rs_file(path: Path) -> bool:
    name = path.name
    return name == "tests.rs" or name.endswith("_tests.rs") or name.endswith("_test.rs") or "tests" in path.parts


def normalize_route(route: str) -> str:
    return PARAM_RE.sub("{param}", route.strip())


def _find_matching_paren(structure: str, open_idx: int) -> int:
    depth = 0
    for idx in range(open_idx, len(structure)):
        ch = structure[idx]
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                return idx
    return -1


def extract_axum_routes_from_rust(source: str) -> list[tuple[str, str]]:
    """Extract `(HTTP_METHOD, path)` pairs from production Axum `.route(...)` calls."""
    code, structure = _rust_scan.mask_rust(source)
    prod_structure = _rust_scan.strip_cfg_test_items(structure)
    routes: list[tuple[str, str]] = []
    for m in re.finditer(r"\.\s*route\s*\(", prod_structure):
        open_idx = prod_structure.find("(", m.start())
        close_idx = _find_matching_paren(prod_structure, open_idx)
        if close_idx < 0:
            continue
        inner_code = code[open_idx + 1 : close_idx]
        inner_struct = prod_structure[open_idx + 1 : close_idx]
        # Split on first top-level comma separating route path from handler expr.
        depth = 0
        comma_idx = -1
        for i, ch in enumerate(inner_struct):
            if ch in "([{":
                depth += 1
            elif ch in ")]}":
                depth -= 1
            elif ch == "," and depth == 0:
                comma_idx = i
                break
        if comma_idx < 0:
            continue
        path_part = inner_code[:comma_idx]
        handler_struct = inner_struct[comma_idx + 1 :]
        lit = STRING_LIT_RE.search(path_part)
        if not lit:
            continue
        route_path = lit.group(1)
        if not route_path.startswith("/"):
            continue
        methods = {
            hm.group(1).upper()
            for hm in HTTP_METHOD_CALL_RE.finditer(handler_struct)
        }
        for method in sorted(methods):
            routes.append((method, route_path))
    return routes


def scan_mounted_routes(root: Path) -> tuple[dict[tuple[str, str], list[str]], list[str]]:
    """Scan Axum routes mounted by host, server extensions, and eval."""
    mounted: dict[tuple[str, str], list[str]] = {}
    problems: list[str] = []
    for rel_root in ROUTE_SCAN_ROOTS:
        base = root / rel_root
        if not base.exists():
            continue
        files = [base] if base.is_file() else sorted(base.rglob("*.rs"))
        for path in files:
            if is_test_rs_file(path):
                continue
            rel = path.relative_to(root).as_posix()
            try:
                text = path.read_text(encoding="utf-8")
            except OSError as exc:
                problems.append(f"{rel}: failed to read: {exc}")
                continue
            for method, route in extract_axum_routes_from_rust(text):
                key = (method, normalize_route(route))
                mounted.setdefault(key, []).append(f"{rel} ({method} {route})")
    return mounted, problems


def parse_contract_from_rust_source(root: Path) -> dict | None:
    """Pure-source fallback parser for `crates/nofy-protocol/src/{operations,errors}.rs`."""
    ops_path = root / "crates/nofy-protocol/src/operations.rs"
    err_path = root / "crates/nofy-protocol/src/errors.rs"
    if not ops_path.is_file() or not err_path.is_file():
        return None
    ops_code, ops_struct = _rust_scan.mask_rust(ops_path.read_text(encoding="utf-8"))
    ops_struct = _rust_scan.strip_cfg_test_items(ops_struct)

    operations = []
    for m in re.finditer(r"OperationSpec\s*\{", ops_struct):
        start = ops_struct.find("{", m.start())
        depth = 0
        end = -1
        for idx in range(start, len(ops_struct)):
            if ops_struct[idx] == "{":
                depth += 1
            elif ops_struct[idx] == "}":
                depth -= 1
                if depth == 0:
                    end = idx
                    break
        if end < 0:
            continue
        block = ops_code[start : end + 1]
        op = re.search(r'\boperation\s*:\s*"([^"]+)"', block)
        method = re.search(r'\bhttp_method\s*:\s*"([^"]+)"', block)
        route = re.search(r'\bhttp_route\s*:\s*"([^"]+)"', block)
        mcp_some = re.search(r'\bmcp_tool\s*:\s*Some\(\s*"([^"]+)"\s*\)', block)
        if op and method and route:
            operations.append(
                {
                    "operation": op.group(1),
                    "mcp_tool": mcp_some.group(1) if mcp_some else None,
                    "http_method": method.group(1),
                    "http_route": route.group(1),
                }
            )

    streams = []
    for m in re.finditer(r"SseStreamSpec\s*\{", ops_struct):
        start = ops_struct.find("{", m.start())
        depth = 0
        end = -1
        for idx in range(start, len(ops_struct)):
            if ops_struct[idx] == "{":
                depth += 1
            elif ops_struct[idx] == "}":
                depth -= 1
                if depth == 0:
                    end = idx
                    break
        if end < 0:
            continue
        block = ops_code[start : end + 1]
        name = re.search(r'\bname\s*:\s*"([^"]+)"', block)
        method = re.search(r'\bhttp_method\s*:\s*"([^"]+)"', block)
        route = re.search(r'\bhttp_route\s*:\s*"([^"]+)"', block)
        if name and method and route:
            streams.append(
                {
                    "name": name.group(1),
                    "http_method": method.group(1),
                    "http_route": route.group(1),
                }
            )

    err_code, err_struct = _rust_scan.mask_rust(err_path.read_text(encoding="utf-8"))
    err_struct = _rust_scan.strip_cfg_test_items(err_struct)
    error_codes = []
    for m in re.finditer(r"ErrorCodeSpec\s*\{", err_struct):
        start = err_struct.find("{", m.start())
        depth = 0
        end = -1
        for idx in range(start, len(err_struct)):
            if err_struct[idx] == "{":
                depth += 1
            elif err_struct[idx] == "}":
                depth -= 1
                if depth == 0:
                    end = idx
                    break
        if end < 0:
            continue
        block = err_code[start : end + 1]
        code_m = re.search(r'\bcode\s*:\s*"([^"]+)"', block)
        origin_m = re.search(r"\borigin\s*:\s*ErrorOrigin::(Kernel|Adapter|Both)", block)
        http_m = re.search(r"\bhttp_status\s*:\s*&\[([^\]]*)\]", block)
        exit_m = re.search(r"\bexit_code\s*:\s*(\d+)", block)
        retry_m = re.search(r"\bretryable\s*:\s*(true|false)", block)
        meaning_m = re.search(r'\bmeaning\s*:\s*"((?:\\.|[^"\\])*)"', block)
        if code_m and origin_m and http_m and exit_m and retry_m and meaning_m:
            statuses = [int(x.strip()) for x in http_m.group(1).split(",") if x.strip()]
            error_codes.append(
                {
                    "code": code_m.group(1),
                    "origin": origin_m.group(1).lower(),
                    "http_status": statuses,
                    "exit_code": int(exit_m.group(1)),
                    "retryable": retry_m.group(1) == "true",
                    "meaning": meaning_m.group(1),
                }
            )

    return {
        "protocol": EXPECTED_PROTOCOL,
        "contract_revision": EXPECTED_CONTRACT_REVISION,
        "operations": operations,
        "streams": streams,
        "error_codes": error_codes,
    }


def export_contract_via_cli(root: Path) -> tuple[dict | None, str | None]:
    """Run `nofy contract export` if the CLI binary is available or buildable offline."""
    exe = ".exe" if os.name == "nt" else ""
    candidates = [
        root / "target/debug" / f"nofy{exe}",
        root / "target/release" / f"nofy{exe}",
    ]
    for bin_path in candidates:
        if bin_path.is_file():
            proc = subprocess.run(
                [str(bin_path), "contract", "export"],
                cwd=root,
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode != 0:
                return None, f"{bin_path} contract export failed: {proc.stderr.strip()}"
            try:
                return json.loads(proc.stdout), None
            except ValueError as exc:
                return None, f"invalid JSON from {bin_path} contract export: {exc}"
    if (root / "Cargo.toml").is_file() and (root / "crates/nofy-cli/Cargo.toml").is_file():
        proc = subprocess.run(
            ["cargo", "run", "--offline", "--quiet", "-p", "nofy-cli", "--", "contract", "export"],
            cwd=root,
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode == 0:
            try:
                return json.loads(proc.stdout), None
            except ValueError as exc:
                return None, f"invalid JSON from cargo run nofy contract export: {exc}"
        return None, f"cargo run nofy contract export failed: {proc.stderr.strip()}"
    return None, None


def verify_route_bijection(root: Path, contract: dict, problems: list[str]) -> dict:
    """Gate 1: 1:1 exact route bijection between `nofy-protocol` and Axum routers."""
    declared: dict[tuple[str, str], str] = {}
    for entry in contract.get("operations", []):
        method = str(entry.get("http_method", "")).upper()
        route = str(entry.get("http_route", ""))
        op = str(entry.get("operation", ""))
        key = (method, normalize_route(route))
        if key in declared:
            problems.append(
                f"route-gate: duplicate contract route {method} {route} ({declared[key]} vs {op})"
            )
        declared[key] = op

    for stream in contract.get("streams") or contract.get("sse_streams") or []:
        method = str(stream.get("http_method", "")).upper()
        route = str(stream.get("http_route", ""))
        name = str(stream.get("name", ""))
        key = (method, normalize_route(route))
        if key in declared:
            problems.append(
                f"route-gate: duplicate contract stream route {method} {route} ({declared[key]} vs {name})"
            )
        declared[key] = f"stream:{name}"

    mounted, scan_problems = scan_mounted_routes(root)
    problems.extend(scan_problems)

    for key, locs in sorted(mounted.items()):
        if len(locs) > 1:
            problems.append(
                f"route-gate: duplicate Axum route {key[0]} {key[1]} mounted at {', '.join(locs)}"
            )
        if key not in declared and key not in INFRA_PROBE_ROUTES:
            problems.append(
                f"route-gate: orphan Axum route {key[0]} {key[1]} mounted at {locs[0]} not in nofy.kernel contract"
            )

    for key, owner in sorted(declared.items()):
        if key not in mounted:
            problems.append(
                f"route-gate: contract route {key[0]} {key[1]} ({owner}) is not mounted in host/server/eval"
            )

    return {"declared_routes": len(declared), "mounted_routes": len(mounted)}


def verify_error_codes(root: Path, contract: dict, problems: list[str]) -> int:
    """Gate 2: ErrorCode <-> HTTP Status <-> CLI Exit Code bidirectional closure."""
    entries = contract.get("error_codes", [])
    if not isinstance(entries, list) or not entries:
        problems.append("error-gate: contract error_codes list is missing or empty")
        return 0

    seen: set[str] = set()
    for entry in entries:
        code = entry.get("code")
        origin = entry.get("origin")
        http_status = entry.get("http_status")
        exit_code = entry.get("exit_code")
        retryable = entry.get("retryable")
        meaning = entry.get("meaning")

        if not isinstance(code, str) or not code:
            problems.append("error-gate: error code entry missing string `code`")
            continue
        if code in seen:
            problems.append(f"error-gate: duplicate error code `{code}`")
        seen.add(code)

        if origin not in ("kernel", "adapter", "both"):
            problems.append(f"error-gate: `{code}` has invalid origin `{origin}`")
        if not isinstance(http_status, list) or not all(
            isinstance(s, int) and not isinstance(s, bool) and 400 <= s <= 599
            for s in http_status
        ):
            problems.append(f"error-gate: `{code}` has invalid http_status `{http_status}`")
        elif origin == "adapter" and http_status:
            problems.append(f"error-gate: adapter code `{code}` must not have an HTTP status")
        elif origin in ("kernel", "both") and not http_status:
            problems.append(f"error-gate: {origin} code `{code}` must declare an HTTP status")

        if not isinstance(exit_code, int) or isinstance(exit_code, bool) or not (1 <= exit_code <= 255):
            problems.append(f"error-gate: `{code}` has invalid CLI exit_code `{exit_code}`")
        if not isinstance(retryable, bool):
            problems.append(f"error-gate: `{code}` must set boolean `retryable`")
        if not isinstance(meaning, str) or not meaning.strip():
            problems.append(f"error-gate: `{code}` has no meaning")

    # Verify Rust enum variants match ERROR_CODES 1:1 when source is present.
    errors_rs = root / "crates/nofy-protocol/src/errors.rs"
    if errors_rs.is_file():
        _, struct = _rust_scan.mask_rust(errors_rs.read_text(encoding="utf-8"))
        prod = _rust_scan.strip_cfg_test_items(struct)
        enum_m = re.search(r"pub\s+enum\s+ErrorCode\s*\{([^}]*)\}", prod)
        if enum_m:
            body = re.sub(r"#\[[^\]]*\]", "", enum_m.group(1))
            variants = [
                part.strip()
                for part in body.split(",")
                if part.strip()
            ]
            if len(variants) != len(seen):
                problems.append(
                    f"error-gate: ErrorCode enum has {len(variants)} variants but ERROR_CODES has {len(seen)}"
                )

    return len(seen)


def verify_mcp_budget(root: Path, contract: dict, problems: list[str], require_live_metrics: bool) -> dict:
    """Gate 3: MCP tool-tax budget ratchet and per-tool outputSchema ban."""
    metrics = contract.get("mcp_metrics")
    if isinstance(metrics, dict):
        for profile, (max_tools, max_bytes) in MCP_BUDGETS.items():
            entry = metrics.get(profile)
            if not isinstance(entry, dict):
                problems.append(f"mcp-budget: missing profile `{profile}` in mcp_metrics")
                continue
            tools = entry.get("tools")
            nbytes = entry.get("bytes")
            if not isinstance(tools, int) or not isinstance(nbytes, int):
                problems.append(f"mcp-budget: malformed metrics for `{profile}`: {entry!r}")
                continue
            if tools > max_tools:
                problems.append(
                    f"mcp-budget: profile `{profile}` exposes {tools} tools (budget <= {max_tools})"
                )
            if nbytes > max_bytes:
                problems.append(
                    f"mcp-budget: profile `{profile}` tools/list payload is {nbytes} bytes (budget <= {max_bytes})"
                )
    elif require_live_metrics:
        problems.append("mcp-budget: `nofy contract export` output missing `mcp_metrics`")

    # Static check: no per-tool output_schema inlining in nofy-cli/src/mcp.rs.
    mcp_rs = root / "crates/nofy-cli/src/mcp.rs"
    if mcp_rs.is_file():
        _, struct = _rust_scan.mask_rust(mcp_rs.read_text(encoding="utf-8"))
        prod = _rust_scan.strip_cfg_test_items(struct)
        if "with_raw_output_schema" in prod or "output_schema" in prod:
            problems.append(
                "mcp-budget: crates/nofy-cli/src/mcp.rs must not inline per-tool output_schema (use nofy://schemas/envelope)"
            )

    return metrics if isinstance(metrics, dict) else {}


def _scan_schema_for_json_props(
    node: object, op: str, prefix: str, problems: list[str]
) -> None:
    if isinstance(node, dict):
        props = node.get("properties")
        if isinstance(props, dict):
            for prop_name, prop_schema in props.items():
                full_name = f"{prefix}.{prop_name}" if prefix else str(prop_name)
                if isinstance(prop_name, str) and prop_name.endswith("_json"):
                    problems.append(
                        f"single-track: operation `{op}` schema property `{full_name}` uses forbidden `*_json` string carrier"
                    )
                _scan_schema_for_json_props(prop_schema, op, full_name, problems)
        for container_key in ("$defs", "definitions"):
            defs = node.get(container_key)
            if isinstance(defs, dict):
                for def_name, def_schema in defs.items():
                    _scan_schema_for_json_props(
                        def_schema, op, f"{prefix}#{def_name}", problems
                    )
        for combinator in ("oneOf", "anyOf", "allOf"):
            variants = node.get(combinator)
            if isinstance(variants, list):
                for idx, variant in enumerate(variants):
                    _scan_schema_for_json_props(
                        variant, op, f"{prefix}[{combinator}:{idx}]", problems
                    )
        if "items" in node:
            _scan_schema_for_json_props(node["items"], op, f"{prefix}[]", problems)
        if isinstance(node.get("additionalProperties"), dict):
            _scan_schema_for_json_props(
                node["additionalProperties"], op, f"{prefix}.*", problems
            )
    elif isinstance(node, list):
        for idx, item in enumerate(node):
            _scan_schema_for_json_props(item, op, f"{prefix}[{idx}]", problems)


def verify_single_track(root: Path, contract: dict, problems: list[str]) -> None:
    """Gate 4: Single-track anti-regression scan across repo files and contract."""
    for rel, reason in RETIRED_CONTRACT_PATHS:
        target = root / rel
        if target.exists() or target.is_symlink():
            problems.append(f"single-track: retired path `{rel}` exists ({reason})")

    # Check exported contract has zero `*_json` property names or legacy operation prefixes.
    seen_ops: set[str] = set()
    seen_mcp: set[str] = set()
    for entry in contract.get("operations", []):
        op = entry.get("operation", "")
        mcp = entry.get("mcp_tool")
        if op in seen_ops:
            problems.append(f"single-track: duplicate operation `{op}`")
        seen_ops.add(op)
        if mcp is not None:
            if mcp in seen_mcp:
                problems.append(f"single-track: duplicate mcp_tool `{mcp}`")
            seen_mcp.add(mcp)
        for prefix in FORBIDDEN_LEGACY_PREFIXES:
            if isinstance(op, str) and op.startswith(prefix):
                problems.append(f"single-track: forbidden legacy operation prefix `{op}`")
        for schema_key in ("input_schema", "output_schema"):
            if schema_key in entry:
                _scan_schema_for_json_props(entry[schema_key], str(op), "", problems)

    # Scan `crates/nofy-protocol/src/dto.rs` for any `*_json` DTO struct fields or renames.
    dto_rs = root / "crates/nofy-protocol/src/dto.rs"
    if dto_rs.is_file():
        dto_code, dto_struct = _rust_scan.mask_rust(dto_rs.read_text(encoding="utf-8"))
        dto_prod_code, dto_prod_struct = _rust_scan.strip_test_modules(dto_code, dto_struct)
        dto_prod_struct = _rust_scan.strip_cfg_test_items(dto_prod_struct)
        for field_m in re.finditer(r"\bpub\s+([A-Za-z_]\w*_json)\s*:", dto_prod_struct):
            problems.append(
                f"single-track: crates/nofy-protocol/src/dto.rs declares forbidden `*_json` DTO field `{field_m.group(1)}`"
            )
        for lit in STRING_LIT_RE.finditer(dto_prod_code):
            val = lit.group(1)
            if val.endswith("_json"):
                problems.append(
                    f"single-track: crates/nofy-protocol/src/dto.rs contains forbidden `*_json` wire name `{val}`"
                )

    # Scan all production Rust files under crates/ for EventEncoding::Exact and forbidden literals.
    crates_dir = root / "crates"
    if crates_dir.is_dir():
        for path in sorted(crates_dir.rglob("*.rs")):
            rel = path.relative_to(root).as_posix()
            parts = path.relative_to(crates_dir).parts
            if len(parts) < 3 or parts[1] != "src" or is_test_rs_file(path):
                continue
            try:
                text = path.read_text(encoding="utf-8")
            except OSError as exc:
                problems.append(f"{rel}: failed to read: {exc}")
                continue
            code, struct = _rust_scan.mask_rust(text)
            prod_code, prod_struct = _rust_scan.strip_test_modules(code, struct)
            prod_struct = _rust_scan.strip_cfg_test_items(prod_struct)

            if "EventEncoding::Exact" in prod_struct or "encoding=exact" in prod_code:
                problems.append(f"single-track: `{rel}` references retired EventEncoding::Exact")

            for lit in STRING_LIT_RE.finditer(prod_code):
                val = lit.group(1)
                for forbidden in FORBIDDEN_SINGLE_TRACK_LITERALS:
                    if forbidden in val:
                        problems.append(
                            f"single-track: `{rel}` contains forbidden legacy literal `{forbidden}`"
                        )

    # Scan contract-bearing crates for legacy op prefixes and `*_json` string carriers.
    for rel_root in SINGLE_TRACK_PREFIX_SCAN_ROOTS:
        target = root / rel_root
        if not target.exists():
            continue
        files = [target] if target.is_file() else sorted(target.rglob("*.rs"))
        for path in files:
            if is_test_rs_file(path):
                continue
            rel = path.relative_to(root).as_posix()
            text = path.read_text(encoding="utf-8")
            code, struct = _rust_scan.mask_rust(text)
            prod_code, _ = _rust_scan.strip_test_modules(code, struct)
            for lit in STRING_LIT_RE.finditer(prod_code):
                val = lit.group(1)
                for prefix in FORBIDDEN_LEGACY_PREFIXES:
                    if val.startswith(prefix) and not val.startswith("system.prompt"):
                        problems.append(
                            f"single-track: `{rel}` contains legacy operation literal `{val}`"
                        )
                for carrier in FORBIDDEN_JSON_CARRIER_FIELDS:
                    if val == carrier or val.endswith(f".{carrier}"):
                        problems.append(
                            f"single-track: `{rel}` contains forbidden `*_json` carrier `{val}`"
                        )

    # Check Omni preset uses single `tool.kernel_sdk` and zero legacy SDK/task factories.
    omni_preset = root / "presets/main-agent/preset.json"
    if omni_preset.is_file():
        raw = omni_preset.read_text(encoding="utf-8")
        for banned in (
            "tool.sdk_authoring",
            "tool.sdk_work",
            "tool.agent_tasks",
            "resource.agent_tasks",
            "binding.agent_tasks",
        ):
            if banned in raw:
                problems.append(f"single-track: presets/main-agent/preset.json still references `{banned}`")


def _resolve_local_ref(ref: str, root_schema: dict) -> object | None:
    if not ref.startswith("#/"):
        return None
    cur: object = root_schema
    for raw_part in ref[2:].split("/"):
        part = raw_part.replace("~1", "/").replace("~0", "~")
        if isinstance(cur, dict) and part in cur:
            cur = cur[part]
        else:
            return None
    return cur


def _schema_allows_null(
    schema: object,
    root_schema: dict,
    seen_refs: frozenset[str] = frozenset(),
) -> bool:
    if not isinstance(schema, dict):
        return False
    ref = schema.get("$ref")
    if isinstance(ref, str) and ref not in seen_refs:
        target = _resolve_local_ref(ref, root_schema)
        if target is not None and _schema_allows_null(
            target, root_schema, seen_refs | {ref}
        ):
            return True
    schema_type = schema.get("type")
    if schema_type == "null" or (
        isinstance(schema_type, list) and "null" in schema_type
    ):
        return True
    if "const" in schema and schema["const"] is None:
        return True
    enum = schema.get("enum")
    if isinstance(enum, list) and any(item is None for item in enum):
        return True
    for combinator in ("anyOf", "oneOf"):
        branches = schema.get(combinator)
        if isinstance(branches, list) and any(
            _schema_allows_null(branch, root_schema, seen_refs)
            for branch in branches
        ):
            return True
    all_of = schema.get("allOf")
    if isinstance(all_of, list) and all_of and all(
        _schema_allows_null(branch, root_schema, seen_refs)
        for branch in all_of
    ):
        return True
    return False


def _scan_schema_for_required_nullable(
    node: object,
    root_schema: dict,
    owner: str,
    prefix: str,
    problems: list[str],
    inherited_props: dict[str, object] | None = None,
) -> None:
    if isinstance(node, list):
        for idx, item in enumerate(node):
            _scan_schema_for_required_nullable(
                item, root_schema, owner, f"{prefix}[{idx}]", problems
            )
        return
    if not isinstance(node, dict):
        return

    raw_props = node.get("properties")
    local_props: dict[str, object] = (
        {str(k): v for k, v in raw_props.items()}
        if isinstance(raw_props, dict)
        else {}
    )
    effective_props: dict[str, object] = dict(inherited_props or {})
    effective_props.update(local_props)

    all_of = node.get("allOf")
    if isinstance(all_of, list):
        for branch in all_of:
            if (
                isinstance(branch, dict)
                and "if" not in branch
                and isinstance(branch.get("properties"), dict)
            ):
                for prop_name, prop_schema in branch["properties"].items():
                    effective_props.setdefault(str(prop_name), prop_schema)

    required = node.get("required")
    if isinstance(required, list) and effective_props:
        for field in required:
            if isinstance(field, str) and field in effective_props:
                if _schema_allows_null(effective_props[field], root_schema):
                    full_name = f"{prefix}.{field}" if prefix else field
                    problems.append(
                        f"tool-schema: {owner} property `{full_name}` is both `required` and nullable "
                        f"(make optional fields non-required instead of required+null)"
                    )

    for prop_name, prop_schema in local_props.items():
        full_name = f"{prefix}.{prop_name}" if prefix else prop_name
        _scan_schema_for_required_nullable(
            prop_schema, root_schema, owner, full_name, problems
        )

    for container_key in ("$defs", "definitions"):
        defs = node.get(container_key)
        if isinstance(defs, dict):
            for def_name, def_schema in defs.items():
                _scan_schema_for_required_nullable(
                    def_schema, root_schema, owner, f"{prefix}#{def_name}", problems
                )

    for combinator in ("oneOf", "anyOf", "allOf"):
        variants = node.get(combinator)
        if isinstance(variants, list):
            for idx, variant in enumerate(variants):
                _scan_schema_for_required_nullable(
                    variant,
                    root_schema,
                    owner,
                    f"{prefix}[{combinator}:{idx}]",
                    problems,
                    inherited_props=effective_props,
                )

    for branch_key in ("then", "else"):
        branch = node.get(branch_key)
        if isinstance(branch, dict):
            _scan_schema_for_required_nullable(
                branch,
                root_schema,
                owner,
                f"{prefix}[{branch_key}]",
                problems,
                inherited_props=effective_props,
            )

    if "items" in node:
        _scan_schema_for_required_nullable(
            node["items"], root_schema, owner, f"{prefix}[]", problems
        )
    if isinstance(node.get("prefixItems"), list):
        for idx, item in enumerate(node["prefixItems"]):
            _scan_schema_for_required_nullable(
                item, root_schema, owner, f"{prefix}[{idx}]", problems
            )
    if isinstance(node.get("additionalProperties"), dict):
        _scan_schema_for_required_nullable(
            node["additionalProperties"], root_schema, owner, f"{prefix}.*", problems
        )


def _iter_input_schemas(
    node: object, path: str = ""
) -> list[tuple[str, str | None, dict]]:
    found: list[tuple[str, str | None, dict]] = []
    if isinstance(node, dict):
        tool_name = node.get("name") if isinstance(node.get("name"), str) else None
        for key, value in node.items():
            child_path = f"{path}.{key}" if path else str(key)
            if key == "input_schema" and isinstance(value, dict):
                found.append((child_path, tool_name, value))
                continue
            found.extend(_iter_input_schemas(value, child_path))
    elif isinstance(node, list):
        for idx, item in enumerate(node):
            found.extend(_iter_input_schemas(item, f"{path}[{idx}]"))
    return found


def verify_no_required_nullable_tool_inputs(
    root: Path, contract: dict, problems: list[str]
) -> int:
    """Gate 5: Forbid `required` + nullable parameters in all LLM tool `input_schema`s."""
    scanned = 0
    for entry in contract.get("operations", []):
        schema = entry.get("input_schema")
        if isinstance(schema, dict):
            op = str(entry.get("operation", "<unknown>"))
            _scan_schema_for_required_nullable(
                schema, schema, f"operation `{op}`", "", problems
            )
            scanned += 1

    for base_rel, filename in TOOL_SCHEMA_SCAN_GLOBS:
        base_dir = root / base_rel
        if not base_dir.is_dir():
            continue
        for path in sorted(base_dir.rglob(filename)):
            rel = path.relative_to(root).as_posix()
            try:
                doc = json.loads(path.read_text(encoding="utf-8"))
            except (OSError, ValueError) as exc:
                problems.append(f"tool-schema: `{rel}` invalid JSON: {exc}")
                continue
            for schema_path, tool_name, schema in _iter_input_schemas(doc):
                owner = (
                    f"`{rel}:{schema_path}` ({tool_name})"
                    if tool_name
                    else f"`{rel}:{schema_path}`"
                )
                _scan_schema_for_required_nullable(
                    schema, schema, owner, "", problems
                )
                scanned += 1
    return scanned


def _count_workspace_crates(root: Path) -> int:
    cargo_toml = root / "Cargo.toml"
    if cargo_toml.is_file():
        try:
            manifest = tomllib.loads(cargo_toml.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return EXPECTED_WORKSPACE_CRATES
        members = manifest.get("workspace", {}).get("members")
        if isinstance(members, list) and members:
            return len(members)
    return EXPECTED_WORKSPACE_CRATES


def _extract_markdown_links(text: str) -> list[tuple[int, str]]:
    """Extract `(line_no, raw_destination)` pairs from Markdown outside fenced/inline code."""
    links: list[tuple[int, str]] = []
    fence_char: str | None = None
    fence_len = 0
    for lineno, line in enumerate(text.splitlines(), start=1):
        fence_m = FENCE_OPEN_RE.match(line)
        if fence_m:
            marker = fence_m.group(1)
            if fence_char is None:
                fence_char = marker[0]
                fence_len = len(marker)
                continue
            if marker[0] == fence_char and len(marker) >= fence_len and line[fence_m.end() :].strip() == "":
                fence_char = None
                fence_len = 0
                continue
        if fence_char is not None:
            continue
        for m in MD_LINK_OR_CODE_RE.finditer(line):
            raw_dest = m.group(1)
            if raw_dest is None:
                continue
            dest = raw_dest.strip()
            if not dest:
                continue
            if dest.startswith("<") and ">" in dest:
                dest = dest[1 : dest.index(">")].strip()
            else:
                dest = dest.split()[0]
            if dest:
                links.append((lineno, dest))
    return links


def _collect_active_entry_docs(root: Path) -> list[Path]:
    docs: list[Path] = []
    seen: set[Path] = set()
    for rel in ACTIVE_ENTRY_DOCS:
        candidate = root / rel
        if candidate.is_file() and candidate not in seen:
            docs.append(candidate)
            seen.add(candidate)
    manual_dir = root / ACTIVE_MANUAL_DIR
    if manual_dir.is_dir():
        for candidate in sorted(manual_dir.glob("*.md")):
            if candidate.is_file() and candidate not in seen:
                docs.append(candidate)
                seen.add(candidate)
    return docs


def verify_active_docs_contract_consistency(
    root: Path,
    contract: dict,
    problems: list[str],
    require_core_docs: bool = True,
) -> dict:
    """Gate 6: Verify active entry docs match the live `nofy.kernel` contract and have 0 broken links."""
    active_docs = _collect_active_entry_docs(root)
    if require_core_docs:
        for rel in CORE_ENTRY_DOCS:
            if not (root / rel).is_file():
                problems.append(f"docs-gate: missing required core entry doc `{rel}`")

    ops = contract.get("operations", [])
    live_protocol = str(contract.get("protocol") or EXPECTED_PROTOCOL)
    live_sdk_ops = len(ops) if isinstance(ops, list) and ops else EXPECTED_SDK_OPS
    live_mcp_tools = (
        sum(1 for o in ops if isinstance(o, dict) and o.get("mcp_tool") is not None)
        if isinstance(ops, list) and ops
        else EXPECTED_MCP_TOOLS
    )
    live_crates = _count_workspace_crates(root)

    root_resolved = root.resolve()
    links_checked = 0

    for doc_path in active_docs:
        rel = doc_path.relative_to(root).as_posix()
        try:
            text = doc_path.read_text(encoding="utf-8")
        except OSError as exc:
            problems.append(f"docs-gate: failed to read `{rel}`: {exc}")
            continue

        # 1. Forbid retired commands and stale contract identifiers.
        lines = text.splitlines()
        for token in FORBIDDEN_ACTIVE_DOC_TOKENS:
            for lineno, line in enumerate(lines, start=1):
                if token in line:
                    problems.append(
                        f"docs-gate: `{rel}:{lineno}` contains retired command/identifier `{token}`"
                    )

        # 2. Verify core entry docs reflect live contract protocol and cardinalities.
        if rel in CORE_ENTRY_DOCS:
            if not re.search(re.escape(live_protocol) + r"(?![/\w-])", text):
                problems.append(
                    f"docs-gate: core entry doc `{rel}` missing live protocol `{live_protocol}`"
                )
            for label, expected_num in (
                ("SDK ops count", live_sdk_ops),
                ("MCP tools count", live_mcp_tools),
                ("workspace crates count", live_crates),
            ):
                if not re.search(rf"(?<!\d){expected_num}(?!\d)", text):
                    problems.append(
                        f"docs-gate: core entry doc `{rel}` missing live {label} `{expected_num}`"
                    )

        # 3. Verify all relative Markdown links resolve to existing files inside the repository.
        for lineno, dest in _extract_markdown_links(text):
            if dest.startswith("#") or URI_SCHEME_RE.match(dest):
                continue
            target_part = dest.split("#", 1)[0].split("?", 1)[0].strip()
            if not target_part:
                continue
            links_checked += 1
            unquoted = unquote(target_part)
            resolved = (doc_path.parent / unquoted).resolve()
            try:
                resolved.relative_to(root_resolved)
            except ValueError:
                problems.append(
                    f"docs-gate: `{rel}:{lineno}` relative link `{dest}` escapes repository root"
                )
                continue
            if not resolved.exists():
                problems.append(
                    f"docs-gate: `{rel}:{lineno}` broken relative link `{dest}`"
                )

    return {
        "active_docs_scanned": len(active_docs),
        "active_doc_links_checked": links_checked,
    }


def verify_all(root: Path = ROOT, use_cli: bool = True) -> tuple[list[str], dict]:
    problems: list[str] = []
    contract = None
    cli_err = None
    if use_cli:
        contract, cli_err = export_contract_via_cli(root)
    if contract is None:
        if cli_err is not None:
            problems.append(f"contract-export: {cli_err}")
        contract = parse_contract_from_rust_source(root)
    if contract is None:
        problems.append("contract-export: unable to load nofy.kernel contract from CLI or source")
        return problems, {}

    if contract.get("protocol") != EXPECTED_PROTOCOL:
        problems.append(
            f"contract-meta: protocol must be `{EXPECTED_PROTOCOL}` (got {contract.get('protocol')!r})"
        )
    if contract.get("contract_revision") != EXPECTED_CONTRACT_REVISION:
        problems.append(
            f"contract-meta: contract_revision must be `{EXPECTED_CONTRACT_REVISION}` (got {contract.get('contract_revision')!r})"
        )

    ops = contract.get("operations", [])
    mcp_tools = [o for o in ops if o.get("mcp_tool") is not None]
    streams = contract.get("streams") or contract.get("sse_streams") or []
    if use_cli and (root / "crates/nofy-protocol/src/operations.rs").is_file():
        if len(ops) != EXPECTED_SDK_OPS:
            problems.append(f"contract-count: expected {EXPECTED_SDK_OPS} SDK ops, got {len(ops)}")
        if len(mcp_tools) != EXPECTED_MCP_TOOLS:
            problems.append(f"contract-count: expected {EXPECTED_MCP_TOOLS} MCP tools, got {len(mcp_tools)}")
        if len(streams) != EXPECTED_SSE_STREAMS:
            problems.append(f"contract-count: expected {EXPECTED_SSE_STREAMS} SSE streams, got {len(streams)}")

    route_summary = verify_route_bijection(root, contract, problems)
    err_count = verify_error_codes(root, contract, problems)
    mcp_metrics = verify_mcp_budget(root, contract, problems, require_live_metrics=use_cli and cli_err is None)
    verify_single_track(root, contract, problems)
    tool_input_schemas = verify_no_required_nullable_tool_inputs(root, contract, problems)
    docs_summary = verify_active_docs_contract_consistency(
        root, contract, problems, require_core_docs=use_cli
    )

    summary = {
        "protocol": contract.get("protocol"),
        "contract_revision": contract.get("contract_revision"),
        "operations": len(ops),
        "mcp_tools": len(mcp_tools),
        "streams": len(streams),
        "error_codes": err_count,
        "tool_input_schemas": tool_input_schemas,
        "mcp_metrics": mcp_metrics,
        **route_summary,
        **docs_summary,
    }
    return problems, summary


def main() -> int:
    problems, summary = verify_all(ROOT, use_cli=True)
    if problems:
        for problem in problems:
            print(f"verify-contract: {problem}", file=sys.stderr)
        return 1
    metrics_str = ""
    if summary.get("mcp_metrics"):
        parts = [
            f"{k}={v['tools']}t/{v['bytes']}B"
            for k, v in summary["mcp_metrics"].items()
            if k in ("run", "build", "full")
        ]
        metrics_str = f", mcp[{', '.join(parts)}]"
    print(
        f"contract ok: {summary['operations']} SDK ops / {summary['mcp_tools']} MCP tools, "
        f"{summary['streams']} SSE streams, {summary['mounted_routes']} mounted routes, "
        f"{summary['error_codes']} error codes, {summary['tool_input_schemas']} tool input schemas, "
        f"{summary['active_docs_scanned']} active docs ({summary['active_doc_links_checked']} links){metrics_str}"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
