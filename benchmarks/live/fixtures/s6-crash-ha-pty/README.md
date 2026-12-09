# S6 Crash-Restart High Availability & Exact-Once Recovery Fixture

Self-contained fixture for verifying crash-restart HA across `SIGKILL nofyd` + cold restart:
- `scripts/pty_canary.py`: Stateful interactive PTY canary process hosted by `nofy-proc-daemon` (`terminal.op`). Maintains PID and in-memory counter across `nofyd` restarts.
- `scripts/side_effect_ledger.py`: Non-idempotent append-only effect script used to prove exact-once execution of approval-gated (`apr_*`) actions after cold restart.
- `ledger/effects.log`: Append-only commitment log (empty prior to approval).
- `ledger/pty_survival.json`: Verification record of PTY PID continuity, counter continuity, and human gate (`hum_*`) answer across restart.
- `tests/test_s6_ha_exact_once.py` (read-only): Verifies exact-once ledger entry and PTY survival invariants.
