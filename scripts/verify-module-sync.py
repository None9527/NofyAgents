#!/usr/bin/env python3
"""Verify module source inventory, Main Agent import resolution, schemas, and single-source bans."""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import stat
import struct
import sys

ROOT = Path(__file__).resolve().parents[1]
JS_MAX_SAFE_INT = 9007199254740991
REQUIRED_TYPED_OBJECTS = (
    "connection",
    "workspace_environment",
    "command_environment",
    "process_tree",
    "process_namespace",
)
# Tracked support files deliberately outside current package manifests. These
# are documentation, standalone semantic-memory sources, or compatibility
# sources referenced by the older context-compaction regression tests.
AUXILIARY_MODULE_SOURCES = frozenset({
    "README.md",
    "agent-foundation/文件说明.md",
    "agent-foundation/context-compaction/compact.rhai",
    "embedding/embeddings.rhai",
    "embedding/parameters.schema.json",
    "embedding/文件说明.md",
})
FORBIDDEN_PATHS = (
    ("modules/models/chat-completions/chat_completions.rhai", "retired official model protocol scripts must not re-enter the repository"),
    ("modules/models/chat-completions/common.rhai", "retired official model protocol scripts must not re-enter the repository"),
    ("modules/models/messages/messages.rhai", "retired official model protocol scripts must not re-enter the repository"),
    ("modules/models/responses/responses.rhai", "retired official model protocol scripts must not re-enter the repository"),
    ("presets/coding", "retired `coding` preset must not re-enter the repository"),
    ("presets/omni", "retired Omni source must not coexist with the canonical main-agent preset"),
    (
        "presets/main-agent/.nofy-module-packages",
        "in-repo frozen module package blobs are forbidden; resolve from `modules/` directly and materialize only in dist bundles",
    ),
    (
        "docs/manual/omni-agent.md",
        "retired Omni manual mirror copy must not exist; link to `presets/main-agent/README.md` directly",
    ),
    (
        "docs/manual/omni-agent-prompt.md",
        "retired Omni prompt mirror copy must not exist; link to `presets/main-agent/prompt.md` directly",
    ),
    (
        "docs/manual/omni-agent-files.md",
        "retired Omni file-guide mirror copy must not exist; link to `presets/main-agent/文件说明.md` directly",
    ),
)


def safe_rel(value: str) -> str:
    if not isinstance(value, str) or not value or "\\" in value or ":" in value:
        raise ValueError(f"unsafe relative path: {value!r}")
    if value.startswith("/") or any(p in {"", ".", ".."} for p in value.split("/")):
        raise ValueError(f"unsafe relative path: {value!r}")
    if PurePosixPath(value).as_posix() != value:
        raise ValueError(f"noncanonical path: {value!r}")
    return value


def ensure_regular_no_symlink(path: Path, boundary: Path) -> Path:
    rel = path.relative_to(boundary)
    cur = boundary
    if cur.is_symlink():
        raise ValueError(f"symlink forbidden: {cur}")
    for part in rel.parts:
        cur = cur / part
        if cur.is_symlink():
            raise ValueError(f"symlink forbidden: {cur}")
    if not cur.exists() or not stat.S_ISREG(cur.lstat().st_mode):
        raise ValueError(f"regular file required: {cur}")
    return cur


def compute_source_digest(
    files: dict[str, tuple[bytes, bool]],
    declaration: str,
    settings_json: str | None = None,
) -> str:
    """Exact mirror of nofy_agent_project::Source::digest()."""
    h = hashlib.sha256()
    for name in sorted(files):
        data, executable = files[name]
        name_bytes = name.encode("utf-8")
        h.update(struct.pack(">Q", len(name_bytes)))
        h.update(name_bytes)
        h.update(struct.pack(">Q", len(data)))
        h.update(data)
        h.update(b"\x01" if executable else b"\x00")
    h.update(declaration.encode("utf-8"))
    h.update(b"\x00")
    if settings_json is not None:
        h.update(settings_json.encode("utf-8"))
    return h.hexdigest()


def module_factories(manifest: dict) -> dict[str, str]:
    factories: dict[str, str] = {}
    modules = manifest.get("modules")
    if not isinstance(modules, list) or not modules:
        raise ValueError("module.json requires non-empty modules array")
    for item in modules:
        body = item["$when"]["value"] if isinstance(item, dict) and "$when" in item else item
        if not isinstance(body, dict):
            raise ValueError("module definition must be an object")
        ref = body.get("reference")
        mod_id = ref.get("$module") if isinstance(ref, dict) else None
        factory = body.get("factory")
        if not isinstance(mod_id, str) or not mod_id:
            raise ValueError("module definition missing reference.$module")
        if not isinstance(factory, str) or not factory:
            raise ValueError(f"module {mod_id} missing static factory")
        if mod_id in factories:
            raise ValueError(f"duplicate module id {mod_id}")
        factories[mod_id] = factory
    return factories


def load_module_repository(
    root: Path, problems: list[str]
) -> dict[tuple[str, str], dict]:
    repo_index_path = root / "modules/module-repository.json"
    try:
        ensure_regular_no_symlink(repo_index_path, root)
        index = json.loads(repo_index_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        problems.append(f"modules/module-repository.json: {exc}")
        return {}

    if index.get("format") != "nofy.module-repository/v1":
        problems.append("modules/module-repository.json: unsupported format")
        return {}
    packages = index.get("packages")
    if not isinstance(packages, list) or not packages or len(packages) != len(set(packages)):
        problems.append("modules/module-repository.json: packages must be a non-empty unique list")
        return {}

    catalog: dict[tuple[str, str], dict] = {}
    declared_sources = {"module-repository.json"} | set(AUXILIARY_MODULE_SOURCES)

    for rel in packages:
        try:
            safe_rel(rel)
        except ValueError as exc:
            problems.append(f"modules/module-repository.json: {exc}")
            continue
        pkg_dir = root / "modules" / rel
        if not pkg_dir.is_dir() or pkg_dir.is_symlink():
            problems.append(f"modules/{rel}: package directory missing or symlink")
            continue

        manifest_list_path = pkg_dir / "source-files.json"
        try:
            ensure_regular_no_symlink(manifest_list_path, root)
            file_list = json.loads(manifest_list_path.read_text(encoding="utf-8"))
        except (OSError, ValueError) as exc:
            problems.append(f"modules/{rel}/source-files.json: {exc}")
            continue

        if not isinstance(file_list, list) or not file_list or len(file_list) != len(set(file_list)):
            problems.append(f"modules/{rel}/source-files.json: must be a unique non-empty list")
            continue
        if not {"module.json", "source-files.json"}.issubset(file_list):
            problems.append(f"modules/{rel}/source-files.json: must list module.json and source-files.json")
            continue

        files: dict[str, tuple[bytes, bool]] = {}
        ok = True
        for name in file_list:
            try:
                safe_rel(name)
                target = ensure_regular_no_symlink(pkg_dir / name, root)
                raw = target.read_bytes()
                if name.endswith(".json"):
                    json.loads(raw.decode("utf-8"))
                files[name] = (raw, False)
                module_source = f"{rel}/{name}"
                if module_source in AUXILIARY_MODULE_SOURCES:
                    problems.append(f"modules/{module_source}: auxiliary source cannot also be a package entry; update its classification")
                declared_sources.add(module_source)
            except (OSError, ValueError, UnicodeDecodeError) as exc:
                problems.append(f"modules/{rel}/{name}: {exc}")
                ok = False
        if not ok:
            continue

        try:
            manifest = json.loads(files["module.json"][0].decode("utf-8"))
            if manifest.get("format") != "nofy.module-package/v1":
                raise ValueError("format must be nofy.module-package/v1")
            name = manifest.get("name")
            version = manifest.get("version")
            if not isinstance(name, str) or not name or not isinstance(version, str) or not version:
                raise ValueError("name and version must be non-empty strings")
            factories = module_factories(manifest)
            exports = manifest.get("exports")
            if not isinstance(exports, dict) or not exports:
                raise ValueError("exports must be a non-empty object")
            for export_name, mod_id in exports.items():
                if mod_id not in factories:
                    raise ValueError(f"export {export_name!r} targets unknown module {mod_id!r}")
        except ValueError as exc:
            problems.append(f"modules/{rel}/module.json: {exc}")
            continue

        # Mirror package_from_reader(): refresh source-files.json before digesting.
        refreshed = (json.dumps(sorted(files), indent=2, ensure_ascii=False) + "\n").encode("utf-8")
        digest_files = dict(files)
        digest_files["source-files.json"] = (refreshed, False)
        pkg_digest = compute_source_digest(digest_files, "module.json")

        coord = (name, version)
        if coord in catalog:
            problems.append(f"modules/{rel}: duplicate package coordinate {name}@{version}")
            continue
        catalog[coord] = {
            "path": f"modules/{rel}",
            "name": name,
            "version": version,
            "digest": pkg_digest,
            "exports": exports,
            "factories": factories,
        }

    verify_module_inventory(root, declared_sources, problems)
    return catalog


def verify_module_inventory(root: Path, declared_sources: set[str], problems: list[str]) -> None:
    """Strict inventory only for the shipped source tree, not external ModuleStore repositories."""
    package_root = root / "modules"
    missing_auxiliary = set(AUXILIARY_MODULE_SOURCES)
    for dirpath, dirnames, filenames in os.walk(package_root, followlinks=False):
        current = Path(dirpath)
        for name in list(dirnames):
            full = current / name
            if full.is_symlink():
                problems.append(f"{full.relative_to(root).as_posix()}: symlink directory forbidden")
                dirnames.remove(name)
            elif name == "__pycache__":
                # Python's ignored bytecode cache is transient, not module source.
                dirnames.remove(name)
        for name in filenames:
            full = current / name
            rel = full.relative_to(package_root).as_posix()
            if full.is_symlink():
                problems.append(f"modules/{rel}: symlink file forbidden")
            elif rel not in declared_sources and name != ".DS_Store":
                problems.append(f"modules/{rel}: unlisted module source (index, package manifest or explicit auxiliary source required)")
            else:
                missing_auxiliary.discard(rel)
    for rel in sorted(missing_auxiliary):
        problems.append(f"modules/{rel}: missing auxiliary source; update its classification")


def verify_preset_module_imports(
    root: Path,
    preset_rel: str,
    catalog: dict[tuple[str, str], dict],
    problems: list[str],
) -> int:
    """Verify every `module_imports` entry in `preset_rel` resolves cleanly against `modules/`."""
    preset_path = root / preset_rel / "preset.json"
    try:
        ensure_regular_no_symlink(preset_path, root)
        preset = json.loads(preset_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        problems.append(f"{preset_rel}/preset.json: {exc}")
        return 0

    imports = preset.get("system", {}).get("module_imports", {})
    if not isinstance(imports, dict) or not imports:
        problems.append(f"{preset_rel}/preset.json: system.module_imports must be a non-empty object")
        return 0

    checked = 0
    for alias, imp in sorted(imports.items()):
        if not isinstance(imp, dict):
            problems.append(f"{preset_rel}: import {alias!r} must be an object")
            continue
        name = imp.get("name")
        version = imp.get("version")
        repo = imp.get("repository")
        digest = imp.get("digest")

        if not isinstance(name, str) or not name or not isinstance(version, str) or not version:
            problems.append(f"{preset_rel}: import {alias!r} missing valid name/version")
            continue
        if repo != "nofy":
            problems.append(f"{preset_rel}: import {alias!r} must resolve from repository 'nofy' (got {repo!r})")
            continue
        if not isinstance(digest, str) or not re.fullmatch(r"[0-9a-f]{64}", digest):
            problems.append(f"{preset_rel}: import {alias!r} has invalid digest {digest!r}")
            continue

        coord = (name, version)
        if coord not in catalog:
            problems.append(
                f"{preset_rel}: import {alias!r} references package {name}@{version} not found in modules/"
            )
            continue

        pkg = catalog[coord]
        if pkg["digest"] != digest:
            problems.append(
                f"{preset_rel}: import {alias!r} ({name}@{version}) digest drifted from {pkg['path']} "
                f"(preset={digest[:12]} repo={pkg['digest'][:12]})"
            )
        if pkg["exports"] != imp.get("exports"):
            problems.append(
                f"{preset_rel}: import {alias!r} exports disagree with {pkg['path']}/module.json"
            )
        if pkg["factories"] != imp.get("factories"):
            problems.append(
                f"{preset_rel}: import {alias!r} factories disagree with {pkg['path']}/module.json"
            )
        checked += 1

    return checked


def verify_source_files_sync(root: Path, preset_rel: str, problems: list[str]) -> int:
    preset_dir = root / preset_rel
    manifest_path = preset_dir / "source-files.json"
    try:
        ensure_regular_no_symlink(manifest_path, root)
        listed = json.loads(manifest_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        problems.append(f"{preset_rel}/source-files.json: {exc}")
        return 0

    if not isinstance(listed, list) or not listed or len(listed) != len(set(listed)):
        problems.append(f"{preset_rel}/source-files.json: must be a unique non-empty list")
        return 0
    if listed != sorted(listed):
        problems.append(f"{preset_rel}/source-files.json: entries must be sorted")

    for entry in listed:
        if isinstance(entry, str) and (
            entry == ".nofy-module-packages" or entry.startswith(".nofy-module-packages/")
        ):
            problems.append(
                f"{preset_rel}/source-files.json: frozen package blob entry forbidden: {entry}"
            )

    disk_files: set[str] = set()
    for dirpath, dirnames, filenames in os.walk(preset_dir, followlinks=False):
        current = Path(dirpath)
        for d in list(dirnames):
            if (current / d).is_symlink():
                problems.append(f"{preset_rel}: symlink directory forbidden: {(current / d).relative_to(preset_dir)}")
                dirnames.remove(d)
        for name in filenames:
            full = current / name
            rel = full.relative_to(preset_dir).as_posix()
            if full.is_symlink():
                problems.append(f"{preset_rel}/{rel}: symlink forbidden")
                continue
            disk_files.add(rel)

    listed_set = set(listed)
    for missing in sorted(listed_set - disk_files):
        problems.append(f"{preset_rel}: listed in source-files.json but missing on disk: {missing}")
    for extra in sorted(disk_files - listed_set):
        problems.append(f"{preset_rel}: present on disk but unlisted in source-files.json: {extra}")
    return len(listed)


def check_max_safe_integers(node, path: str, problems: list[str]) -> None:
    if isinstance(node, dict):
        maximum = node.get("maximum")
        if isinstance(maximum, int) and maximum > JS_MAX_SAFE_INT:
            problems.append(f"{path}.maximum ({maximum}) exceeds JS safe integer ({JS_MAX_SAFE_INT})")
        for key, value in node.items():
            check_max_safe_integers(value, f"{path}.{key}", problems)
    elif isinstance(node, list):
        for idx, item in enumerate(node):
            check_max_safe_integers(item, f"{path}[{idx}]", problems)


def verify_schemas_and_wiring(root: Path, problems: list[str]) -> None:
    main_schema_path = root / "presets/main-agent/settings.schema.json"
    try:
        ensure_regular_no_symlink(main_schema_path, root)
        main_schema = json.loads(main_schema_path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        problems.append(f"presets/main-agent/settings.schema.json: {exc}")
        return

    props = main_schema.get("properties", {})
    for key in REQUIRED_TYPED_OBJECTS:
        prop = props.get(key)
        if not isinstance(prop, dict):
            problems.append(f"presets/main-agent/settings.schema.json: missing property {key!r}")
            continue
        if prop.get("type") != "object":
            problems.append(f"presets/main-agent/settings.schema.json: property {key!r} must have type 'object'")
        nested = prop.get("properties")
        if not isinstance(nested, dict) or not nested:
            problems.append(
                f"presets/main-agent/settings.schema.json: property {key!r} must define nested 'properties' (not bare object)"
            )

    check_max_safe_integers(main_schema, "presets/main-agent/settings.schema.json", problems)

    # Check dead coordination.tools wire stays removed from Main's tool pack.
    main_preset_path = root / "presets/main-agent/preset.json"
    try:
        main_preset = json.loads(main_preset_path.read_text(encoding="utf-8"))
        programs = main_preset.get("system", {}).get("programs", {})
        main = programs.get("main", {}).get("definition", {})
        if (set(programs) != {"main"} or main.get("name") != "main-agent"
                or main.get("prompt") != {"$module": "main-agent-prompt"}):
            problems.append("presets/main-agent/preset.json: expected one canonical main Agent and prompt identity")
        for mod in main_preset.get("system", {}).get("modules", []):
            body = mod["$when"]["value"] if "$when" in mod else mod
            if body.get("reference", {}).get("$module") == "main-tools":
                if "tasks" in body.get("dependencies", {}) or "tasks" in body.get("config", {}).get("packs", []):
                    problems.append(
                        "presets/main-agent/preset.json: main-tools still wires dead coordination.tools ('tasks')"
                    )
    except (OSError, ValueError) as exc:
        problems.append(f"presets/main-agent/preset.json: {exc}")


def verify_forbidden_artifacts(root: Path, problems: list[str]) -> None:
    for rel, reason in FORBIDDEN_PATHS:
        target = root / rel
        if target.exists() or target.is_symlink():
            problems.append(f"{rel}: {reason}")

    index_path = root / "presets/index.json"
    if index_path.exists() or index_path.is_symlink():
        try:
            ensure_regular_no_symlink(index_path, root)
            index = json.loads(index_path.read_text(encoding="utf-8"))
            presets = index.get("presets", [])
            coordinate = {"id": "main-agent", "version": "0.3.23"}
            ref = presets[0] if isinstance(presets, list) and len(presets) == 1 else {}
            if (index.get("format") != "nofy.preset-registry/v1" or index.get("default") != coordinate
                    or not isinstance(ref, dict) or any(ref.get(k) != v for k,v in coordinate.items())
                    or ref.get("path") != "main-agent" or ref.get("status") != "source-template"):
                problems.append("presets/index.json: expected exactly one canonical main-agent@0.3.23 source template")
            if isinstance(presets, list):
                for entry in presets:
                    if isinstance(entry, dict) and entry.get("id") == "coding":
                        problems.append(
                            "presets/index.json: retired `coding` preset entry must not remain"
                        )
        except (OSError, ValueError) as exc:
            problems.append(f"presets/index.json: {exc}")


def verify_embedded_model_examples(root: Path, problems: list[str]) -> int:
    # Standalone native examples embed only the canonical settings schema.
    # The executable protocol is the one source-free native codec.
    examples = root / "crates/nofy-agent-host/examples"
    canonical = root / "modules/models/chat-completions"
    names = ("parameters.schema.json",)
    try:
        expected = {
            name: ensure_regular_no_symlink(canonical / name, root).read_text(encoding="utf-8")
            for name in names
        }
    except (OSError, ValueError) as exc:
        problems.append(f"modules/models/chat-completions: {exc}")
        return 0
    checked = 0
    for name in (
        "system.json", "http-system.json", "workflow-system.json",
        "model-journal-system.json", "model-recovery-system.json",
        "semantic-memory-system.json", "memory-learning-system.json", "memory-transfer-system.json",
    ):
        path = examples / name
        try:
            doc = json.loads(ensure_regular_no_symlink(path, root).read_text(encoding="utf-8"))
            modules = [
                mod for mod in doc["system"]["modules"]
                if mod["reference"].get("id") == "protocol-code"
            ]
            if len(modules) != 1 or modules[0]["config"]["bundle"]["files"] != expected:
                raise ValueError("embedded model protocol differs from canonical module")
            protocols = [
                mod for mod in doc["system"]["modules"]
                if mod["factory"] == "resource.model_protocol" and mod["reference"].get("id") == "protocol"
            ]
            if len(protocols) != 1:
                raise ValueError("expected exactly one native protocol in the standalone example")
            cfg = protocols[0]["config"]
            if (cfg.get("source") != {"kind": "native", "settings_schema": "parameters.schema.json"}
                    or cfg.get("native_codec") != "chat_completions_v2"
                    or cfg.get("request_message_projection") is not True):
                raise ValueError("embedded model protocol must use the current source-free native codec")
        except (OSError, KeyError, TypeError, ValueError) as exc:
            problems.append(f"{path.relative_to(root)}: {exc}")
        else:
            checked += 1
    return checked


def official_provider_schemas(root: Path, problems: list[str], *, sync: bool = False) -> None:
    # These three official providers currently share settings/connection contracts.
    # Package outputs remain self-contained and byte-identical; explicitly fork
    # this recipe if a future provider version needs a different schema.
    base = root / "modules/models"
    try:
        canonical = base / "chat-completions"
        settings = ensure_regular_no_symlink(canonical / "parameters.schema.json", root).read_bytes()
        parameters = json.loads(ensure_regular_no_symlink(canonical / "module.json", root).read_text(encoding="utf-8"))["parameters_schema"]
        for profile in ("responses", "messages"):
            target = base / profile
            path = ensure_regular_no_symlink(target / "parameters.schema.json", root)
            manifest = ensure_regular_no_symlink(target / "module.json", root)
            doc = json.loads(manifest.read_text(encoding="utf-8"))
            if sync:
                if path.read_bytes() != settings:
                    path.write_bytes(settings)
                if doc["parameters_schema"] != parameters:
                    doc["parameters_schema"] = parameters
                    manifest.write_text(json.dumps(doc, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
            else:
                if path.read_bytes() != settings or doc["parameters_schema"] != parameters:
                    problems.append(f"{target.relative_to(root)}: official provider schema differs from canonical; run --sync-official-provider-schemas for an intentional shared update")
    except (OSError, KeyError, ValueError) as exc:
        problems.append(f"official provider schemas: {exc}")


def verify_all(root: Path = ROOT) -> tuple[list[str], dict]:
    problems: list[str] = []
    verify_forbidden_artifacts(root, problems)
    catalog = load_module_repository(root, problems)
    main_imports = verify_preset_module_imports(root, "presets/main-agent", catalog, problems)
    main_files = verify_source_files_sync(root, "presets/main-agent", problems)
    verify_schemas_and_wiring(root, problems)
    official_provider_schemas(root, problems)
    examples = verify_embedded_model_examples(root, problems)
    summary = {
        "repository_packages": len(catalog),
        "main_agent_module_imports": main_imports,
        "main_agent_source_files": main_files,
        "embedded_model_examples": examples,
    }
    return problems, summary


def main() -> int:
    if sys.argv[1:] == ["--sync-official-provider-schemas"]:
        problems: list[str] = []
        official_provider_schemas(ROOT, problems, sync=True)
        if problems:
            print("\n".join(problems), file=sys.stderr)
            return 1
    elif sys.argv[1:]:
        print("usage: verify-module-sync.py [--sync-official-provider-schemas]", file=sys.stderr)
        return 2
    problems, summary = verify_all(ROOT)
    if problems:
        for problem in problems:
            print(f"verify-module-sync: {problem}", file=sys.stderr)
        return 1
    print(
        f"module sync: {summary['repository_packages']} repository packages, "
        f"{summary['main_agent_module_imports']} main-agent module imports resolved, "
        f"{summary['main_agent_source_files']} main-agent source files verified, "
        f"{summary['embedded_model_examples']} embedded model examples verified"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
