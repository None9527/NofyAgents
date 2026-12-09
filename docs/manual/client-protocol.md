# Web and desktop client protocol (`nofy.kernel/v2`)

The browser, desktop shells, CLI (`nofy`), MCP (`nofy mcp`), and in-process `tool.kernel_sdk` share the single server-authoritative **`nofy.kernel/v2`** HTTP/SSE contract defined in `crates/nofy-protocol` (contract revision `2.0`). There is no separate `v1` compatibility protocol, no `EventEncoding::Exact`, and no `*_json` double-encoded string carriers.

## Discovery and authentication

Authenticate with `Authorization: Bearer <token>` and read `GET /api/v1/protocol` (requires `read`). The response carries `protocol: "nofy.kernel/v2"`, `contract_revision: "2.0"`, active caller scopes, registered factory descriptors, extension metadata (`presets`, `repositories`), the 43 `OperationSpec` routes, and the 2 SSE stream declarations.

Use a fetch-based SSE reader with `Authorization: Bearer …`, `Accept: text/event-stream`, and an `AbortController`. Never put access tokens in URLs or logs.

## Exact integer wire representation (`ExactU64`)

All revision numbers, event cursors, and generation counters use native JS-safe **`ExactU64`** canonical decimal strings (`"^(0|[1-9][0-9]*)$"`). Never convert a cursor or revision to a JavaScript `Number`; compare with `BigInt` or canonical decimal ordering.

## SSE streams and reconnect

The kernel mounts exactly 2 SSE streams under `read`:

- `GET /api/v1/runs/{id}/stream` (SSE event `runtime`): streams committed native runtime events with exclusive decimal `after` / `Last-Event-ID` cursor resumption.
- `GET /api/v1/workspace/changes` (SSE event `workspace`): streams coalesced `{sessions, runs}` invalidation notifications so clients reconcile from authoritative snapshots.

Both streams emit native JSON objects directly (no `encoding=exact` query flag and no `event_json` double-encoding). Reconnect reads with bounded backoff, and never auto-retry writes without keeping the original `idempotency_key`.

## Optimistic locking, idempotency, and short-ID recovery

- **Optimistic locking (`expected_revision`)**: destructive mutations (`project.delete`, `release.deploy` with `rollback: true`, `policy.revoke`, `credential.delete`) require explicit `expected_revision`. Non-destructive mutations may omit `expected_revision` for single-shot optimistic commit and receive `409 conflict` with `details.current_revision` on mismatch.
- **Idempotency (`idempotency_key`)**: idempotent write operations accept optional `idempotency_key`; when omitted, `nofy-agent-client` mints a UUIDv7 key and echoes it in `refs.idempotency_key`.
- **Bounded inspection & short-ID control**: `GET /api/v1/runs/{id}` accepts strictly `view=status|result|recovery` (no unbounded `full` tree dump). The `recovery` view issues digest-bound short IDs (`approval_id`, `gate_id`, `ticket_id`) consumed by `POST /api/v1/runs/{id}/control` (`cancel | resume | approve | human | retry_model | reconcile | amend_budget | abandon`). `approve` defaults `continue_run: true` for atomic approve-and-resume.

## Verification

Run `python3 scripts/verify-contract.py` to verify 1:1 route bijection across `nofy-agent-host`, `nofy-server`, and `nofy-agent-eval`, plus `ErrorCode` ↔ HTTP status ↔ CLI exit code closure and single-track anti-regression bans.
