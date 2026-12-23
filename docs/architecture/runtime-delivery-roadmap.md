# NofyAgents kernel delivery roadmap

Deliver at capability milestones, not at the granularity of an interface, a
table, or a small commit. Intermediate commits remain useful locally for review
and rollback, but are not product releases. Report the completed milestone,
its executable acceptance evidence, and any remaining blocker. Do not repeatedly
run the whole CI matrix for cosmetic changes or partial interfaces.

## Starting point (2026-12-23)

- The isolated RC fixes native Windows workspace failures. Linux gates and
  Windows full tests passed; macOS check/control plane passed, with full tests
  and Client canceled by hosted ARM64 capacity. That is a release acceptance
  hole, not a code failure. Preserve the exact RC SHA independently.
- Eval has an actual SQLite + PostgreSQL 17 + MySQL 8.4 implementation, with
  independent connection tests and Host promotion/rollback/restart tests.
  This is **Eval storage**, not a distributed runtime.
- Runtime read evidence and the fenced leased-state contract exist and SQLite
  remains the only durable Runtime adapter. Supervisor, managed commands and
  recovery still contain SQLite transactions. The Host still constructs a
  concrete SQLite store. Do not market this as full multi-database Runtime.
- A source inventory found 32 non-test Rust files importing/using rusqlite
  in Runtime and roughly 440 SQL-operation tokens across persistence,
  supervisor, governance, mailbox and recovery. A thin CRUD/SQL facade or
  another read adapter does not solve this. The issue is the unit of commit.

## Milestone 1 — Storage Runtime 1.0 (current work)

**Deliverable:** one actual Runtime + Host that can be started with SQLite,
PostgreSQL, or MySQL as its authoritative durable state; default SQLite keeps
existing local operation. A single Host instance uses exactly one runtime
authority; Eval storage may be independently selected. No distributed write
transaction across heterogeneous stores.

This is one large delivery, with three internal implementation blocks:

### A. Generalize the entire durable execution/control plane

1. Move serialized domain contracts (runs, jobs, sessions/branches, work,
   approvals, recovery, mailbox, budget and evidence) to SQLite-independent
   modules. Keep old paths as re-exports; version, JSON, IDs and semantics remain
   compatible. The public API should compile without database drivers.
2. Define the authority's complete typed command/reply and read surface.
   Separate runtime orchestration/validation from persistence-owned atomic
   commands; a capability operation, not a table, is the boundary.
3. Cut over **all** Supervisor paths together: start/resume/finish/terminal
   receipt, worker admission/lease renewal, session turn/fork/reconfigure,
   work/child lifecycle, human decisions, cancel/steer/follow-up, governance,
   evidence/recovery. Move raw SQL closures and SQLite error classification
   behind its adapter. Do not expose a generic SQL transaction to the Agent,
   Host, or plugin.
4. Supervisor has one authoritative backend instance and one lease proof per
   execution. Domain traits may be factored, but can never select independent
   transactional databases for coupled writes. Prefer internal associated types
   where needed; erase backend choice only at Host assembly rather than spreading
   database kinds through business modules. Existing SQLite uses the same
   public command paths as alternative databases.
5. Retention/placement is a separate authority-maintenance capability:
   do not make SQL backup/copy semantics the common runtime contract.
   SQLite keeps native existing physical retirement, and network adapters
   provide their corresponding logical export/retire/activate operations.

### B. Implement both alternative authoritative adapters

One shared domain invariant/command suite; backend-native schema, query/index
and transaction code. Avoid either copying 440 inline SQL expressions into a
second Supervisor or inventing a universal SQL language.

- PostgreSQL and MySQL use server-side time for expiry, durable storage identity
  + fencing generation; lease acquisition/renewal/settlement is atomic. Lock
  order is explicit (authority/sequence, root/thread, job/session, then dependent
  receipt/ledger as required). Transactions are bounded, no model/tool RPC
  while holding locks. A commit acknowledgement error is ambiguous, never
  evidence that an effect failed; reconcile the original command receipt.
- IDs have exact comparison semantics in both engines, including case,
  Unicode and trailing spaces. Indexed columns and JSON projections must be
  bounded; UTF-8 byte limits and cursor semantics match the domain contract.
- Event/work cursors are visible in committed order. DB sequence allocation
  order alone is not commit ordering. Observation notifications are hints;
  replay from committed evidence after reconnect or process loss.
- Network Runtime V1 deliberately targets **one active Host scheduler per
  authority**. Independent producers/readers are tested across connections.
  Do not claim horizontal multi-Host scheduling until a separate durable
  ownership, handoff and lost-heartbeat suite passes.
- PG/MySQL containers are real integration services, not mocked driver calls.
  Test both alternatives to the same criteria; cannot ship one first and call
  the whole milestone complete.

### C. Host assembly, lifecycle, migration, and acceptance

- Startup chooses Runtime and Eval backend roles via declarations and trusted
  credentials; desktop default requires no service. Refuse wrong authority,
  unavailable declared backend, unsafe backend switching and unsupported
  capabilities explicitly; no implicit SQLite fallback.
- Existing SQLite data remains readable; no automatic destructive migration.
  For explicit transfer: quiesce/retire source, snapshot ordered logical data
  including original receipts/release pins and high watermarks, import into an
  empty target, verify equality/identity constraints, then explicitly activate.
  Retain source rollback evidence and prevent two writable authorities.
  A fresh network database can be accepted before migration is released, but
  migration is then named unsupported rather than silently performed.
- Shared end-to-end acceptance: ordinary continuous conversation, asynchronous
  input/cancel, attached and background child, workflow, approval/resume,
  interrupted effects/reconciliation without duplicates, budget accounting,
  release pin and session branch; event replay after restart. Run identical
  acceptance cases on SQLite, PG and MySQL and exercise distinct connections.
  Fault inject expiry/reacquire, commit lost response, process abort, duplicate
  command, wrong authority, concurrent session generation, and cursor gaps.
- Compile public core without SQLite; native Windows/Linux/macOS selected
  tests plus workspace acceptance; no skipping failed assertions. Remote runner
  cancellation is incomplete evidence. Test an actual Host configured for each
  backend, not only the persistence layer or deterministic unit test isolation.

**Exit:** one demo/test command and one acceptance table by capability and backend.
The only accepted omissions are explicitly deferred migration/cluster
capabilities; no silent fallback, no split authoritative state. Merge only
when required quality gates pass or separately approved.

## Milestone 2 — Agent builds Agent (RSI product runtime)

Use the completed runtime as an actual product, not speculative framework work.
Goal-driven Main Agent discovers capabilities, creates/assembles task-specific
Agent or workflow, runs independent candidate evaluations on frozen matched
conditions, compares reproducible evidence, publishes immutable release under
independent verification/activation authority, and recovers/rolls back.
The Main Agent is an ordinary public runtime consumer, not a privileged parent
of the SDK. Eval correctness already validated at the DB/Host level; this
milestone must demonstrate real model + real tasks, not merely database fixtures.

Exit: one end-to-end vertical Agent developed by Main Agent, evaluated against a
competent baseline, improved or rejected with auditable evidence, exported as
kernel + declarations + dependencies, independently deployed and re-run after
restart (including cancellation and unknown effect recovery). Track human
engineering time; compute and token cost separately. No claiming RSI from
candidate creation alone. Do not start UI work in the kernel task.

## Milestone 3 — Multi-host/remote operation and release hardening

Only after the single-authority product is proven: durable scheduler ownership
and recovery across distinct Hosts, remote protocol/auth/session handoff,
storage authority relocation, replica/projection scaling and deployment workers.
Cluster mode is opt-in; no distributed transaction hidden in a plugin; test
partition/lease expiry/duplicate dispatch/unknown effects. Continue supporting
single-machine SQLite and separate real Postgres/MySQL deployment. Desktop/UI
remains a separate workstream.

## Commit groups and reporting

Work in the isolated storage branch. Internal commits may separate contracts,
native implementation and parity tests so rollback/bisect remains possible.
They are not milestones and do not merit repeated status messages. Send a
mid-stage update only for a material architectural blocker or meaningful
user decision. Batch CI when a coherent acceptance gate can actually run.
Protect the existing main checkout, user UI edits, and exact RC throughout.

### Internal implementation checkpoint (not a milestone release)

- The portable `runtime_contract` module now declares the run/job/action,
  approval/recovery, session/branch and work wire records without SQLite. Old
  supervisor types re-export the same types. Serialization null/absent and
  legacy approval aliases are tested without features.
- The complete common read surface (`RuntimeQueries`) covers run, session,
  work, governance, mailbox receipt and history projections; Host HTTP/worker
  and Eval consumers use it in place of concrete SqliteStore reads. Native
  subscriptions and legacy native compatibility helpers still require SQLite.
- `RunLifecycle` handles fenced begin/finish, attached-child record, event
  append, approval mode and managed action claim/settlement. The prior
  `ActionSettler` raw rusqlite transaction callback is eliminated: terminal
  run/job/session and command receipt commit as one native transaction. Failed
  receipt rolls back the entire mutation, and a proof from another thread
  cannot claim a command. The native supervisor still has other SQLite paths.
- WSL: no-default-features contract test, 118 Runtime unit tests, 8 durable
  integration tests; complete Runtime/Host/Eval all-feature suites (network
  Eval cases require their CI service containers), Clippy and the four
  architecture checks passed. The previous pushed lease checkpoint has an
  independent four-job CI pass including Mac and Windows native fencing.

Next internal batch: move Session start/turn/fork/reconfigure preparation and
finalization, job enqueue/claim/cancel and work action admission into typed
authority commands **as coupled groups**. In particular keep the frozen
Session policy input/proposal durable before dispatch, pass prepared intent
rather than SQL closures, verify source release and revision at commit, and
ensure session/job/checkpoint/budget metadata and command receipt settle
together. Then extract the remaining effect/recovery and placement groups.
Do not start an alternative backend halfway through this boundary conversion
or treat the read-side cutover as storage parity.

The following internal checkpoint extends the same batch across Session
start/adoption, fork/rewind preparation, turn admission, metadata/reconfigure
and planning. `SessionLifecycle` uses portable persisted preparation and
receipt types; the native transaction stores the original intent and only
merges a validated proposal; activation rechecks the digest, lease, decision
and release; labels come from the persisted request. Turn admission verifies
the prepared submission contains the original user input and checks the
thread/session/release context before atomic job + receipt commit. Host API
still uses its incumbent SQLite-backed supervisor, not a new loop.
SQLite-independent compilation, 118 Runtime unit tests, 67 deterministic
fault / generation / multi-turn / child-work cases, Job + Session + Session
governance tests, and 10 actual Host HTTP session cases passed. A deliberately
substituted prepared turn is rejected without creating a job or receipt, and
the unchanged original request still succeeds. Clippy passed. This is
internal progress, not completion of the storage milestone.

Next batch: Program/managed job queue and background Work admission (same
transaction), worker's fenced FIFO claim, initial-input acknowledgement and
closed-job replay; then rest of Work control, approval and effect/recovery
transactions. Existing `Saved` job payload hash, native command sequence,
original lease, input proof and pinned composition must survive unchanged.

Internal Job/Work batch: `JobLifecycle` now handles Program and managed job
admission, background ownership and parent receipt in the same transaction,
fenced FIFO selection/claim, initial-input receipt validation, closed outcome
replay, and native cancellation. The portable saved-job wrapper retains the
old serialization and digest. `WorkLifecycle` is used by native work control
and Host enqueue; embedded caller proof binds its original active root and
the transaction rechecks exact attached/background control scope rather than
relying exclusively on a stale Host preflight. SDK query callers now use the
read authority. Wrong-thread or wrong-digest claim and premature initial ack
cannot mutate state or perform model I/O; the actual original dispatch runs
once. Runtime 118 unit, 67 matrix, Job, durable and Session suites passed;
actual server kernel-SDK ownership and hostile parent/sibling controls passed
(3 tests), as did Clippy for Runtime/Host/Eval/Server. Still a local checkpoint,
not a network-backend delivery.

Internal policy/control batch: frozen queued Session admission preparation and
proposal settlement now use typed authority commands; a decision can only
populate an unchanged prepared intent, incomplete persisted metadata fails
closed, rejecting a queued job and updating session idle metadata remain one
transaction. Title maintenance uses the same authority. Approval request keys
and compiled-rule evidence are portable, and managed/unmanaged queued
approval verifies the original root lease and target membership inside the
decision transaction. Existing Host-managed continuation has its distinct
managed-run requirement. Administrative abandonment retains its native
savepoint and original command receipt; budget amendment verifies command,
job/thread and profile/authority identity and applies all ledgers together.
Runtime 118 unit, 67 matrix (including unmanaged approval replay), Job,
durable, Sessions, permission and budget cases passed; all 75 actual Host
HTTP tests and Runtime/Host/Eval/Server Clippy passed. No network Runtime
adapter is claimed by this internal checkpoint.
