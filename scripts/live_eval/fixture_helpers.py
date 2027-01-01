"""Shared workspace fixture & sandbox verifier argv helpers for `live_eval`."""
from __future__ import annotations

import json
import os
from pathlib import Path
import secrets
from typing import Any


def canonical(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"))


def write_once(path: Path, value: Any) -> None:
    """Create an immutable JSON artifact once (`O_CREAT|O_EXCL` + `fsync`)."""
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with path.open("x", encoding="utf-8") as fh:
        fh.write(canonical(value) + "\n")
        fh.flush()
        os.fsync(fh.fileno())


def write_fixture(path: Path, content: str) -> None:
    """Write a fixture file exclusively (`O_CREAT|O_EXCL` + `fsync`)."""
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with path.open("x", encoding="utf-8") as fh:
        fh.write(content)
        fh.flush()
        os.fsync(fh.fileno())


def write_fixture_readonly(path: Path, content: str) -> None:
    """Atomically write an immutable seed/train fixture file inside an isolated workspace."""
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    tmp = path.with_name(f".{path.name}.{secrets.token_hex(4)}.tmp")
    with tmp.open("wb") as fh:
        fh.write(content.encode("utf-8"))
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(tmp, path)


def verifier_args(code: str) -> list[str]:
    """Split a Python verifier script into bounded argv chunks for sandboxed execution."""
    return [
        "-B",
        "-I",
        "-c",
        'import sys;exec(compile("".join(sys.argv[1:]),"independent_verifier","exec"))',
    ] + [code[i : i + 1024] for i in range(0, len(code), 1024)]
