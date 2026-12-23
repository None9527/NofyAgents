# Runtime storage authority: backend migration plan

Status: the validated read ports and initial leased execution-state contract
are implemented. SQLite remains the canonical Runtime implementation; network
Eval storage is separate and does not imply network Runtime support.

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
