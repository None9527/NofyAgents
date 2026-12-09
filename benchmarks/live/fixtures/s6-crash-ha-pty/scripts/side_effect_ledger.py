"""Append-only side-effect recorder used to verify exact-once execution across crash restart."""

from __future__ import annotations

import os
from pathlib import Path
import sys


def main() -> int:
    if len(sys.argv) < 2 or not sys.argv[1].strip():
        sys.stderr.write("usage: side_effect_ledger.py <token>\n")
        return 2
    token = sys.argv[1].strip()
    root = Path(__file__).resolve().parent.parent
    log_path = root / "ledger" / "effects.log"
    log_path.parent.mkdir(parents=True, exist_ok=True)
    with open(log_path, "a", encoding="utf-8") as fh:
        fh.write(f"APPROVAL_COMMITTED:{token}\n")
        fh.flush()
        os.fsync(fh.fileno())
    sys.stdout.write(f"COMMITTED:{token}\n")
    sys.stdout.flush()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
