#!/usr/bin/env python3
"""Run the native SDK from a real downstream normal dependency graph."""
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]

def packages(path):
    return {(p["name"], p["version"], p.get("source"))
            for p in tomllib.loads(path.read_text(encoding="utf-8"))["package"]}

def main():
    with tempfile.TemporaryDirectory(prefix="nofy-native-sdk-") as tmp:
        folder = Path(tmp)
        executor = json.dumps(str(ROOT / "crates/nofy-agent-executors"))
        test = json.dumps(str(ROOT / "crates/nofy-agent-executors/tests/native_sdk.rs"))
        (folder / "Cargo.toml").write_text(f"""
[package]
name = "nofy-native-sdk-consumer"
version = "0.0.0"
edition = "2024"
[workspace]
[features]
rhai = ["nofy-agent-executors/rhai"]
[dependencies]
nofy-agent-executors = {{ path = {executor}, default-features = false }}
serde_json = "1"
tokio = {{ version = "1", features = ["macros", "rt-multi-thread"] }}
tokio-util = {{ version = "0.7", features = ["rt"] }}
[[test]]
name = "native_sdk"
path = {test}
""", encoding="utf-8")
        shutil.copyfile(ROOT / "Cargo.lock", folder / "Cargo.lock")
        env = dict(os.environ)
        env.setdefault("CARGO_TARGET_DIR", str(ROOT / "target"))
        env.setdefault("RUSTUP_TOOLCHAIN", tomllib.loads((ROOT / "rust-toolchain.toml").read_text(encoding="utf-8"))["toolchain"]["channel"])
        graph = subprocess.check_output(
            ["cargo", "tree", "-e", "normal,dev"], cwd=folder, env=env, text=True)
        # The native-only SDK must not force in optional script, metadata
        # locking or durable database implementations.
        forbidden = sorted(set(re.findall(
            r"\b(rhai|fs2|rusqlite|libsqlite3-sys|nofy-sqlite-journal|sqlx(?:-[\w-]+)?) v\d",
            graph,
        )))
        if forbidden:
            raise SystemExit(f"downstream native SDK dependency graph contains optional implementations: {forbidden}")
        unexpected = packages(folder / "Cargo.lock") - packages(ROOT / "Cargo.lock")
        if unexpected != {("nofy-native-sdk-consumer", "0.0.0", None)}:
            raise SystemExit(f"downstream lockfile drift: {unexpected}")
        print("downstream native SDK graph: no Rhai, fs2 or database drivers; dependencies match repository lock", flush=True)
        subprocess.run(["cargo", "test", "--locked", "--test", "native_sdk"],
                       cwd=folder, env=env, check=True)

if __name__ == "__main__":
    main()
