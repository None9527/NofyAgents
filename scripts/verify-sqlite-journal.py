#!/usr/bin/env python3
"""Zero-tolerance static gate ensuring production SQLite opens route through `nofy-sqlite-journal`.

Direct `rusqlite::Connection::open*` calls and hardcoded `JournalMode::Wal.open`
/ `JournalMode::Wal.apply` bypass network-filesystem detection (risking WAL
`-shm` mmap SIGBUS on NFS/FUSE/SMB) and/or skip `busy_timeout` initialization.

Scans production Rust sources under `crates/*/src/**/*.rs`, skipping:
- `crates/nofy-sqlite-journal/` itself (the sanctioned abstraction)
- test-only modules (`tests.rs`, `*_tests.rs`, `.../tests/...`)
- comments, string/char literals, and `#[cfg(test)]` items

Usage: python3 scripts/verify-sqlite-journal.py
"""
from __future__ import annotations

import pathlib
import re
import sys

_SCRIPTS_DIR = str(pathlib.Path(__file__).resolve().parent)
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

import _rust_scan

ROOT = pathlib.Path(__file__).resolve().parents[1]

PATTERNS: dict[str, tuple[re.Pattern[str], str]] = {
    "raw_open": (
        re.compile(r"\b(?:rusqlite\s*::\s*)?Connection\s*::\s*open\w*\s*\("),
        "use `nofy_sqlite_journal::JournalMode::for_db_path(path).open(...)` / `.open_exact(...)` / `.open_readonly_exact(...)`",
    ),
    "hardcoded_wal": (
        re.compile(
            r"\bJournalMode\s*::\s*Wal\s*\.\s*"
            r"(?:open|open_exact|open_exact_existing|open_readonly|open_readonly_until|open_readonly_exact|apply|apply_with_retry|apply_with_retry_until)\s*\("
        ),
        "use `JournalMode::for_db_path(path)` instead of hardcoding `JournalMode::Wal`",
    ),
}


def is_skipped_path(path: pathlib.Path, root: pathlib.Path = ROOT) -> bool:
    rel = path.relative_to(root)
    parts = rel.parts
    if len(parts) < 3 or parts[0] != "crates":
        return True
    if parts[1] == "nofy-sqlite-journal":
        return True
    if "target" in parts or "tests" in parts:
        return True
    if path.name == "tests.rs" or path.name.endswith("_tests.rs"):
        return True
    return False


def scan(root: pathlib.Path = ROOT) -> dict[str, dict[str, list[tuple[int, str]]]]:
    hits: dict[str, dict[str, list[tuple[int, str]]]] = {name: {} for name in PATTERNS}

    for path in _rust_scan.iter_crate_rs_files(root, src_only=True):
        if is_skipped_path(path, root):
            continue
        rel = path.relative_to(root).as_posix()
        raw = path.read_text(encoding="utf-8")
        lines = raw.splitlines()
        cleaned = _rust_scan.strip_cfg_test_items(
            _rust_scan.strip_comments_and_literals(raw)
        )

        for kind, (pattern, _) in PATTERNS.items():
            matches = list(pattern.finditer(cleaned))
            if matches:
                file_hits = []
                for m in matches:
                    ln = _rust_scan.line_number(cleaned, m.start())
                    snippet = lines[ln - 1].strip() if ln <= len(lines) else ""
                    file_hits.append((ln, snippet))
                hits[kind][rel] = file_hits

    return hits


def main() -> None:
    hits = scan(ROOT)
    failures: list[str] = []
    notes: list[str] = []

    for kind, (_, advice) in PATTERNS.items():
        found_map = hits[kind]
        total_found = sum(len(v) for v in found_map.values())
        for rel, locations in sorted(found_map.items()):
            failures.append(f"[{kind}] {rel}: {len(locations)} found ({advice})")
            for ln, snippet in locations:
                print(f"  [{kind}] {rel}:{ln}: {snippet}", file=sys.stderr)
        notes.append(f"{kind}: {total_found} in {len(found_map)} files")

    if failures:
        for msg in failures:
            print(f"ERROR: {msg}", file=sys.stderr)
        raise SystemExit(1)

    print("sqlite journal gate passed -- " + "; ".join(notes))


if __name__ == "__main__":
    main()
