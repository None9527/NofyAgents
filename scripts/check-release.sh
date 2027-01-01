#!/usr/bin/env bash
set -euo pipefail

repository_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repository_root"

cargo fmt --all --check
python3 scripts/verify-format-blindspots.py
python3 scripts/verify-sqlite-journal.py
python3 scripts/verify-module-sync.py
python3 scripts/verify-native-sdk.py
# The single active product declaration is generated, not a parallel hand-maintained template.
preset_tmp="$(mktemp -d)"
trap 'rm -r -- "$preset_tmp"' EXIT
cargo run --locked -p nofy-agent-project --example main_agent_preset -- "$preset_tmp/source"
diff -r presets/main-agent "$preset_tmp/source"
rm -r -- "$preset_tmp"
trap - EXIT
cargo check --workspace --all-features --all-targets --locked
# Build the standalone sandbox daemon (`nofy-proc-daemon`), resident server (`nofyd`), and CLI
# before integration tests and contract verification run.
cargo build --locked -p nofy-sandbox -p nofy-server -p nofy-cli
python3 scripts/verify-contract.py
cargo test --locked \
  -p nofy-protocol \
  -p nofy-tool \
  -p nofy-fs \
  -p nofy-rhai-guard \
  -p nofy-test-support \
  -p nofy-agent-project \
  -p nofy-agent-client \
  -p nofy-agent-modules \
  -p nofy-task-experience \
  -p nofy-agent-executors \
  -p nofy-isolation \
  -p nofy-sandbox \
  -p nofy-tty-utils \
  -p nofy-sqlite-journal \
  -p nofy-cli
# Verify optional Rhai extension feature parity on executors and modules in addition
# to the zero-Rhai defaults verified above.
cargo test --locked -p nofy-agent-modules --features rhai
cargo test --locked -p nofy-agent-executors --features rhai
cargo test --locked -p nofy-agent-runtime --all-features --lib \
  --test sessions --test policy_floor --test child_cancel --test child_retry --test workflow_graph
cargo test --locked -p nofy-memory --all-features --lib --test consolidation_recovery --test unified_search
# A real kernel starts and serves the control plane through the command line.
bash scripts/smoke-kernel.sh
cargo test --locked -p nofy-agent-host --lib
# The explicitly bounded task tree must classify a live synchronous
# workflow ancestor charge as real exhaustion, not temporary capacity.
# Verify the exact integration case ran; Cargo can otherwise exit 0 on no match.
host_budget_test=budget::single_file_budget_is_portable_and_shared_workflow_limits_survive_resume
host_budget_result="$(cargo test --locked -p nofy-agent-host --features rhai-extensions --test http "$host_budget_test" -- --exact)"
printf '%s\n' "$host_budget_result"
grep -Fx "test $host_budget_test ... ok" <<<"$host_budget_result" >/dev/null
source "$repository_root/scripts/release-assertions.sh"
api_test=real_api_enforces_scopes_and_pure_preview_then_runs_edited_releases_in_one_process
disconnect_test=accepted_http_request_survives_server_disconnect_and_reopen_before_worker_dispatch
run_http_tests "$api_test" "$api_test"
run_http_tests "$disconnect_test" "$disconnect_test"
run_http_tests session_policy:: \
  session_policy::declared_rules_and_session_http_controls_share_exact_replay_and_quiescent_boundary \
  session_policy::malformed_policy_output_rejects_start_without_dispatch_and_can_be_queried_without_instance \
  session_policy::programmed_session_factory_runs_in_real_loader_and_keeps_frozen_source_after_reopen \
  session_policy::rejected_turn_releases_fifo_from_its_receipt \
  session_policy::session_titles_skip_governed_models_and_require_a_completed_response
run_http_tests credentials:: credentials::live_credential_api_rotates_without_republishing_and_never_exports_values
# Pin the exact test name: Cargo succeeds on a filter matching zero tests.
edit_test=loader::images::workspace_files::cancelled_l2_edit_preserves_file_and_exactly_one_matching_budget_receipt
edit_result="$(cargo test --locked -p nofy-server --test http "$edit_test" -- --exact)"
printf '%s\n' "$edit_result"
grep -Fx "test $edit_test ... ok" <<<"$edit_result" >/dev/null
cargo test --locked -p nofy-agent-eval
# Verify true zero-Rhai, zero-Memory minimal `nofyd` build & core native suites.
cargo build --locked -p nofy-server --no-default-features
cargo test --locked -p nofy-server --no-default-features --lib --test main_agent --test dev_proxy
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
