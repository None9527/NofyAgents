# Runtime storage authority: backend migration plan

Status: SQLite, PostgreSQL and MySQL implement the complete typed RuntimeAuthorityPort and the same Host assembly. The native Host is explicitly selected with a trusted database credential and separately bound deployment/catalog identity. Native scheduler fencing, declaration admission and durable retirement recovery have local real-service acceptance; the release remains gated on CI including PG17, MySQL8.4 and platform verification. Native physical relocation and distributed multi-Host scheduling are not supported. Network Eval storage is separate.

## Boundary discovered in source

The runtime default feature set does not include SQLite; the durable Host does.
More than twenty components implement methods on SqliteStore. Do not hide a
universal SQL transaction or connection pool behind a trait. Separate domain
read ports from mutation commands. One authority must preserve the original
coupled operations, although its own schema and indexes may differ.

In durable.rs, transaction_scoped acquires a placement permit, applies query_only,
starts the transaction, checks the admission marker, validates retention/commit
scopes and placement fence, resolves affected event roots, commits, then
publishes observer notifications. Dropping any is a semantic change.

| Domain | Existing code | Invariant |
|---|---|---|
| Lease + checkpoint | durable.rs acquire/renew/release/save_guarded, placement/fence | Owner/fence/expiry and checkpoint revision CAS; no writes from retired authority. |
| Run/job/session admission | supervisor/storage.rs begin_run, supervisor/jobs/managed/sessions | Active run assignment, execution snapshot/composition pin, command identity and checkpoint adoption. |
| Mailbox/commands | mailbox/sqlite.rs; supervisor/jobs/managed/actions.rs | Ordered/idempotent inputs and leased claim/ack/cancel; no false acknowledgement. |
| Governance | governance/sqlite.rs; managed/actions.rs amend_budget | Same authority identity for reserve, claim, settlement and receipt; unknown effects stay unknown. |
| Approval + continuation | supervisor/scoped_approvals.rs, storage.rs, jobs/managed | Persist choice, scope, continuation under proper fence; races must not repeat execution. |
| Recovery/reconciliation | supervisor/reconciliation, tasks/cancelled_model.rs | Compare original run, release, effect identity and evidence before recovery. |
| Event evidence | supervisor/storage.rs record_events_batch and events; durable/observe.rs | Append under lease; monotonic committed cursors, root lineage, durable payload; notification is a hint. |
| Retention/placement | durable/retention, durable/placement, durable/transport.rs; Host runtime_history | Admission and authority handoff must be atomic with durable state; logical snapshot and fenced activation. |

## Lifecycle observation rail (2026-12-24)

The SQLite action receipt endpoint resolves a work/root identity and reads
the durable management command. Those pure reads, and the scheduler's
managed queue/action projections, previously used the same
`transaction_scoped` / BEGIN IMMEDIATE rail as mutations. A poll therefore
claimed the writable connection and traversed mutation-side commit
machinery even when it performed no write.

The management poll, job/status queue reads, work identity resolution,
abandonment lookup, recovery target views and native budget-page reads
now use the existing query-only read connection with a deferred
transaction. Placement/admission checks, original receipt digests and
native query bounds remain in place. Actual lease acquisition, native
command admission/claim/ack, reconciliation and settlement remain on the
fenced mutation rail; a SELECT result cannot grant execution authority.
The network authority contracts have not changed.

The local regression holds a reserved native write transaction while
reading a real initialized managed job, pending abandonment command and
the lifecycle projections. The reads must finish before the held writer
is released, commit zero additional write transactions, and leave the
original management command available for its exact native result. This
verifies a real contention boundary without relaxing any Host management
deadline. A Windows CI Hook-recovery timeout motivated examination of the
poll path, but the write-rail reuse alone does not establish the cause of
that particular timeout.

## First mutation boundary: leased execution state

- The backend-neutral LeaseAuthority contract produces one fenced state carrying
  Checkpointer, InputInbox and BudgetStore capabilities. The supervised root
  execution uses it to acquire/renew/release and bind the state. Existing SQLite
  hooks and compound control transactions still use the concrete native store.
- A lease belongs to its logical storage authority, not just key, owner and fence.
  SQLite binds the logical identity to every runtime connection (including
  dedicated reads and placement reopens), validates it in the same transaction
  as lease/fence/expiry and rejects foreign lease release. Legacy guarded callers
  receive the same checks. No schema or checkpoint format change.
- The unplaced identity remains the existing absolute path; placed stores use
  their established logical identity. This is not a replacement for placement
  retirement, backup/restore fencing, or an immutable database-generation ID.
  Separate capability methods do not imply a distributed transaction.
- Network backends must provide their own atomically issued proof and check
  durable expiry using authoritative database time. Their schema and locking
  design remain open. A shared contract must prove that a stale or foreign
  proof cannot modify checkpoints, consume mailbox input or mutate budgets.

## Current authority cutover (2026-12-23, local checkpoint)

- Execution/session admission, queue/job claims, cancel/ack, work/child
  control, approvals, budget amendment and tool recovery now use typed
  commands. Original wire formats and exact command/release identities are
  retained. Child evidence and root reactivation are committed together.
- Event append and primitive Hook effect admission, replay, settlement and
  reconciliation route through fenced commands. A currently valid lease for
  another active root cannot append events or settle Hook evidence. Existing
  native checkpoints and budget receipt formats remain unchanged.
- Verified in WSL: 120 Runtime unit tests, 67 deterministic integration
  cases, 5 workflow Hook tests, 75 Host HTTP tests before Hook extraction
  and 10 targeted Host Hook crash/recovery tests after it. Clippy across
  Runtime, Host, Eval and Server passed. No claim of Windows/macOS verification
  of these local changes yet.
- Attached model cancellation now has a typed settlement command in the
  local checkpoint. WSL broad regression passed (120 unit, 67 matrix, 10 child
  cancellation, 19 child retry, 7 model recovery). A focused fixture also
  verified accepted provider evidence, stale/foreign lease rejection, wrong
  checkpoint/epoch/receipt rejection, and exact once-only model/child settlement.
- Supervisor, worker, Host HTTP/control paths, approval/budget factories,
  session titles, Eval and memory admission now share a single erased
  RuntimeHandle. Real SQLite Host HTTP (75), SDK (3), no-default contract
  compilation and cross-crate Clippy passed. The native SQLite handle remains
  separate for physical placement/history and retention inspection only.
- Native PostgreSQL/MySQL lease, checkpoint and budget substrate is now
  implemented. Seven real-service WSL contract cases passed with PostgreSQL
  18.7 and MySQL 8.4.13. PostgreSQL 17 + MySQL 8.4 CI is prepared but not yet
  run from this local commit. See runtime-network-adapter.md for exact scope.
- Native plain Program run/job/mailbox/child/event commands, non-session
  managed admission/action settlement, and root/thread approvals now use
  native transactions. Runtime ports are incomplete; no network Host yet.
- Native session/work, administrative sealing, tool/model/Hook recovery,
  compound budget amendment, bounded governance queries and commit-only
  notification hints are implemented. Real dual-engine tests include
  shared-Supervisor execution through RuntimeHandle.
- Native declaration admission, durable retained-owner evidence, maintenance
  exclusion, local/DB retirement recovery and explicit Host backend
  selection now use the same authority. Real Host tests exercise identical
  HTTP session/replay, budget continuity, workflow and approval flows.
  Existing SQLite behavior remains separate from physical native database
  placement. Remaining: the release CI/platform gate and explicitly deferred
  native relocation/cluster support. Do not infer a released milestone from
  local results alone.

## Implementation order

1. Observation: extract a read port for committed root events, execution records and child lineage. Validate root,
   version, limit and strict cursor order at the consumer. First consumers are the Host's read-only history port and
   Eval trace, attached exchange and read fallback. No SQL dependency in this
   interface. Do not assume SQL sequence allocation order equals commit order.
2. Model mutations: inventory each operation and touched tables; freeze typed
   commands, receipts and error semantics. Co-locate coupled groups in one
   authority with lease, budget, mailbox and event writes fenced there.
3. Extract SQLite incrementally: move each group into its native implementation
   and route real Supervisor/Host callers through it. Preserve existing
   transactional behavior and physical migration implementation.
4. Network backends: native PG/MySQL transactions/indexes; concurrency,
   authoritative time, durable fencing, commit-uncertainty reconciliation and
   cursor serialization. No process-local mutex as distributed coordination.
5. Shared backend tests: real processes/pools; lost lease, cancel/claim,
   lost commit response, replay, migration/rollback and retention of protected
   release state. Successful Eval or driver connection establishes none of
   these Runtime guarantees.

Desktop defaults remain independent of a network database. Rebuildable
projections, retrieval and artifacts can be heterogeneous without distributed
transactions. Do not split tightly coupled runtime mutations across unrelated
databases merely to expose more adapters.
