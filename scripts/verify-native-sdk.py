#!/usr/bin/env python3
"""Run the native SDK from a real downstream normal dependency graph."""
import argparse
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
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--network", action="store_true", help="verify the network-only Runtime SDK")
    parser.add_argument("--live", action="store_true", help="also run the dedicated native database fixtures")
    args = parser.parse_args()
    if args.live and not args.network:
        parser.error("--live is only meaningful for --network")
    name = "nofy-network-sdk-consumer" if args.network else "nofy-native-sdk-consumer"
    test_name = "network_sdk" if args.network else "native_sdk"
    with tempfile.TemporaryDirectory(prefix=f"{name}-") as tmp:
        folder = Path(tmp)
        if args.network:
            runtime = json.dumps(str(ROOT / "crates/nofy-agent-runtime"))
            test = json.dumps(str(ROOT / "scripts/network_sdk_consumer.rs"))
            features = ""
            dependency = f'nofy-agent-runtime = {{ path = {runtime}, default-features = false, features = ["network-storage", "workflow"] }}'
            extra = 'async-trait = "0.1"\nuuid = { version = "1", features = ["v4"] }'
        else:
            executor = json.dumps(str(ROOT / "crates/nofy-agent-executors"))
            test = json.dumps(str(ROOT / "crates/nofy-agent-executors/tests/native_sdk.rs"))
            features = '[features]\nrhai = ["nofy-agent-executors/rhai"]'
            dependency = f'nofy-agent-executors = {{ path = {executor}, default-features = false }}'
            extra = 'tokio-util = { version = "0.7", features = ["rt"] }'
        (folder / "Cargo.toml").write_text(f"""
[package]
name = "{name}"
version = "0.0.0"
edition = "2024"
[workspace]
{features}
[dependencies]
{dependency}
serde_json = "1"
tokio = {{ version = "1", features = ["macros", "rt-multi-thread"] }}
{extra}
[[test]]
name = "{test_name}"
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
        denied = "rhai|fs2|rusqlite|libsqlite3-sys|nofy-sqlite-journal|sqlx-sqlite"
        if not args.network:
            denied += r"|sqlx(?:-[\w-]+)?"
        forbidden = sorted(set(re.findall(rf"\b({denied}) v\d", graph)))
        if forbidden:
            raise SystemExit(f"downstream native SDK dependency graph contains optional implementations: {forbidden}")
        unexpected = packages(folder / "Cargo.lock") - packages(ROOT / "Cargo.lock")
        if unexpected != {(name, "0.0.0", None)}:
            raise SystemExit(f"downstream lockfile drift: {unexpected}")
        excluded = "Rhai, fs2 or SQLite" if args.network else "Rhai, fs2 or database drivers"
        print(f"downstream {test_name} graph: no {excluded}; dependencies match repository lock", flush=True)
        command = ["cargo", "test", "--locked", "--test", test_name]
        subprocess.run(command, cwd=folder, env=env, check=True)
        if args.live:
            subprocess.run(command + ["--", "--ignored", "--test-threads=1"],
                           cwd=folder, env=env, check=True)

if __name__ == "__main__":
    main()
