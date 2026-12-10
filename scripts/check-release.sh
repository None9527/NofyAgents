#!/usr/bin/env bash
set -euo pipefail

repository_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repository_root"

cargo fmt --all --check
python3 scripts/verify-format-blindspots.py
python3 scripts/verify-sqlite-journal.py
python3 scripts/verify-module-sync.py
cargo check --workspace --all-features --all-targets --locked
# Build the standalone sandbox daemon (`nofy-proc-daemon`), resident server (`nofyd`), and CLI
# before integration tests and contract verification run.
cargo build --locked -p nofy-sandbox -p nofy-server -p nofy-cli
python3 scripts/verify-contract.py
cargo test --locked \
  -p nofy-protocol \
  -p nofy-tool \
  -p nofy-fs \
  -p nofy-test-support \
  -p nofy-agent-project \
  -p nofy-agent-client \
  -p nofy-agent-modules \
  -p nofy-agent-executors \
  -p nofy-isolation \
  -p nofy-sandbox \
  -p nofy-tty-utils \
  -p nofy-sqlite-journal \
  -p nofy-cli
cargo test --locked -p nofy-agent-runtime --all-features --lib --test sessions
cargo test --locked -p nofy-memory --all-features --lib --test consolidation_recovery --test unified_search
# A real kernel starts and serves the control plane through the command line.
bash scripts/smoke-kernel.sh
cargo test --locked -p nofy-agent-host --lib
cargo test --locked -p nofy-agent-host --test http real_api_enforces_scopes_and_pure_preview_then_runs_edited_releases_in_one_process -- --exact
cargo test --locked -p nofy-agent-host --test http accepted_http_request_survives_server_disconnect_and_reopen_before_worker_dispatch -- --exact
cargo test --locked -p nofy-agent-host --test http session_policy::
cargo test --locked -p nofy-agent-host --test http credentials::
cargo test --locked -p nofy-agent-eval
cargo test --locked -p nofy-server --lib --bins --test crash_reconciliation --test dev_proxy --test http_security --test kernel_sdk --test main_agent --test ops_lifecycle
python3 -m unittest discover -s scripts/tests
# L1-L4 frozen benchmark deterministic replay + real sandbox verifier + baseline regression gate.
python3 scripts/run-benchmarks.py --mode replay

# Sandbox acceptance: real namespaces, cgroups and seccomp under a delegated
# cgroup. It needs a systemd user manager that grants Delegate=yes. Probe that
# first; when it is missing, say what was skipped instead of dropping the core
# security checks silently. Set NOFY_REQUIRE_SANDBOX=1 to make a skip an error.
if systemd-run --user --scope -p Delegate=yes true >/dev/null 2>&1; then
  cargo test --locked -p nofy-server --test process_tree
else
  message="SKIPPED sandbox acceptance (nofy-server --test process_tree): no systemd user manager with cgroup delegation"
  if [ "${GITHUB_ACTIONS:-}" = true ]; then
    echo "::warning title=Sandbox acceptance skipped::$message"
  else
    echo "$message" >&2
  fi
  if [ "${NOFY_REQUIRE_SANDBOX:-0}" = 1 ]; then
    exit 1
  fi
fi

python3 scripts/verify-framework-boundaries.py
python3 scripts/verify-lint-ratchets.py
python3 scripts/verify-platform-welds.py
