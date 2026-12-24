#!/usr/bin/env python3
"""Assemble an offline, allowlisted main-agent distribution; never builds binaries."""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import re
import shutil
import stat
import struct
import sys

BLOCKED = {".git", "node_modules", "target", "build", "dist", "ref", "__pycache__",
           "credentials.json", "state", "runs", ".env"}
MANIFEST = "SHA256SUMS.json"
PRESET = "presets/main-agent"
MAIN_AGENT = {"id": "main-agent", "version": "0.2.0"}
LEGACY_OMNI = {"id": "omni", "version": "0.1.0"}


def preset_registry(coordinate, path):
    return {"format": "nofy.preset-registry/v1", "default": coordinate,
            "presets": [{**coordinate, "path": path, "status": "source-template"}]}
HEX64 = re.compile(r"[0-9a-f]{64}")


def safe_path(value):
    if not isinstance(value, str) or not value or "\\" in value or ":" in value:
        raise ValueError(f"unsafe relative path: {value!r}")
    parts = PurePosixPath(value).parts
    if value.startswith("/") or any(p in {".", ".."} for p in value.split("/")):
        raise ValueError(f"unsafe relative path: {value!r}")
    if ".nofy-module-packages" in parts:
        index = parts.index(".nofy-module-packages")
        if index != len(parts) - 2 or not re.fullmatch(r"[0-9a-f]{64}[.]json", parts[-1]):
            raise ValueError("invalid frozen module package path")
    if any(p.lower() in BLOCKED or (p.startswith(".") and p != ".nofy-module-packages") for p in parts):
        raise ValueError(f"excluded path: {value!r}")
    if PurePosixPath(value).as_posix() != value:
        raise ValueError(f"noncanonical path: {value!r}")
    return value


def no_links(path):
    path = Path(os.path.abspath(path))
    for item in (path, *path.parents):
        if item.is_symlink() or (hasattr(item, "is_junction") and item.is_junction()):
            raise ValueError(f"symlink/junction forbidden: {item}")
    return path


def regular(path):
    path = no_links(path)
    if not stat.S_ISREG(path.stat().st_mode):
        raise ValueError(f"regular file required: {path}")
    return path


def read_json(path):
    return json.loads(regular(path).read_text(encoding="utf-8"))


def digest(path):
    h = hashlib.sha256()
    with regular(path).open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def write_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("x", encoding="utf-8", newline="\n") as stream:
        json.dump(value, stream, indent=2, ensure_ascii=False)
        stream.write("\n")


def compute_source_digest(files, declaration, settings_json=None):
    """Exact mirror of nofy_agent_project::Source::digest()."""
    h = hashlib.sha256()
    for name in sorted(files):
        raw, executable = files[name]
        name_bytes = name.encode("utf-8")
        h.update(struct.pack(">Q", len(name_bytes)))
        h.update(name_bytes)
        h.update(struct.pack(">Q", len(raw)))
        h.update(raw)
        h.update(b"\x01" if executable else b"\x00")
    h.update(declaration.encode("utf-8"))
    h.update(b"\x00")
    if settings_json is not None:
        h.update(settings_json.encode("utf-8"))
    return h.hexdigest()


def module_factories(manifest):
    factories = {}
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


def load_module_package_source(package_dir):
    """Load one module package directory into the exact nofy_agent_project::Source JSON structure."""
    file_list = read_json(package_dir / "source-files.json")
    if not isinstance(file_list, list) or not file_list or len(file_list) != len(set(file_list)):
        raise ValueError(f"unique source file list required: {package_dir}")
    if not {"source-files.json", "module.json"}.issubset(file_list):
        raise ValueError(f"missing required declarations in module package: {package_dir}")

    raw_files = {}
    for relative in file_list:
        safe_path(relative)
        target = regular(package_dir / relative)
        raw = target.read_bytes()
        executable = os.name != "nt" and bool(target.stat().st_mode & 0o111)
        raw_files[relative] = (raw, executable)

    if "source-executables.json" in raw_files:
        declared_exec = json.loads(raw_files["source-executables.json"][0].decode("utf-8"))
        if not isinstance(declared_exec, list) or len(declared_exec) != len(set(declared_exec)):
            raise ValueError(f"invalid source-executables.json in {package_dir}")
        declared_set = set(declared_exec)
        raw_files = {name: (raw, name in declared_set) for name, (raw, _) in raw_files.items()}
        refreshed_exec = (json.dumps(sorted(declared_set), indent=2, ensure_ascii=False) + "\n").encode("utf-8")
        raw_files["source-executables.json"] = (refreshed_exec, False)

    refreshed_manifest = (json.dumps(sorted(raw_files), indent=2, ensure_ascii=False) + "\n").encode("utf-8")
    raw_files["source-files.json"] = (refreshed_manifest, False)

    manifest = json.loads(raw_files["module.json"][0].decode("utf-8"))
    if manifest.get("format") != "nofy.module-package/v1":
        raise ValueError(f"unsupported module package: {package_dir}")
    pkg_digest = compute_source_digest(raw_files, "module.json")

    serialized_files = {}
    for name in sorted(raw_files):
        raw, executable = raw_files[name]
        try:
            content = raw.decode("utf-8")
            encoding = "utf8"
        except UnicodeDecodeError:
            content = base64.b64encode(raw).decode("ascii")
            encoding = "base64"
        serialized_files[name] = {
            "content": content,
            "encoding": encoding,
            "executable": executable,
        }

    record = {"declaration": "module.json", "files": serialized_files}
    return {
        "digest": pkg_digest,
        "name": manifest["name"],
        "version": manifest["version"],
        "exports": manifest.get("exports"),
        "factories": module_factories(manifest),
        "bytes": (json.dumps(record, indent=2, sort_keys=True, ensure_ascii=False) + "\n").encode("utf-8"),
    }


def decode_frozen_source(record):
    if not isinstance(record, dict) or not isinstance(record.get("files"), dict):
        raise ValueError("frozen package must be an object with files map")
    declaration = record.get("declaration")
    if not isinstance(declaration, str) or not declaration:
        raise ValueError("frozen package missing declaration")
    settings_json = record.get("settings_json")
    if settings_json is not None and not isinstance(settings_json, str):
        raise ValueError("frozen package settings_json must be a string or null")
    files = {}
    for name, entry in record["files"].items():
        safe_path(name)
        enc = entry.get("encoding")
        content = entry.get("content")
        executable = bool(entry.get("executable", False))
        if enc == "utf8" and isinstance(content, str):
            raw = content.encode("utf-8")
        elif enc == "base64" and isinstance(content, str):
            raw = base64.b64decode(content, validate=True)
        else:
            raise ValueError(f"invalid file encoding in frozen package for {name}")
        files[name] = (raw, executable)
    return files, declaration, settings_json


def materialize_preset_imports(root, packages, existing_inputs, preset=PRESET):
    """Materialize frozen .nofy-module-packages/*.json blobs for offline distribution only."""
    preset_doc = read_json(root / preset / "preset.json")
    imports = preset_doc.get("system", {}).get("module_imports")
    if not imports:
        return {}
    if not isinstance(imports, dict):
        raise ValueError(f"{preset}/preset.json: system.module_imports must be an object")

    missing = []
    for alias, imp in imports.items():
        if not isinstance(imp, dict):
            raise ValueError(f"{preset}: invalid module_import {alias!r}")
        pkg_digest = imp.get("digest")
        if not isinstance(pkg_digest, str) or not HEX64.fullmatch(pkg_digest):
            raise ValueError(f"{preset}: invalid digest for import {alias!r}")
        frozen_rel = f"{preset}/.nofy-module-packages/{pkg_digest}.json"
        safe_path(frozen_rel)
        if frozen_rel not in existing_inputs:
            missing.append((alias, imp, frozen_rel))
    if not missing:
        return {}

    by_digest = {}
    by_coord = {}
    for entry in packages:
        loaded = load_module_package_source(root / entry["path"])
        by_digest[loaded["digest"]] = loaded
        by_coord[(loaded["name"], loaded["version"])] = loaded["digest"]

    generated = {}
    added_rel_paths = []
    for alias, imp, frozen_rel in missing:
        pkg_digest = imp["digest"]
        loaded = by_digest.get(pkg_digest)
        if loaded is None:
            actual = by_coord.get((imp.get("name"), imp.get("version")))
            if actual is not None:
                raise ValueError(
                    f"{preset}: import {alias!r} ({imp.get('name')}@{imp.get('version')}) "
                    f"digest mismatch (preset={pkg_digest[:12]}, modules={actual[:12]})"
                )
            raise ValueError(
                f"{preset}: import {alias!r} ({imp.get('name')}@{imp.get('version')}) "
                f"cannot be resolved from modules/"
            )
        if (
            loaded["name"] != imp.get("name")
            or loaded["version"] != imp.get("version")
            or loaded["exports"] != imp.get("exports")
            or loaded["factories"] != imp.get("factories")
        ):
            raise ValueError(f"{preset}: import {alias!r} metadata disagrees with modules/ source")
        generated[frozen_rel] = loaded["bytes"]
        added_rel_paths.append(f".nofy-module-packages/{pkg_digest}.json")

    current_manifest = read_json(root / preset / "source-files.json")
    updated_manifest = sorted(set(current_manifest) | set(added_rel_paths))
    generated[f"{preset}/source-files.json"] = (
        json.dumps(updated_manifest, indent=2, ensure_ascii=False) + "\n"
    ).encode("utf-8")
    return generated


def verify_frozen_preset_imports(output, preset=PRESET):
    preset_doc = read_json(output / preset / "preset.json")
    imports = preset_doc.get("system", {}).get("module_imports")
    if not imports:
        return
    if not isinstance(imports, dict):
        raise ValueError(f"{preset}/preset.json: system.module_imports must be an object")
    for alias, imp in imports.items():
        pkg_digest = imp.get("digest")
        if not isinstance(pkg_digest, str) or not HEX64.fullmatch(pkg_digest):
            raise ValueError(f"{preset}: invalid digest for import {alias!r}")
        frozen_path = output / preset / ".nofy-module-packages" / f"{pkg_digest}.json"
        record = read_json(frozen_path)
        files, declaration, settings_json = decode_frozen_source(record)
        actual_digest = compute_source_digest(files, declaration, settings_json)
        if actual_digest != pkg_digest:
            raise ValueError(f"{preset}: frozen package digest mismatch for import {alias!r}")
        manifest = json.loads(files[declaration][0].decode("utf-8"))
        if (
            manifest.get("name") != imp.get("name")
            or manifest.get("version") != imp.get("version")
            or manifest.get("exports") != imp.get("exports")
            or module_factories(manifest) != imp.get("factories")
        ):
            raise ValueError(f"{preset}: frozen package metadata mismatch for import {alias!r}")


def collect_sources(root, preset=PRESET):
    selected = {"modules/module-repository.json", "LICENSE", "THIRD-PARTY-NOTICES"}
    repository = read_json(root / "modules/module-repository.json")
    if repository.get("format") != "nofy.module-repository/v1":
        raise ValueError("unsupported module repository format")
    packages = repository.get("packages")
    if not isinstance(packages, list) or not packages or len(packages) != len(set(packages)):
        raise ValueError("repository requires unique package paths")
    inventory = []
    for relative in packages:
        base = "modules/" + safe_path(relative)
        declaration = read_json(root / base / "module.json")
        if declaration.get("format") != "nofy.module-package/v1":
            raise ValueError(f"unsupported module package: {base}")
        inventory.append({"name": declaration["name"], "version": declaration["version"], "path": base})
    for base in ["modules/" + p for p in packages] + [preset]:
        files = read_json(root / base / "source-files.json")
        if not isinstance(files, list) or not files or len(files) != len(set(files)):
            raise ValueError(f"unique source file list required: {base}")
        required = {"source-files.json", "module.json"} if base.startswith("modules/") else {
            "source-files.json", "project.json", "preset.json", "settings.json", "settings.schema.json"}
        if not required.issubset(files):
            raise ValueError(f"missing required declarations in source file list: {base}")
        for relative in files:
            selected.add(base + "/" + safe_path(relative))
    if len({p.casefold() for p in selected}) != len(selected):
        raise ValueError("case-colliding source paths are not portable")
    for relative in selected:
        regular(root / relative)
    return selected, inventory


def verify(output):
    output = no_links(output)
    manifest = read_json(output / MANIFEST)
    if manifest.get("format") != "nofy.sha256-manifest/v1":
        raise ValueError("invalid checksum manifest format")
    records = manifest.get("files")
    if not isinstance(records, dict) or "inventory.json" not in records:
        raise ValueError("missing inventory checksum")
    actual = set()
    for directory, dirs, files in os.walk(output, followlinks=False):
        for name in dirs + files:
            no_links(Path(directory) / name)
        for name in files:
            relative = (Path(directory) / name).relative_to(output).as_posix()
            safe_path(relative)
            regular(output / relative)
            actual.add(relative)
    if actual != set(records) | {MANIFEST}:
        raise ValueError("missing or unexpected bundle files")
    for relative, record in records.items():
        safe_path(relative)
        if not isinstance(record, dict) or digest(output / relative) != record.get("sha256"):
            raise ValueError(f"checksum mismatch: {relative}")
        if (output / relative).stat().st_size != record.get("size"):
            raise ValueError(f"size mismatch: {relative}")
        if os.name != "nt" and bool((output / relative).stat().st_mode & 0o111) != record.get("executable"):
            raise ValueError(f"executable mode mismatch: {relative}")
    inventory = read_json(output / "inventory.json")
    if inventory.get("format") != "nofy.main-agent-distribution/v1":
        raise ValueError("invalid inventory format")
    suffix = ".exe" if inventory.get("platform", "").startswith("windows-") else ""
    mandatory = {"bin/nofy" + suffix, "bin/nofyd" + suffix,
                 "modules/module-repository.json", "presets/index.json"}
    if not mandatory.issubset(records):
        raise ValueError("missing required binaries or registries")
    registry = read_json(output / "presets/index.json")
    if registry == preset_registry(MAIN_AGENT, "main-agent") and inventory.get("version") == "0.3.0":
        preset = PRESET
    elif registry == preset_registry(LEGACY_OMNI, "omni") and inventory.get("version") == "0.2.0":
        # Verification only: never redirect old source coordinates or ship a second default.
        preset = "presets/omni"
    else:
        raise ValueError("invalid preset registry or distribution version")
    selected, packages = collect_sources(output, preset=preset)
    verify_frozen_preset_imports(output, preset=preset)
    if set(records) != selected | mandatory | {"inventory.json"} or packages != inventory.get("packages"):
        raise ValueError("source package inventory mismatch")
    if sorted(records.keys() - {"inventory.json"}) != inventory.get("files"):
        raise ValueError("file inventory mismatch")
    return inventory


def assemble(root, output, cli, host, kernel_version, platform):
    root, output = no_links(root), no_links(output)
    if output.exists():
        raise ValueError("output already exists; refusing overwrite")
    if not output.parent.is_dir():
        raise ValueError("output parent must already exist")
    for label, value in (("kernel version", kernel_version), ("platform", platform)):
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._+-]*", value):
            raise ValueError(f"invalid {label}")
    if not platform.startswith(("linux-", "windows-", "macos-")):
        raise ValueError("platform must begin linux-, windows-, or macos-")
    files, packages = collect_sources(root)
    inputs = {relative: regular(root / relative) for relative in files}
    suffix = ".exe" if platform.startswith("windows-") else ""
    inputs.update({"bin/nofy" + suffix: regular(cli), "bin/nofyd" + suffix: regular(host)})
    if any(p.stat().st_size == 0 for p in inputs.values()):
        raise ValueError("empty package input")
    if any(output == p or output in p.parents for p in inputs.values()):
        raise ValueError("output contains an input")
    generated = materialize_preset_imports(root, packages, inputs)
    for relative in generated:
        inputs.pop(relative, None)
    all_entries = sorted({*inputs, *generated, "presets/index.json"})
    if len({p.casefold() for p in all_entries}) != len(all_entries):
        raise ValueError("case-colliding bundle paths are not portable")
    # Exclusive creation reserves the destination; failed bundles are deliberately
    # retained for inspection, never recursively deleted by this tool.
    output.mkdir()
    for relative, source in sorted(inputs.items()):
        destination = output / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        with source.open("rb") as src, destination.open("xb") as dst:
            shutil.copyfileobj(src, dst)
        destination.chmod(0o755 if relative.startswith("bin/") and not suffix else 0o644)
    for relative, data in sorted(generated.items()):
        destination = output / relative
        destination.parent.mkdir(parents=True, exist_ok=True)
        with destination.open("xb") as dst:
            dst.write(data)
        destination.chmod(0o644)
    write_json(output / "presets/index.json", preset_registry(MAIN_AGENT, "main-agent"))
    inventory = {"format": "nofy.main-agent-distribution/v1", "version": "0.3.0",
                 "kernel_version": kernel_version, "platform": platform,
                 "binary_metadata": "operator-supplied; compatibility not automatically proven",
                 "packages": packages, "files": all_entries}
    write_json(output / "inventory.json", inventory)
    write_json(output / MANIFEST, {"format": "nofy.sha256-manifest/v1", "files": {
        relative: {"sha256": digest(output / relative), "size": (output / relative).stat().st_size,
                   "executable": bool((output / relative).stat().st_mode & 0o111)}
        for relative in sorted([*all_entries, "inventory.json"])}})
    return verify(output)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", type=Path, help="verify an existing bundle, without executing binaries")
    parser.add_argument("--repo", type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument("--output", type=Path)
    parser.add_argument("--cli", type=Path)
    parser.add_argument("--host", type=Path)
    parser.add_argument("--kernel-version")
    parser.add_argument("--platform", help="explicit target, e.g. linux-x86_64-gnu")
    args = parser.parse_args(argv)
    try:
        if args.check:
            result = verify(args.check)
        else:
            for name in ("output", "cli", "host", "kernel_version", "platform"):
                if getattr(args, name) is None:
                    parser.error("--" + name.replace("_", "-") + " is required")
            result = assemble(args.repo, args.output, args.cli, args.host, args.kernel_version, args.platform)
        print(json.dumps({"verified": True, "version": result["version"], "platform": result["platform"]}))
        return 0
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(f"package-main-agent: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
