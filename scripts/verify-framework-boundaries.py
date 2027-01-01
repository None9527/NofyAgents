#!/usr/bin/env python3
"""Bidirectional workspace dependency ratchet, external heavy-dep firewall, and anti-monolith bans.

Enforces three architectural invariants across the Nofy workspace:
1. Complete workspace internal-dependency whitelist closure (`normal`, `normal,build`,
   and `--all-features`): every workspace member in root `Cargo.toml` must be registered
   in `ALLOWED_INTERNAL_CLOSURE` (fail closed), and `nofy-test-support` must never enter
   any other crate's `normal`/`build` closure.
2. External heavy-dependency firewall:
   - `nofy-protocol` is zero-IO (`serde`, `serde_json`, `schemars` + proc-macro support only).
   - `nofy-agent-host` forbids direct `{git2, libgit2-sys, minijinja, rmcp, landlock, libc, clap}`
     and transitive `{git2, libgit2-sys, rmcp, clap}`.
   - `nofy-agent-runtime` forbids transitive `{axum, reqwest, git2, libgit2-sys, minijinja, rmcp, landlock, rhai, nofy-rhai-guard}`.
   - Default-feature `nofy-agent-executors`, `nofy-agent-modules`, and `nofy-agent-host` forbid transitive `{rhai, nofy-rhai-guard}`; `--no-default-features` `nofy-server` forbids transitive `{rhai, nofy-rhai-guard, nofy-memory}`.
   - `nofy-sandbox` forbids transitive `{rusqlite, libsqlite3-sys, reqwest, axum}`.
   - `nofy-memory` forbids transitive `{axum, nofy-agent-host}`.
3. Anti-monolith source & packaging bans:
   - `crates/nofy-agent-host` is lib-only (no `src/main.rs`, no `src/bin/`, no `[[bin]]`,
     no `default-run`, no `feature-authoring`, and no retired monolith/evolution modules).
   - No cross-crate `include_str!`/`include_bytes!`/`#[path = ...]` path smuggling in
     production Rust sources (`crates/*/src/**/*.rs`).
   - No product/UI/monolith string literals inside `crates/nofy-agent-host/src/` or
     `crates/nofy-agent-runtime/src/` production code.
"""
from __future__ import annotations

import os
import pathlib
import re
import subprocess
import sys
import tomllib

_SCRIPTS_DIR = str(pathlib.Path(__file__).resolve().parent)
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

import _rust_scan

ROOT = pathlib.Path(__file__).resolve().parents[1]

# Every workspace member in root Cargo.toml MUST appear here; unregistered crates fail closed.
ALLOWED_INTERNAL_CLOSURE: dict[str, set[str]] = {
    # Layer 0: zero-IO contracts & leaf platform primitives
    "nofy-protocol": {"nofy-protocol"},
    "nofy-tool": {"nofy-tool"},
    "nofy-fs": {"nofy-fs"},
    "nofy-isolation": {"nofy-isolation"},
    "nofy-sqlite-journal": {"nofy-sqlite-journal"},
    "nofy-tty-utils": {"nofy-tty-utils"},
    "nofy-rhai-guard": {"nofy-rhai-guard"},
    # Test-only support (banned from all other crates' normal/build closures)
    "nofy-test-support": {"nofy-test-support", "nofy-isolation"},
    # Layer 1: runtime & sandbox
    "nofy-sandbox": {"nofy-sandbox", "nofy-isolation", "nofy-fs", "nofy-tty-utils"},
    "nofy-agent-runtime": {"nofy-agent-runtime", "nofy-fs", "nofy-sqlite-journal", "nofy-tool"},
    # Layer 2: modules, executors, memory, authoring project, client, MCP
    "nofy-task-experience": {"nofy-task-experience", "nofy-agent-runtime", "nofy-fs", "nofy-tool"},
    "nofy-agent-modules": {
        "nofy-agent-modules",
        "nofy-task-experience",
        "nofy-agent-runtime",
        "nofy-rhai-guard",
        "nofy-fs",
        "nofy-tool",
    },
    "nofy-agent-executors": {
        "nofy-agent-executors",
        "nofy-agent-runtime",
        "nofy-rhai-guard",
        "nofy-fs",
        "nofy-tool",
    },
    "nofy-memory": {
        "nofy-memory",
        "nofy-task-experience",
        "nofy-agent-runtime",
        "nofy-fs",
        "nofy-sqlite-journal",
        "nofy-tool",
    },
    "nofy-agent-project": {"nofy-agent-project", "nofy-fs", "nofy-protocol"},
    "nofy-agent-client": {"nofy-agent-client", "nofy-agent-project", "nofy-fs", "nofy-protocol"},
    # Layer 3: pure microkernel library (strictly NO client/project/memory/server/cli)
    "nofy-agent-host": {
        "nofy-agent-host",
        "nofy-agent-runtime",
        "nofy-sandbox",
        "nofy-isolation",
        "nofy-agent-modules",
        "nofy-task-experience",
        "nofy-agent-executors",
        "nofy-rhai-guard",
        "nofy-protocol",
        "nofy-tool",
        "nofy-fs",
        "nofy-sqlite-journal",
        "nofy-tty-utils",
    },
    # Layer 4: evaluation/promotion gate engine, resident server (`nofyd`), & CLI (`nofy`)
    "nofy-agent-eval": {
        "nofy-agent-eval",
        "nofy-agent-host",
        "nofy-agent-runtime",
        "nofy-sandbox",
        "nofy-isolation",
        "nofy-agent-modules",
        "nofy-task-experience",
        "nofy-agent-executors",
        "nofy-rhai-guard",
        "nofy-protocol",
        "nofy-tool",
        "nofy-fs",
        "nofy-sqlite-journal",
        "nofy-tty-utils",
    },
    "nofy-server": {
        "nofy-server",
        "nofy-agent-eval",
        "nofy-agent-host",
        "nofy-agent-runtime",
        "nofy-sandbox",
        "nofy-isolation",
        "nofy-agent-modules",
        "nofy-task-experience",
        "nofy-agent-executors",
        "nofy-rhai-guard",
        "nofy-protocol",
        "nofy-tool",
        "nofy-fs",
        "nofy-sqlite-journal",
        "nofy-tty-utils",
        "nofy-memory",
        "nofy-agent-project",
    },
    "nofy-cli": {
        "nofy-cli",
        "nofy-agent-client",
        "nofy-agent-project",
        "nofy-fs",
        "nofy-protocol",
        "nofy-tty-utils",
    },
}

FORBIDDEN_RETIRED = {
    "nofy-agent",
    "nofy-auth",
    "nofy-config",
    "nofy-config-types",
    "nofy-env",
    "nofy-http",
    "nofy-agent-mcp",
    "nofy-mcp",
    "nofy-pager",
    "nofy-shell",
    "nofy-telemetry",
    "nofy-tools",
    "nofy-version",
    "nofy-workspace",
    "nofy-tools-api",
    "nofy-proto-build",
    "nofy-acp-lib",
    "nofy-workflow",
    "nofy-orchestra",
    "nofy-compaction",
    "nofy-token-estimation",
    "nofy-interjection-core",
    "nofy-packcore",
    "nofy-sampler",
    "nofy-sampling-types",
    "nofy-circuitbreaker",
    "agent-client-protocol",
    "portable-pty",
}

PROTOCOL_ALLOWED_DIRECT = {"nofy-protocol", "serde", "serde_json", "schemars"}
PROTOCOL_ALLOWED_TRANSITIVE = {
    "nofy-protocol",
    "serde",
    "serde_core",
    "serde_derive",
    "serde_derive_internals",
    "serde_json",
    "schemars",
    "schemars_derive",
    "dyn-clone",
    "ref-cast",
    "ref-cast-impl",
    "proc-macro2",
    "quote",
    "syn",
    "unicode-ident",
    "itoa",
    "memchr",
    "zmij",
}

HOST_FORBIDDEN_DIRECT = {
    "git2",
    "libgit2-sys",
    "minijinja",
    "rmcp",
    "landlock",
    "libc",
    "clap",
}
HOST_FORBIDDEN_TRANSITIVE = {
    "git2",
    "libgit2-sys",
    "rmcp",
    "clap",
}
RUNTIME_FORBIDDEN_TRANSITIVE = {
    "axum",
    "reqwest",
    "git2",
    "libgit2-sys",
    "minijinja",
    "rmcp",
    "landlock",
    "rhai",
    "nofy-rhai-guard",
}
DEFAULT_ZERO_RHAI_CRATES = (
    "nofy-agent-executors",
    "nofy-agent-modules",
    "nofy-agent-host",
)
RHAI_DEP_NAMES = {"rhai", "nofy-rhai-guard"}
MINIMAL_SERVER_FORBIDDEN_TRANSITIVE = {"rhai", "nofy-rhai-guard", "nofy-memory"}
SANDBOX_FORBIDDEN_TRANSITIVE = {
    "rusqlite",
    "libsqlite3-sys",
    "reqwest",
    "axum",
}
MEMORY_FORBIDDEN_TRANSITIVE = {
    "axum",
    "nofy-agent-host",
}
MODULES_FORBIDDEN_TRANSITIVE = {"tree-sitter-bash"}

MONOLITH_FORBIDDEN_LITERALS = (
    "omni",
    "main-agent",
    "omni-evolution",
    "dev-web",
    "--dev-web",
    "--evolution-config",
    "tool.sdk_evolution",
    "tool.sdk_feature",
    "tool.sdk_authoring",
    "tool.sdk_work",
    "resource.memory",
    "/api/v1/composer",
    "/api/v1/projects",
    "/api/v1/presets",
    "/api/v1/module-repositories",
    "/api/v1/module-packages",
    "/api/v1/source-archives",
    "/api/v1/memory",
    "/api/v1/work",
    "/api/v1/evals",
    "/api/v1/gates",
)

RETIRED_SOURCE_PATHS = (
    "crates/codegen",
    "crates/nofy-agent-modules/src/permission",
    "crates/nofy-agent-host/src/main.rs",
    "crates/nofy-agent-host/src/bin",
    "crates/nofy-agent-host/src/evolution.rs",
    "crates/nofy-agent-host/src/evolution",
    "crates/nofy-agent-host/src/feature_authoring.rs",
    "crates/nofy-agent-host/src/feature_authoring",
    "crates/nofy-agent-host/src/dev_web.rs",
    "crates/nofy-agent-host/src/api/composer.rs",
    "crates/nofy-agent-host/src/authoring.rs",
    "crates/nofy-agent-host/src/work.rs",
    "crates/nofy-agent-host/src/title_worker.rs",
    "crates/nofy-agent-host/src/api/memory.rs",
    "crates/nofy-agent-host/src/api/memory",
    "crates/nofy-agent-host/src/api/projects.rs",
    "crates/nofy-agent-host/src/api/repositories.rs",
    "crates/nofy-agent-host/src/api/repositories",
    "crates/nofy-agent-host/src/loader/memory.rs",
    "crates/nofy-agent-host/src/loader/memory",
    "crates/nofy-agent-mcp",
    "crates/nofy-server/src/extensions/work_sdk.rs",
    "crates/nofy-server/src/extensions/work_sdk",
)

INCLUDE_MACRO_RE = re.compile(r"\b(include_str|include_bytes|include)\s*!\s*([(\[{])")
ENV_MACRO_RE = re.compile(r"\b(?:option_)?env\s*!\s*([(\[{])")
PATH_ATTR_START_RE = re.compile(r"#\s*\[\s*path\s*=")
DELIM_PAIRS = {"(": ")", "[": "]", "{": "}"}


def _find_matching_delimiter(structure: str, open_idx: int) -> int:
    """Return index of matching closing delimiter for `structure[open_idx]`, or `-1`."""
    open_ch = structure[open_idx]
    close_ch = DELIM_PAIRS[open_ch]
    depth = 0
    for idx in range(open_idx, len(structure)):
        ch = structure[idx]
        if ch == open_ch:
            depth += 1
        elif ch == close_ch:
            depth -= 1
            if depth == 0:
                return idx
    return -1


def _unescape_rust_string(raw: str) -> str:
    """Decode common Rust string escapes so path/literal checks cannot be bypassed."""
    out: list[str] = []
    i = 0
    n = len(raw)
    while i < n:
        ch = raw[i]
        if ch != "\\" or i + 1 >= n:
            out.append(ch)
            i += 1
            continue
        nxt = raw[i + 1]
        if nxt == "x" and i + 3 < n:
            try:
                out.append(chr(int(raw[i + 2 : i + 4], 16)))
                i += 4
                continue
            except ValueError:
                pass
        elif nxt == "u" and i + 2 < n and raw[i + 2] == "{":
            end = raw.find("}", i + 3)
            if end > i + 3:
                try:
                    out.append(chr(int(raw[i + 3 : end].replace("_", ""), 16)))
                    i = end + 1
                    continue
                except ValueError:
                    pass
        elif nxt == "\n":
            i += 2
            while i < n and raw[i] in (" ", "\t", "\r", "\n"):
                i += 1
            continue
        simple = {"n": "\n", "r": "\r", "t": "\t", "0": "\0", "\\": "\\", '"': '"', "'": "'"}
        if nxt in simple:
            out.append(simple[nxt])
            i += 2
            continue
        out.append(nxt)
        i += 2
    return "".join(out)


def extract_rust_string_literals(code: str) -> list[tuple[int, str]]:
    """Extract `(start_offset, decoded_value)` for all normal and raw Rust string literals."""
    results: list[tuple[int, str]] = []
    n = len(code)
    i = 0
    while i < n:
        ch = code[i]
        nxt = code[i + 1] if i + 1 < n else ""
        prev = code[i - 1] if i > 0 else ""

        # Raw strings: r"...", r#"..."#, br#"..."#, cr#"..."#
        if not _rust_scan.is_ident_char(prev):
            raw_prefix = None
            if ch == "r":
                raw_prefix = 1
            elif ch in ("b", "c") and nxt == "r":
                raw_prefix = 2
            if raw_prefix is not None:
                j = i + raw_prefix
                hashes = 0
                while j < n and code[j] == "#":
                    hashes += 1
                    j += 1
                if j < n and code[j] == '"':
                    end_delim = '"' + ("#" * hashes)
                    close = code.find(end_delim, j + 1)
                    if close >= 0:
                        results.append((i, code[j + 1 : close]))
                        i = close + len(end_delim)
                        continue

        # Normal / byte / C string literals: "...", b"...", c"..."
        str_start = None
        if ch == '"':
            str_start = i + 1
        elif ch in ("b", "c") and not _rust_scan.is_ident_char(prev) and nxt == '"':
            str_start = i + 2
        if str_start is not None:
            j = str_start
            while j < n and code[j] != '"':
                j += 2 if code[j] == "\\" else 1
            results.append((i, _unescape_rust_string(code[str_start:j])))
            i = min(j + 1, n)
            continue

        i += 1
    return results


def _has_parent_segment(path_text: str) -> bool:
    return ".." in path_text.replace("\\", "/").split("/")


def _env_macro_spans(arg_struct: str) -> list[tuple[int, int]]:
    spans: list[tuple[int, int]] = []
    for match in ENV_MACRO_RE.finditer(arg_struct):
        open_idx = match.end() - 1
        close_idx = _find_matching_delimiter(arg_struct, open_idx)
        if close_idx > open_idx:
            spans.append((open_idx, close_idx))
    return spans


def _is_forbidden_monolith_literal(value: str) -> bool:
    for lit in MONOLITH_FORBIDDEN_LITERALS:
        if lit.startswith("/"):
            if value == lit or value.startswith(f"{lit}/"):
                return True
        elif value == lit:
            return True
    return False


def is_test_source(path: pathlib.Path, root: pathlib.Path) -> bool:
    rel = path.relative_to(root).as_posix()
    name = path.name
    return (
        "/tests/" in rel
        or "/examples/" in rel
        or "/benches/" in rel
        or name == "tests.rs"
        or name.endswith("_tests.rs")
        or name.startswith("test_")
    )


def load_workspace_members(root: pathlib.Path) -> list[str]:
    manifest = tomllib.loads((root / "Cargo.toml").read_text(encoding="utf-8"))
    members = manifest.get("workspace", {}).get("members", [])
    names: list[str] = []
    for member in members:
        crate_toml = root / member / "Cargo.toml"
        pkg_meta = tomllib.loads(crate_toml.read_text(encoding="utf-8"))
        names.append(pkg_meta["package"]["name"])
    return names


def check_microkernel_packaging(root: pathlib.Path) -> list[str]:
    problems: list[str] = []
    for rel in RETIRED_SOURCE_PATHS:
        target = root / rel
        if target.exists() or target.is_symlink():
            if target.is_dir():
                if any(target.rglob("*")):
                    problems.append(f"retired source directory must not exist: {rel}")
                else:
                    problems.append(f"retired directory must be removed: {rel}")
            else:
                problems.append(f"retired source file must not exist: {rel}")

    host_toml_path = root / "crates/nofy-agent-host/Cargo.toml"
    if host_toml_path.exists():
        host_meta = tomllib.loads(host_toml_path.read_text(encoding="utf-8"))
        if host_meta.get("bin"):
            problems.append("crates/nofy-agent-host/Cargo.toml must not define any [[bin]] target")
        if host_meta.get("package", {}).get("default-run"):
            problems.append("crates/nofy-agent-host/Cargo.toml must not set package.default-run")
        features = host_meta.get("features", {})
        if "feature-authoring" in features:
            problems.append(
                "crates/nofy-agent-host/Cargo.toml must not expose retired `feature-authoring` feature"
            )
    return problems


def scan_cross_crate_includes(root: pathlib.Path) -> list[str]:
    problems: list[str] = []
    for path in _rust_scan.iter_crate_rs_files(root, src_only=True):
        rel_parts = path.relative_to(root).parts
        if len(rel_parts) < 3 or rel_parts[0] != "crates":
            continue
        crate_name = rel_parts[1]
        if crate_name == "nofy-test-support" or is_test_source(path, root):
            continue
        source = path.read_text(encoding="utf-8", errors="replace")
        code, structure = _rust_scan.mask_rust(source)
        prod_code = _rust_scan.strip_cfg_test_items(code, structure)
        prod_struct = _rust_scan.strip_cfg_test_items(structure, structure)
        crate_root = root / "crates" / crate_name
        rel_dir = path.parent.relative_to(crate_root).as_posix()
        rel_file = path.relative_to(root).as_posix()

        for match in PATH_ATTR_START_RE.finditer(prod_struct):
            attr_end = _rust_scan.skip_attr(prod_struct, match.start())
            if attr_end <= match.end():
                continue
            value_slice = prod_code[match.end() : attr_end - 1]
            for _, target in extract_rust_string_literals(value_slice):
                if _has_parent_segment(target):
                    ln = _rust_scan.line_number(prod_code, match.start())
                    problems.append(
                        f"{rel_file}:{ln}: #[path = {target!r}] must not traverse parent directories"
                    )

        for match in INCLUDE_MACRO_RE.finditer(prod_struct):
            macro = match.group(1)
            open_idx = match.end() - 1
            close_idx = _find_matching_delimiter(prod_struct, open_idx)
            if close_idx <= open_idx:
                continue
            arg_code = prod_code[open_idx + 1 : close_idx]
            arg_struct = prod_struct[open_idx + 1 : close_idx]
            literals = extract_rust_string_literals(arg_code)
            if not literals:
                continue

            if arg_struct.strip() == "" and len(literals) == 1:
                literal = literals[0][1]
                normalized_literal = literal.replace("\\", "/")
                if _has_parent_segment(normalized_literal):
                    joined = os.path.normpath(f"{rel_dir}/{normalized_literal}").replace("\\", "/")
                    if joined == ".." or joined.startswith("../"):
                        ln = _rust_scan.line_number(prod_code, match.start())
                        problems.append(
                            f"{rel_file}:{ln}: {macro}!({literal!r}) escapes crate `{crate_name}` root"
                        )
                continue

            # Compound include expression (e.g. concat!(env!("CARGO_MANIFEST_DIR"), "/../...")).
            env_spans = _env_macro_spans(arg_struct)
            flagged = False
            non_env_parts: list[str] = []
            for offset, literal in literals:
                if _has_parent_segment(literal):
                    ln = _rust_scan.line_number(prod_code, match.start())
                    problems.append(
                        f"{rel_file}:{ln}: {macro}! must not smuggle parent traversal path {literal!r}"
                    )
                    flagged = True
                if not any(start <= offset <= end for start, end in env_spans):
                    non_env_parts.append(literal)
            if not flagged and non_env_parts:
                combined = "".join(non_env_parts)
                if _has_parent_segment(combined):
                    ln = _rust_scan.line_number(prod_code, match.start())
                    problems.append(
                        f"{rel_file}:{ln}: {macro}! must not smuggle parent traversal path {combined!r}"
                    )
    return problems


def scan_monolith_literals(root: pathlib.Path) -> list[str]:
    problems: list[str] = []
    for crate_name in ("nofy-agent-host", "nofy-agent-runtime"):
        src_root = root / "crates" / crate_name / "src"
        if not src_root.is_dir():
            continue
        for path in sorted(src_root.rglob("*.rs")):
            if is_test_source(path, root):
                continue
            source = path.read_text(encoding="utf-8", errors="replace")
            code, structure = _rust_scan.mask_rust(source)
            prod_code = _rust_scan.strip_cfg_test_items(code, structure)
            rel_file = path.relative_to(root).as_posix()
            for offset, value in extract_rust_string_literals(prod_code):
                if _is_forbidden_monolith_literal(value):
                    ln = _rust_scan.line_number(prod_code, offset)
                    problems.append(
                        f"{rel_file}:{ln}: forbidden product/monolith literal {value!r} in {crate_name}"
                    )
    return problems


def cargo_tree_names(
    root: pathlib.Path,
    package: str | None,
    *,
    edges: str = "normal",
    all_features: bool = False,
    no_default_features: bool = False,
    features: str | None = None,
    depth: int | None = None,
) -> set[str]:
    cmd = ["cargo", "tree", "--locked", "--offline"]
    if package is None:
        cmd.append("--workspace")
    else:
        cmd += ["-p", package]
    if all_features:
        cmd.append("--all-features")
    if no_default_features:
        cmd.append("--no-default-features")
    if features:
        cmd += ["--features", features]
    cmd += ["-e", edges, "--prefix", "none", "--format", "{p}"]
    if depth is not None:
        cmd += ["--depth", str(depth)]
    result = subprocess.run(cmd, cwd=root, text=True, capture_output=True)
    if result.returncode:
        sys.stderr.write(result.stderr)
        raise SystemExit(result.returncode)
    return {line.split()[0] for line in result.stdout.splitlines() if line.strip()}


def check_workspace_closures(root: pathlib.Path) -> tuple[list[str], list[str]]:
    problems: list[str] = []
    report: list[str] = []

    members = sorted(load_workspace_members(root))
    unregistered = sorted(set(members) - set(ALLOWED_INTERNAL_CLOSURE))
    if unregistered:
        problems.append(
            "unregistered workspace member(s) missing from ALLOWED_INTERNAL_CLOSURE: "
            + ", ".join(unregistered)
        )
    stale = sorted(set(ALLOWED_INTERNAL_CLOSURE) - set(members))
    if stale:
        problems.append(
            "stale crate(s) in ALLOWED_INTERNAL_CLOSURE absent from workspace Cargo.toml: "
            + ", ".join(stale)
        )

    for pkg in members:
        allowed = ALLOWED_INTERNAL_CLOSURE.get(pkg)
        if allowed is None:
            continue
        for label, edges, all_feat in (
            ("normal", "normal", False),
            ("normal+build", "normal,build", False),
            ("all-features", "normal,build", True),
        ):
            names = cargo_tree_names(root, pkg, edges=edges, all_features=all_feat)
            internals = {n for n in names if n.startswith("nofy-")}
            extra = sorted(internals - allowed)
            if extra:
                problems.append(f"{pkg} ({label}) disallowed internal closure: {', '.join(extra)}")
            if pkg != "nofy-test-support" and "nofy-test-support" in internals:
                problems.append(
                    f"{pkg} ({label}) must never depend on test-only crate nofy-test-support"
                )
            retired = sorted(names & FORBIDDEN_RETIRED)
            if retired:
                problems.append(f"{pkg} ({label}) retired dependency: {', '.join(retired)}")

            if all_feat:
                report.append(f"{pkg}: {len(internals)} internal crates (whitelist verified)")

        # External heavy-dependency firewall checks (all-features, normal+build).
        if pkg == "nofy-protocol":
            direct = cargo_tree_names(root, pkg, edges="normal,build", all_features=True, depth=1)
            extra_direct = sorted(direct - PROTOCOL_ALLOWED_DIRECT)
            if extra_direct:
                problems.append(
                    f"nofy-protocol direct deps exceed zero-IO allowlist: {', '.join(extra_direct)}"
                )
            trans = cargo_tree_names(root, pkg, edges="normal,build", all_features=True)
            extra_trans = sorted(trans - PROTOCOL_ALLOWED_TRANSITIVE)
            if extra_trans:
                problems.append(
                    f"nofy-protocol transitive deps exceed zero-IO allowlist: {', '.join(extra_trans)}"
                )

        if pkg == "nofy-agent-host":
            direct = cargo_tree_names(root, pkg, edges="normal,build", all_features=True, depth=1)
            bad_direct = sorted(direct & HOST_FORBIDDEN_DIRECT)
            if bad_direct:
                problems.append(
                    f"nofy-agent-host forbidden direct dependency: {', '.join(bad_direct)}"
                )
            trans = cargo_tree_names(root, pkg, edges="normal,build", all_features=True)
            bad_trans = sorted(trans & HOST_FORBIDDEN_TRANSITIVE)
            if bad_trans:
                problems.append(
                    f"nofy-agent-host forbidden transitive dependency: {', '.join(bad_trans)}"
                )

        if pkg == "nofy-agent-runtime":
            trans = cargo_tree_names(root, pkg, edges="normal,build", all_features=True)
            bad_trans = sorted(trans & RUNTIME_FORBIDDEN_TRANSITIVE)
            if bad_trans:
                problems.append(
                    f"nofy-agent-runtime forbidden transitive dependency: {', '.join(bad_trans)}"
                )

        if pkg == "nofy-sandbox":
            trans = cargo_tree_names(root, pkg, edges="normal,build", all_features=True)
            bad_trans = sorted(trans & SANDBOX_FORBIDDEN_TRANSITIVE)
            if bad_trans:
                problems.append(
                    f"nofy-sandbox forbidden transitive dependency: {', '.join(bad_trans)}"
                )

        if pkg == "nofy-memory":
            for feat in ("", "agent-runtime"):
                trans = cargo_tree_names(
                    root,
                    pkg,
                    edges="normal,build",
                    no_default_features=True,
                    features=feat or None,
                )
                bad_trans = sorted(trans & MEMORY_FORBIDDEN_TRANSITIVE)
                if bad_trans:
                    problems.append(
                        f"nofy-memory ({feat or 'default'}) forbidden dependency: {', '.join(bad_trans)}"
                    )

        if pkg == "nofy-agent-modules":
            trans = cargo_tree_names(root, pkg, edges="normal,build", all_features=True)
            bad_trans = sorted(trans & MODULES_FORBIDDEN_TRANSITIVE)
            if bad_trans:
                problems.append(
                    f"nofy-agent-modules forbidden dependency: {', '.join(bad_trans)}"
                )

        if pkg in DEFAULT_ZERO_RHAI_CRATES:
            default_trans = cargo_tree_names(root, pkg, edges="normal,build", all_features=False)
            leaked_rhai = sorted(default_trans & RHAI_DEP_NAMES)
            if leaked_rhai:
                problems.append(
                    f"{pkg} (default) must be zero-Rhai, found: {', '.join(leaked_rhai)}"
                )

        if pkg == "nofy-server":
            minimal_trans = cargo_tree_names(
                root, pkg, edges="normal,build", no_default_features=True
            )
            bad_minimal = sorted(minimal_trans & MINIMAL_SERVER_FORBIDDEN_TRANSITIVE)
            if bad_minimal:
                problems.append(
                    f"nofy-server (--no-default-features) forbidden dependency: {', '.join(bad_minimal)}"
                )

    # Full workspace check (including dev-deps) for retired crates.
    ws_names = cargo_tree_names(root, None, edges="normal,build,dev", all_features=True)
    ws_retired = sorted(ws_names & FORBIDDEN_RETIRED)
    if ws_retired:
        problems.append(f"retired crate(s) entered workspace: {', '.join(ws_retired)}")
    ws_internals = sorted(n for n in ws_names if n.startswith("nofy-"))
    report.append(
        f"Workspace including every feature/build/dev: {len(ws_internals)} internal crates; no retired crates"
    )
    return problems, report


def verify_source_gates(root: pathlib.Path = ROOT) -> list[str]:
    problems: list[str] = []
    problems.extend(check_microkernel_packaging(root))
    problems.extend(scan_cross_crate_includes(root))
    problems.extend(scan_monolith_literals(root))
    return problems


def main() -> int:
    source_problems = verify_source_gates(ROOT)
    closure_problems, report = check_workspace_closures(ROOT)
    problems = source_problems + closure_problems
    for line in report:
        print(line)
    if problems:
        for problem in problems:
            print(f"boundary-violation: {problem}", file=sys.stderr)
        return 1
    print(
        "Bidirectional workspace boundaries, external dependency firewalls, "
        "and anti-monolith source bans passed"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
