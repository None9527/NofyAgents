#!/usr/bin/env python3
"""Verify internal consistency of the single-source operation contract catalog.

`crates/nofy-agent-client/contracts/operations.json` (with its sibling
`contracts.schema.json`) is the sole source of truth for the operation catalog
and error vocabulary. This gate checks that:

1. Every operation has a non-empty unique `operation` ID, and every exposed
   `mcp_tool` name is non-empty and unique.
2. Every `error_codes` entry has a unique `code`, valid `origin`
   (`kernel` / `adapter` / `both`), consistent `http_status` presence
   (non-empty iff `origin != "adapter"`), integer `exit_code`, boolean
   `retryable`, and non-empty `meaning`.
3. `contracts.schema.json` parses as valid JSON.
4. Retired byte-copy mirrors under `docs/manual/` do not return.
"""
from __future__ import annotations

import json
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parents[1]
CATALOG_REL = "crates/nofy-agent-client/contracts/operations.json"
SCHEMA_REL = "crates/nofy-agent-client/contracts/contracts.schema.json"
RETIRED_MIRRORS = (
    "docs/manual/operations.json",
    "docs/manual/contracts.schema.json",
)
VALID_ORIGINS = ("kernel", "adapter", "both")


def verify_catalog(catalog_path: pathlib.Path, problems: list[str]) -> dict[str, object]:
    try:
        catalog = json.loads(catalog_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        problems.append(f"{catalog_path}: failed to load JSON: {exc}")
        return {}

    if not isinstance(catalog, dict):
        problems.append(f"{catalog_path}: top-level value must be an object")
        return {}

    operations = catalog.get("operations")
    if not isinstance(operations, list) or not operations:
        problems.append("operations: must be a non-empty list")
        operations = []

    seen_ops: set[str] = set()
    seen_mcp: set[str] = set()
    for idx, entry in enumerate(operations):
        if not isinstance(entry, dict):
            problems.append(f"operations[{idx}]: entry must be an object")
            continue
        op_name = entry.get("operation")
        if not isinstance(op_name, str) or not op_name.strip():
            problems.append(f"operations[{idx}]: missing non-empty `operation` name")
            continue
        if op_name in seen_ops:
            problems.append(f"operations: duplicate operation `{op_name}`")
        seen_ops.add(op_name)

        mcp_tool = entry.get("mcp_tool")
        if mcp_tool is not None:
            if not isinstance(mcp_tool, str) or not mcp_tool.strip():
                problems.append(f"operations: `{op_name}` has invalid `mcp_tool` {mcp_tool!r}")
            elif mcp_tool in seen_mcp:
                problems.append(f"operations: duplicate mcp_tool `{mcp_tool}`")
            else:
                seen_mcp.add(mcp_tool)

    error_codes = catalog.get("error_codes")
    if not isinstance(error_codes, list) or not error_codes:
        problems.append("error_codes: must be a non-empty list")
        error_codes = []

    seen_codes: set[str] = set()
    for idx, entry in enumerate(error_codes):
        if not isinstance(entry, dict):
            problems.append(f"error_codes[{idx}]: entry must be an object")
            continue
        code = entry.get("code")
        if not isinstance(code, str) or not code.strip():
            problems.append(f"error_codes[{idx}]: missing non-empty `code`")
            continue
        if code in seen_codes:
            problems.append(f"error_codes: `{code}` is listed twice")
        seen_codes.add(code)

        origin = entry.get("origin")
        if origin not in VALID_ORIGINS:
            problems.append(f"error_codes: `{code}` has invalid origin {origin!r}")
            continue

        http_status = entry.get("http_status")
        if not isinstance(http_status, list) or any(
            isinstance(status, bool) or not isinstance(status, int) for status in http_status
        ):
            problems.append(f"error_codes: `{code}` http_status must be a list of integers")
        else:
            has_status = bool(http_status)
            if has_status != (origin != "adapter"):
                problems.append(
                    f"error_codes: `{code}` ({origin}) "
                    f"{'has no' if not has_status else 'must not have an'} HTTP status"
                )

        exit_code = entry.get("exit_code")
        if isinstance(exit_code, bool) or not isinstance(exit_code, int):
            problems.append(f"error_codes: `{code}` exit_code must be an integer")

        if not isinstance(entry.get("retryable"), bool):
            problems.append(f"error_codes: `{code}` retryable must be a boolean")

        meaning = entry.get("meaning")
        if not isinstance(meaning, str) or not meaning.strip():
            problems.append(f"error_codes: `{code}` has no meaning")

    return {
        "revision": str(catalog.get("contract_revision", "")),
        "operations": len(seen_ops),
        "mcp_tools": len(seen_mcp),
        "error_codes": len(seen_codes),
    }


def verify_all(root: pathlib.Path = ROOT) -> tuple[list[str], dict[str, object]]:
    problems: list[str] = []

    for rel in RETIRED_MIRRORS:
        mirror = root / rel
        if mirror.exists() or mirror.is_symlink():
            problems.append(
                f"{rel}: retired contract mirror copy must not exist; link to `{CATALOG_REL}` / `{SCHEMA_REL}` directly"
            )

    schema_path = root / SCHEMA_REL
    try:
        schema = json.loads(schema_path.read_text(encoding="utf-8"))
        if not isinstance(schema, dict):
            problems.append(f"{SCHEMA_REL}: top-level value must be an object")
    except (OSError, ValueError) as exc:
        problems.append(f"{SCHEMA_REL}: failed to load JSON: {exc}")

    summary = verify_catalog(root / CATALOG_REL, problems)
    return problems, summary


def main() -> None:
    problems, summary = verify_all(ROOT)
    if problems:
        print("\n".join(problems), file=sys.stderr)
        raise SystemExit("contract catalog check failed")
    print(
        f"contract catalog ok: revision {summary['revision']}, "
        f"{summary['operations']} unique operations, "
        f"{summary['mcp_tools']} unique MCP tools, "
        f"{summary['error_codes']} error codes"
    )


if __name__ == "__main__":
    main()
