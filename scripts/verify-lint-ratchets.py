#!/usr/bin/env python3
"""Per-crate ratchets on lints that mark a proof obligation in production code.

Only library and binary targets are linted, so `#[cfg(test)]` code is excluded by
construction. For each clippy class the baseline records today's count per crate:
a crate may not gain a site, and fixing one lets you lower the baseline. When a
site really must be added, rerun with `--update` in the same change so the
increase is visible in review.

  panic             `unwrap`, `expect`, `unreachable!`, `panic!`, `todo!`,
                    `unimplemented!`. With `panic = "abort"`, a panic reachable
                    from external input restarts the whole kernel.
  unsafe            an `unsafe` block without a `// SAFETY:` comment.
  indexing_slicing  raw `slice[i]`, `slice[a..b]`, `map[key]`, or `val["k"]`
                    indexing in production code. Use `.get(...)` or safe
                    iteration and return a structured error.

In addition, two zero-tolerance static checks scan production `.rs` files (using
`_rust_scan` to strip comments, literals, and `#[cfg(test)]` items) and cannot
be baselined:

  into_inner        swallowing poisoned mutex/rwlock guards via `unwrap_or_else`
                    / `PoisonError::into_inner` / `Err(e) => e.into_inner()`.
  allow_bypass      silencing any guarded clippy lint via `#[allow(...)]`,
                    `#![allow(...)]`, `#[expect(...)]`, or `#[cfg_attr(...)]`
                    in production code.

Usage: verify-lint-ratchets.py [--update]
"""
from __future__ import annotations

import collections
import json
import pathlib
import re
import subprocess
import sys

_SCRIPTS_DIR = str(pathlib.Path(__file__).resolve().parent)
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

import _rust_scan

ROOT = pathlib.Path(__file__).resolve().parents[1]
BASELINE = ROOT / "scripts" / "lint-ratchets.baseline.json"
CLASSES = {
    "panic": {
        "lints": [
            "clippy::unwrap_used",
            "clippy::expect_used",
            "clippy::unreachable",
            "clippy::panic",
            "clippy::todo",
            "clippy::unimplemented",
        ],
        "advice": (
            "with panic=abort a panic restarts the kernel. Return a structured error "
            "instead of panicking."
        ),
    },
    "unsafe": {
        "lints": ["clippy::undocumented_unsafe_blocks"],
        "advice": (
            "add a `// SAFETY:` comment directly above the block saying which "
            "condition makes it sound."
        ),
    },
    "indexing_slicing": {
        "lints": ["clippy::indexing_slicing"],
        "advice": (
            "replace raw indexing/slicing with `.get(...)`, pattern matching, or "
            "iterators and return a structured error."
        ),
    },
}
LINT_TO_CLASS = {lint: name for name, c in CLASSES.items() for lint in c["lints"]}

STATIC_ADVICE = {
    "into_inner": (
        "do not swallow poisoned lock guards with `into_inner()`; propagate a "
        "structured error with `.map_err(...)` instead."
    ),
    "allow_bypass": (
        "do not silence guarded clippy lints in production code via `#[allow(...)]` "
        "or `#[expect(...)]`; fix the underlying site."
    ),
}

GUARDED_CLIPPY_LINTS = (
    "unwrap_used",
    "expect_used",
    "panic",
    "unreachable",
    "todo",
    "unimplemented",
    "indexing_slicing",
    "undocumented_unsafe_blocks",
    "restriction",
)

INTO_INNER_PATTERNS = (
    re.compile(
        r"\.\s*(?:unwrap_or_else|or_else|map_or_else)\s*\("
        r"(?:[^;]*?)\binto_inner\s*\(\s*\)",
        re.DOTALL,
    ),
    re.compile(r"\bPoisonError\s*::\s*into_inner\b"),
    re.compile(
        r"\bErr\s*\(\s*(?:mut\s+)?([A-Za-z_]\w*)\s*\)\s*=>\s*(?:\{\s*)?\1\s*\.\s*into_inner\s*\(\s*\)",
        re.DOTALL,
    ),
)

ATTR_START_RE = re.compile(r"#\s*!?\s*\[")
ALLOW_OR_EXPECT_RE = re.compile(r"\b(?:allow|expect)\s*\(")
GUARDED_LINT_RE = re.compile(
    r"\bclippy\s*::\s*(?:" + "|".join(GUARDED_CLIPPY_LINTS) + r")\b"
)


def is_skipped_static_path(path: pathlib.Path, root: pathlib.Path = ROOT) -> bool:
    rel = path.relative_to(root)
    parts = rel.parts
    if len(parts) < 3 or parts[0] != "crates":
        return True
    if "target" in parts or "tests" in parts:
        return True
    if path.name == "tests.rs" or path.name.endswith("_tests.rs"):
        return True
    return False


def _crate_of_rel(rel_posix: str) -> str:
    parts = pathlib.PurePosixPath(rel_posix).parts
    return parts[1] if len(parts) > 1 and parts[0] == "crates" else parts[0]


def _iter_attributes(text: str):
    """Yield `(start, attr_body)` for every `#![...]` or `#[...]` attribute."""
    n = len(text)
    for match in ATTR_START_RE.finditer(text):
        open_bracket = match.end() - 1
        depth = 1
        idx = open_bracket + 1
        while idx < n and depth > 0:
            ch = text[idx]
            if ch == "[":
                depth += 1
            elif ch == "]":
                depth -= 1
            idx += 1
        if depth == 0:
            yield match.start(), text[open_bracket + 1 : idx - 1]


def scan_static(
    root: pathlib.Path = ROOT,
) -> tuple[dict[str, dict[str, int]], dict[str, dict[str, list[str]]]]:
    """Scan production `.rs` files for zero-tolerance `into_inner` and `allow_bypass` sites."""
    counts = {name: collections.Counter() for name in STATIC_ADVICE}
    where = {name: collections.defaultdict(list) for name in STATIC_ADVICE}

    for path in _rust_scan.iter_crate_rs_files(root, src_only=True):
        if is_skipped_static_path(path, root):
            continue
        rel = path.relative_to(root).as_posix()
        crate = _crate_of_rel(rel)
        raw = path.read_text(encoding="utf-8")
        lines = raw.splitlines()
        cleaned = _rust_scan.strip_cfg_test_items(
            _rust_scan.strip_comments_and_literals(raw)
        )

        into_inner_lines: set[int] = set()
        for pattern in INTO_INNER_PATTERNS:
            for match in pattern.finditer(cleaned):
                ln = _rust_scan.line_number(cleaned, match.start())
                if ln not in into_inner_lines:
                    into_inner_lines.add(ln)
                    snippet = lines[ln - 1].strip() if ln <= len(lines) else ""
                    counts["into_inner"][crate] += 1
                    where["into_inner"][crate].append(f"{rel}:{ln} {snippet}")

        bypass_lines: set[int] = set()
        for start, body in _iter_attributes(cleaned):
            if ALLOW_OR_EXPECT_RE.search(body) and GUARDED_LINT_RE.search(body):
                ln = _rust_scan.line_number(cleaned, start)
                if ln not in bypass_lines:
                    bypass_lines.add(ln)
                    snippet = lines[ln - 1].strip() if ln <= len(lines) else ""
                    counts["allow_bypass"][crate] += 1
                    where["allow_bypass"][crate].append(f"{rel}:{ln} {snippet}")

    return {name: dict(sorted(c.items())) for name, c in counts.items()}, where


def scan():
    command = [
        "cargo",
        "clippy",
        "--locked",
        "--offline",
        "--keep-going",
        "--workspace",
        "--all-features",
        "--lib",
        "--bins",
        "--message-format=json",
        "--",
        "-A",
        "clippy::all",
    ]
    for lint in LINT_TO_CLASS:
        command += ["-W", lint]
    result = subprocess.run(command, cwd=ROOT, text=True, capture_output=True)
    if result.returncode:
        sys.stderr.write(result.stderr)
        raise SystemExit(result.returncode)
    sites = set()
    for line in result.stdout.splitlines():
        try:
            message = json.loads(line)
        except ValueError:
            continue
        if message.get("reason") != "compiler-message":
            continue
        body = message["message"]
        code = (body.get("code") or {}).get("code")
        spans = [s for s in body.get("spans", []) if s.get("is_primary")]
        if code in LINT_TO_CLASS and spans:
            sites.add((spans[0]["file_name"], spans[0]["line_start"], code))
    counts = {name: collections.Counter() for name in CLASSES}
    where = {name: collections.defaultdict(list) for name in CLASSES}
    for file_name, line, code in sorted(sites):
        crate = _crate_of_rel(file_name)
        name = LINT_TO_CLASS[code]
        counts[name][crate] += 1
        where[name][crate].append(f"{file_name}:{line} {code.split('::')[1]}")
    return {name: dict(sorted(c.items())) for name, c in counts.items()}, where


def main():
    current, where = scan()
    static_counts, static_where = scan_static(ROOT)

    static_failed = []
    for name in STATIC_ADVICE:
        for crate, count in static_counts[name].items():
            if count > 0:
                static_failed.append(name)
                print(f"[{name}] {crate}: {count} forbidden site(s)", file=sys.stderr)
                for site in static_where[name][crate]:
                    print(f"  {site}", file=sys.stderr)

    if "--update" in sys.argv[1:]:
        if static_failed:
            raise SystemExit(
                "; ".join(
                    f"[{n}] {STATIC_ADVICE[n]}" for n in sorted(set(static_failed))
                )
            )
        BASELINE.write_text(json.dumps(current, indent=2) + "\n")
        summary = ", ".join(
            [f"{n}: {sum(c.values())}" for n, c in current.items()]
            + [f"{n}: {sum(static_counts[n].values())}" for n in STATIC_ADVICE]
        )
        print(f"baseline written ({summary})")
        return

    baseline = json.loads(BASELINE.read_text()) if BASELINE.exists() else {}
    failed = list(static_failed)
    notes = []
    for name in CLASSES:
        old = baseline.get(name, {})
        now = current[name]
        for crate, count in now.items():
            if count > old.get(crate, 0):
                failed.append(name)
                print(f"[{name}] {crate}: {old.get(crate, 0)} -> {count}", file=sys.stderr)
                for site in where[name][crate]:
                    print(f"  {site}", file=sys.stderr)
        fewer = sum(max(0, n - now.get(c, 0)) for c, n in old.items())
        total = f"{name}: {sum(now.values())} in {len(now)} crates"
        notes.append(
            total + (f" ({fewer} fewer, lower the baseline with --update)" if fewer else "")
        )
    for name in STATIC_ADVICE:
        now = static_counts[name]
        notes.append(f"{name}: {sum(now.values())} in {len(now)} crates")
    if failed:
        advice = {**{k: v["advice"] for k, v in CLASSES.items()}, **STATIC_ADVICE}
        raise SystemExit("; ".join(f"[{n}] {advice[n]}" for n in sorted(set(failed))))
    print("lint ratchets, none added -- " + "; ".join(notes))


if __name__ == "__main__":
    main()
