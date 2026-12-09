"""Stateful interactive PTY canary process for nofy-proc-daemon survival verification."""

from __future__ import annotations

import os
import sys


def main() -> int:
    token = sys.argv[1] if len(sys.argv) > 1 else "S6_PTY_TOKEN"
    pid = os.getpid()
    counter = 0
    sys.stdout.write(f"CANARY_READY pid={pid} token={token} counter={counter}\n")
    sys.stdout.flush()

    for raw in sys.stdin:
        cmd = raw.strip().upper()
        if not cmd:
            continue
        if cmd == "INC":
            counter += 1
            sys.stdout.write(f"CANARY_INC pid={pid} counter={counter}\n")
            sys.stdout.flush()
        elif cmd == "PING":
            sys.stdout.write(f"CANARY_PONG pid={pid} token={token} counter={counter}\n")
            sys.stdout.flush()
        elif cmd == "STATUS":
            sys.stdout.write(f"CANARY_STATUS pid={pid} token={token} counter={counter}\n")
            sys.stdout.flush()
        elif cmd == "QUIT":
            sys.stdout.write(f"CANARY_BYE pid={pid} counter={counter}\n")
            sys.stdout.flush()
            return 0
        else:
            sys.stdout.write(f"CANARY_ERR unknown={cmd}\n")
            sys.stdout.flush()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
