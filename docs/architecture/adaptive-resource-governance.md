# Adaptive Resource Governance

Status: adaptive resource governance implementation under final native and cross-platform validation. This document separates the intended architecture from explicitly bounded exceptional paths.

## Product contract

Nofy Agent is the only official Agent. The default user experience requires a goal,
not a resource plan. The model can choose direct execution, split independent
work, request verification, cancel unhelpful branches, or continue productive
work. No additional model or mandatory planning pass is introduced. SDK and
Eval users can impose explicit finite ceilings; those ceilings are not default
product controls.

Separate three concepts:

- **Authority:** cumulative explicitly authorized spending/usage, based on a
  durable task identity and optional wider owner authority.
- **Capacity:** finite resource permits, model/provider limits, rate limits,
  actual worker capacity and memory. Temporary contention is not exhaustion.
- **Progress:** evidence and judgment about work, owned by the Main Agent.
  Repeated technical failures, uncertain effects and cancellation are factual
  signals; semantic merit is not a fixed counter.

Default execution meters resources even with no business quota. A local limit
is optional, expressed as a nullable positive integer rather than an arbitrary
large integer. Existing explicit locked definitions keep their bound. Existing
technical constraints on input sizes, graph validation, transport retries,
credential policy, cancellation and isolation remain independent.

## Task authority and recovery

- Identify the task through Host admission, not a model-generated identifier,
  session name, agent instance, workflow node, or a model's estimate.
- Active steering, follow-up input to an owned execution, attached children,
  resumed or retry attempts, and delegated background work inherit its task
  authority. Accepting a genuinely new independent user task creates a new
  authority, never creation of a new child or reset of a model loop.
- A completed task followed by a separately accepted new user request can
  start a new task. A continuation relationship to an earlier task is carried
  by trusted admission, not inferred from arbitrary task names or by permitting
  model tools to mint authority. A live task's input stays on its existing
  mailbox/control rail. The session remains a conversation history boundary;
  it is not necessarily a lifetime spending boundary.
- Persist the selected resource root in the same transaction as job/ownership
  admission or as the fenced execution binding before any external operation.
  Every backend must recover the exact original authority from that binding
  without resolving mutable current session state. Immutable receipt identity
  and a historical execution's existing scope must not change on upgrade.
- A background child's own thread ID is a scheduling address, not a new
  resource scope. Resolve the origin from fenced ownership; persist the
  inherited binding so pruning a terminal work ownership row cannot change
  future receipt attribution. A child's lack of a local governance module
  cannot bypass the parent/Host authority. Carry inherited profile identity
  and trusted bounds, not merely a new run ID.
- Explicit inherited limits cannot be relaxed by authoring a different Agent,
  switching a release, changing scope aliases, or omitting settings.
  Account/project authority, where explicitly installed, remains cumulative
  across independent tasks.
- Keep the old durable execution and ledger records, and use the same engine
  for new bindings and historical data. Do not invent a second scheduler,
  second product, or a silent reset of previously charged work.

## Admission and scheduling

Use existing Runtime authority and BudgetStore business transactions. A
reservation for one physical request must check all applicable authority
scopes atomically in the same store; no partial durable reservation if another
scope denies the batch. No database transaction is held across external model
or tool execution.

An irreducible explicit bound (confirmed use plus next admitted upper bound)
exceeding a hard ceiling is a typed task stop. A temporary conflict because
live reservations consume the remaining availability is a capacity wait if
those reservations can settle; wait with cancellation and wake on change.
Unknown dispatch/charge state requires reconciliation, not optimistic release
or endless retry. A native, explicitly bounded operation claim tracks a
short worker heartbeat under its exact persisted lease fence; contention can
wait across Host processes while that proof remains current. A missing or
expired proof never frees the reservation. The liveness proof does not attest
remote provider termination or provider-wide independent-task capacity.
A background child's logical slot settles with the original native terminal
job in one transaction, not with worker loss, pause or retry; separately
unresolved provider and tool effects remain untouched. Permit release and durable charge reconciliation are separate.
If waiting descendants would occupy all worker permits their parents need,
release only the appropriate physical execution permit; do not discard their
logical ownership or durable effect reservations.

Use actual provider/model admission bounds, including tool definitions, history
and media. If an exact upper bound is unavailable, keep conservative bounds
or reject a request against an explicit hard token ceiling; never promise a
hard cap based on an approximate tokenizer or estimated currency. For the programmed model adapter, the connection's declared endpoint maxima are
the only token reservation source; a protocol's requested output cap alone
is not a proven maximum. No tokenizer or remote preflight is introduced. A
connection declaration must describe the actual deployment, including all
supported modes, not a desired response size. Request
retries, malformed/truncated tool responses and confirmed usage are accounted
for separately, without executing incomplete tool batches.

Long task operation records use individually keyed receipts, checked
cumulative counters, and bounded pagination rather than an 8,192-operation
business quota. Unmetered model receipts use per-attempt checkpoints, with
read-only legacy aggregate lookup; an accepted original receipt is not replayed
as a new dispatch. Exceptional retry-command and operator-reconciliation
journals still have explicit storage-size bounds; archival/compaction of these
management records must preserve accepted identities and unresolved claims. A storage-size threshold is not
a business quota. Preserve outcome/effect identity and cumulative consumption;
unsettled records cannot be pruned as if they were receipts.

A resumable workflow/controller's own admitted tool charge cannot be
released by waiting for its synchronous descendant. If the confirmed usage
plus these live ancestor charges already exhausts the explicit tool-call
limit, report budget exhaustion rather than an unresolved-capacity pause.
The causal proof exists only for the executing controller stack; a stale
copied context, unrelated controller, or crash claim cannot prove this.
The durable reservation/receipt still remains exactly as before.

## Main Agent resource awareness

Feed meaningful resource changes and typed failures into the existing task
context alongside observed work progress. The optional `context.resource_status`
source observes existing applicable authorities, without querying model
providers or adding a model call. It emits nothing for a fresh unconstrained
task, reports only compact charged/outstanding counters and meaningful limits
after work, does not sum multiple floors, and does not claim that reservations
prove live progress or actual billing. Prepared requests retain the original
observation; the actual admission checks the authoritative current store.
Do not append the entire ledger
every step, invent an extra budget agent, or introduce a mandatory reflection
model call. Default acts without asking budget settings. If an explicit
authorization is reached, preserve work and tell the user the actual reason
and remaining useful work rather than requesting arbitrary new per-agent caps.

## Stage exit tests

1. Default productive root and children complete beyond old step, call and
   child caps; bounded developer definitions still stop exactly at declared
   limits. One-step tasks require no added model calls.
2. Separately authorized tasks and continuations have the intended scope;
   attached and background children, nested workflows, retries, cancellation,
   crash/restart and release changes cannot escape a parent/owner ceiling.
   Verify persistence and exact receipts with the same tests on SQLite,
   PostgreSQL, MySQL.
3. Capacity contention waits and wakes, no ancestor deadlock, cancellation
   works, all-applicable-scope admission is atomic, true exhaustion differs
   from temporary or unknown reservations.
4. Unknown model/external effects remain unresolved until verified, no double
   dispatch or charge, cumulative totals survive replay and long ledgers; old
   locked releases remain importable and explicit historical limits meaningful.
5. The sole Main Agent preset is reproducible and default has no arbitrary
   business caps. Explicit Eval envelopes remain hard and separate from the
   product default. All three native CI platforms validate the exact stage.
6. Real-model evaluation is a separate approved campaign, with fixed tasks,
   independent verification, quality, latency, resource use and intervention
   count (especially no unnecessary budget questions). Do not treat cost-only
   wins or partial completion as quality wins.
