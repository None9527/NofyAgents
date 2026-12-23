# Native network Runtime authority

This is an implementation boundary, not a declaration of completed network
Runtime Host support. The native adapters satisfy the typed RuntimeAuthorityPort;
the Host must not select them before matching declaration admission,
maintenance and the shared end-to-end integration suite.

## Implemented substrate

- Dedicated native schema with a persisted random authority ID, versioned
  metadata and explicit failure on a populated schema with a missing marker.
  Reopening with a different credential or pool does not change the ID.
- Lease lock order: shared authority metadata row, then exclusive original
  lease row. Expiry derives from the database clock, never host clock. Fence
  increments on takeover, and a proof is checked before and after a guarded
  native mutation. Lost acknowledgements do not grant a second dispatch.
- Checkpoints use native row locks and revision CAS. SHA-256 index keys keep
  arbitrary UTF-8 identifiers within PostgreSQL/MySQL index constraints;
  the original string is retained and compared exactly on every read. Hash
  equality alone is not evidence of identity. Each checkpoint has its own row.
- Each budget floor has its own locked summary row. The existing shared pure
  budget engine computes the transition; the same native transaction writes
  the summary, operation/reservation and immutable receipt/event. Event
  cursors are allocated under that floor lock so commit order is observable.
  Budget receipt replay never authorizes another dispatch.
- SQL is private to the adapter. The public RuntimeHandle and Supervisor
  select no SQL dialect and receive no transaction or pool. SQL errors omit
  credentials and data values.
- Local WSL real-service validation passed all thirteen integration contract cases plus two targeted native retention cases against
  PostgreSQL 18.7 and MySQL 8.4.13 (independent actual DBs), including lease,
  checkpoint CAS, budget receipt replay, cross-engine authority isolation,
  plain Program FIFO/run/mailbox/events, managed approval/action
  receipt transactions, and native session preparation, admission, policy,
  release adoption, branching, title claims, ledger-root continuity, native
  Work control/retention, administrative abandonment, tool recovery and
  multi-floor budget amendment.
  MySQL uses TLS for fresh caching_sha2_password authentication: a warm auth
  cache is not evidence that plaintext full authentication works. CI uses
  TLS-required for this disposable service; production must configure
  appropriate certificate trust and identity verification.
- Compile/Clippy and a real-service contract are maintained separately. The
  contract exercises concurrent independent pools, stale/foreign fences,
  checkpoint CAS, exact dispatch claims, receipt conflicts, recovery and
  both engine identities. Local database daemons are disposable fixtures,
  not a production database. CI must run PostgreSQL 17 and MySQL 8.4.

## Implemented native execution and control command group

- Native thread/current-run records and immutable run-ID ownership rail
  arbitrate the job and run tables together. Program FIFO admission, initial
  input proof/acknowledgement, interrupted initialization, terminal receipt
  replay and queued cancellation use native transactions. Original IDs are
  retained beside their index digest. Root handoff checks pending work.
- Root event cursors allocate under the root transaction. Stable event keys
  preserve exact identity/digest on replay. Child/control records are scoped
  to their original root and parent. Reads do not depend on observer delivery.
- Mailbox producers and consumers share the same thread lock; consumers also
  hold the root lease. Address and input identity, capacity, separate
  steering/follow-up queues, tool barriers, immutable acknowledgement and
  targeted cancellation are checked in native transactions.
- Managed request and job admission are an atomic command. The native command
  rail supports FIFO claims, idempotent admission, settled-action pruning,
  action receipt settlement and atomic terminal-run + action receipt. An
  unmanaged job cannot be adopted by a managed request. The 10,000 managed
  run capacity fails closed until safe managed-run pruning (including
  session/work/recovery references) has been implemented.
- Approval decisions are bound to the original call, root/child ownership
  and active cancellation state. Compiled rule offers allow root/thread
  anchors, immutable decision scopes, exact grant lookup and CAS revocation;
  session anchors are now derived from the exact admitted native session
  member, not a caller-provided session ID. A
  waiting root becomes runnable only with its exact approved continuation
  or matching cancellation. These paths have real backend contract tests,
  but not the complete Host acceptance matrix.
- Both network connection pools explicitly use READ COMMITTED because an
  initial read may locate a thread before taking its serialization lock.
  Subsequent reads after that lock must observe the committed predecessor.

## Implemented native session command group

- Shared binding, profile, title normalization and branch-history validation
  preserve the serialized SQLite contract rather than introduce a second
  Agent implementation. Session and operation rows validate their original
  identities and explicit indexed projections on reads.
- Session start/fork/rewind freezes the original request, policy closure,
  input and one validated proposal before applying; the original lease and
  native thread lock arbitrate the job, checkpoint seed, binding, member and
  terminal receipt together. Rejection creates neither session nor job.
- Every subsequent job on a session thread freezes its own admission before
  dispatch, and denied queued jobs are cancelled without creating a run.
  The first root remains the session budget root. Session metadata, pin,
  lifecycle and policy changes use exact revision CAS. A policy replacement
  is permitted only at an idle, closed, original input-proven turn.
- Explicit target release adoption validates its stored turn receipt and
  advances checkpoint composition exactly once at a clean boundary; the
  previous checkpoint and original job digest remain the decision evidence.
  Rewind/fork copy only validated closed history into a fresh independent
  root and do not undo or transfer the original effects or budget.
- Native title claims commit ahead of the optional auxiliary model call.
  Title projection is separate from the authoritative policy metadata.
  The native session query surface has bounded pages, per-session thread
  consistency and immutable lineage; cross-session listings are current
  independent observations, never an authorization or cross-session CAS.
- Both SessionLifecycle and SessionQueries are implemented. Local real
  backend tests validate two cooperating pools, denial rollback, immutable
  proposal/receipt replay, session CAS, original input, cross-turn grant
  memory, release repinning, historical branch seed and title claim.

## Native background ownership and Work control

- An owned background job gets its independent deterministic run/thread ID
  and work ID from the exact session and command. Ownership and the immutable
  managed submission are inserted together, with the caller's existing
  root lease, exact session membership and origin release validated first.
- Admission serializes on the original session row after the caller/thread
  check. Independent workers contend for all four unsettled slots; a failed
  fifth admission creates neither owner nor job. The parent receipt is
  derived from the stored original ownership, not the retrying caller.
- Read-side ownership distinguishes original turns from background runs.
  A session turn may observe prior turns and operate on background work in
  its exact session; a background run can mutate only its descendants.
  Neither can control its own root. Native work control locks participating
  threads in stable order, rechecks the original caller fence/ownership,
  validates the current WorkNode revision, and commits cancellation or
  management action plus original idempotent response together.
- Local PostgreSQL/MySQL session scenarios also verify concurrent owned
  admission, exact replay, cross-session rejection, independent root,
  nested background parent, and sibling/ancestor control exclusion.
- A native transaction accumulates work changes and flushes a contiguous
  range using the global commit-order cursor rail after domain mutations.
  It rechecks already-owned lease rows after waiting for that rail. Readers
  use an original scoped cursor and bounded watermark; cross-process polling
  is a durable read, not an in-process notification. Work status/action
  projection is shared with SQLite. Real dual-backend scenarios cover
  rejected stale CAS, concurrent replay, queued/attached/root cancellation,
  acknowledgements and a second pool waiting on a committed change.
- JobLifecycle, WorkLifecycle and WorkQueries are implemented. Native
  retention retires only settled managed metadata and leaf work owners:
  session-bound jobs, original fork/adoption receipts, unresolved mailbox,
  approval, cancellation, command, child and budget state, live leases,
  and referenced descendants remain protected. The immutable underlying
  job, run, events and budget facts are retained. Candidate lease/thread
  locks use SKIP LOCKED so admitting a new job cannot wait on another
  worker while holding the global admission rail. A new lease acquisition
  must pass an existing thread lock before setting its active expiry.
- Real MySQL/PostgreSQL scenarios cross the 64-owner cap, preserve the live
  leased cancelled owner and active ancestry, and separately exercise
  managed retention using a reduced private test cap and a competing
  thread lock. All retained roots still count toward capacity; when no
  safe candidate remains, admission fails closed. This does not complete
  Host acceptance.

## Native administrative closure, run views and original tool evidence

- Administrative abandonment checks the live original lease, frozen
  job/root/checkpoint, and action identity. Within a savepoint it rejects
  pending/claimed input with original receipt + event, cancels queued
  successors, supersedes other unresolved management commands, records the
  exact checkpoint digest, and seals the thread. It preserves all original
  checkpoints, child records and uncertain budget reservations. A rejected
  administrative mutation rolls back the SQL changes and staged work-change
  batch before persisting the rejection receipt.
- Native MySQL savepoint commands use the driver's unprepared SQL path
  (prepared transaction-control syntax failed on the real server). Both
  engines verify concurrent original abandonment replay, lease fencing,
  retained input/child/budget evidence and rejection of new work on the
  sealed thread.
- RunLifecycle and RunQueries are implemented. Queue-head reads are advisory
  and recheck actual FIFO and original approved/cancelled continuation under
  the root thread lock; worker claim remains authoritative. Execution status
  projects bounded native JSON fields rather than transferring snapshots.
- Original tool reconciliation retains immutable root/child/epoch/call
  evidence with exact receipt replay, rejection, original checkpoint
  validation and cancellation cursor checks. Recovery targets are bounded
  advisory pages; accepting a receipt never executes the external effect.
  The native recovery receipt rail protects source roots from retirement.
- Budget amendments sort original scope floors and commit all requested
  limits/immutable ledger events in one native transaction, honoring
  original session ledger ownership, ceilings, usage and elapsed deadlines.
  The shared pure amendment engine remains the only transition logic.
  The local dual-backend test rejects the second floor's ceiling and confirms
  the first floor was rolled back; a valid retry commits both floors and
  replays without manufacturing another event.

## Completed native model, Hook, governance queries and erased authority

- Cancelled attached-model settlement validates the original checkpoint,
  accepted immutable provider receipt, controller epoch and session ledger
  root. It locks the original floors in stable order and settles model and
  child claims together, updating child status in the same transaction.
  The shared pure ledger engine is used on SQLite and both network engines.
- Primitive Hook effects share the outer decision/frame codec and the
  admission/settlement state machine. The native index locates exact
  effect frames; grant, claim, replay, settlement, gate/recorded/operator
  evidence and command receipt all use the owning native transaction.
  A forced outer-checkpoint write failure rolls back ledger updates and the
  frame on both real databases. Undispatched and unmetered recovery are
  distinguished from uncertain external effects.
- Governance queries retrieve bounded safe projections; model-usage
  recovery comes from the original accepted evidence ticket, not arbitrary
  provider output or inferred usage.
- Both native adapters now implement the complete RuntimeAuthorityPort and
  can be erased into the same RuntimeHandle used by the shared Supervisor.
  Workspace and root observation hints are emitted only after a successful
  local commit; token streams do not invalidate workspace lists and stable
  replay does not notify. Independent pools/processes must poll committed
  cursors; local hints are not distributed consensus.
- WSL PostgreSQL 18.7/MySQL 8.4.13: all 13 native integration scenarios and
  10 targeted native library cases passed, including real provider-evidence
  recovery, injected Hook rollback, native notifications and actual
  shared-Supervisor model execution through the erased handle. This does
  not establish Host assembly or the complete release gate.

## Finish before selecting the new backend

1. Native job/session/work/approval/effect/recovery compound transactions: implemented and validated on the local native adapter. The release still requires end-to-end Host parity.
2. Retention inspection and native maintenance capability, with equivalent
   admission/retirement/activation guarantees. SQLite physical file backup
   does not define the network maintenance API.
3. Host injection of one complete RuntimeHandle and matching maintenance
   authority; reject unsupported configuration before starting execution.
4. Full backend-parameterized scenario suite, including real competing
   processes, database-clock expiration, lost commit acknowledgements,
   session/job ordering and immutable receipts. Verify PG17, MySQL8.4 and
   SQLite; the substrate-only tests are not this release gate.

### Native Host maintenance design boundary

The next cut must not create a second SQLite runtime behind a network Host.
Keep the abstract RuntimeHandle and a separately selected maintenance
capability. SQLite file placement, local copy and transfer remain SQLite-only.
A fresh network authority requires explicit selection; unsupported migration
and transfer must return an explicit error. No fallback to a local database.

The retained-declaration decoder and bounded coverage contract are now shared
with SQLite. The PG/MySQL adapter opens a repeatable-read, read-only snapshot
using a dedicated connection and streams source rows with SQL-side payload
caps, cumulative row/byte quotas and an overall deadline. A concurrent writer
in the interval between execution and checkpoint source reads is excluded
from the original cut on both real engines; the subsequent cut observes it.
Unknown compositions are reported as opaque, never as absent. This inventory
is observational and grants no permission to retire objects.

The whole-runtime read exposed an inconsistent approval-rule test fixture:
the stored synthetic rule IDs were not compiled digests, although managed
retention requires those digests. Both native and SQLite approval command
paths now reject malformed compiled-rule identities before creating an
approval; the real integration fixture uses valid digests and asserts that
malformed evidence leaves no pending approval. WSL real PostgreSQL/MySQL
passed 13 integration and 12 library cases, including the bounded inventory.
The CI workflow now includes the native library scenarios in addition to
the existing integration tests; no CI result is claimed before a push.

Next establish a native durable admission marker and bind it to the same
deployment/catalog identity. Configuration-bearing mutations validate through
the same loader admission policy and hold an appropriate commit fence through
SQL commit. Original receipts/control and inherited auxiliary checkpoints must
not acquire a new business admission or strand recovery on a missing resource.
Unknown provenance must fail closed. A native retention cut and retirement
must exclude eligible declaration commits using the same authority; a local
file lock alone cannot protect an independently connected database writer.

Network Runtime V1 permits one active scheduler per authority. Independent
connections may observe or submit through the authorized authority. Do not
claim cross-host scheduler takeover, shared loader caches, or relocation until
durable ownership and fencing tests exist. Local file transfer/restore APIs
cannot be used as remote database maintenance. The native Host startup gate
will test authority binding, accidental SQLite fallback, stale/foreign
admission and consistent retention proof before enabling execution.

#### Admission and ownership acceptance contract

- A managed connection must bind the persisted authority to an explicit,
  durable deployment/catalog identity and the matching commit policy. Reject
  a preexisting populated, unbound database instead of quietly turning it
  into a managed database. Plain SDK/native connections to a managed authority
  must not bypass that policy; already-open pools must recheck the marker at
  transaction boundaries. Raw administrator SQL credentials are outside the
  runtime's trusted application boundary.
- Track precise declaration-bearing mutations in their original transaction:
  new job or execution snapshots, prepared session operations, frozen session
  policy/admission, grants, checkpoint composition changes, attached child
  identity, and branch seeds. Stable receipts and state-only changes must not
  reacquire the loader's resource admission. Include this journal in savepoint
  rollback and do not move it into an independent SQL transaction.
- Persist composition certifications and exact auxiliary-record ownership:
  refer to the original fenced root and frozen recipe, not a root inferred
  from a mutable child pointer. Resolve known declarations first, then
  inherited auxiliary records. Bind the proof to source identity and
  composition digest; a changed digest cannot reuse an old certificate.
- Separate the declaration-maintenance rail from the ordinary authority
  identity/lease rail. A reference cut that could authorize retirement must
  exclude declaration commits, not freeze unrelated event, receipt, or budget
  recovery for an extended period. The observational bounded inventory alone
  is explicitly insufficient to authorize removal.
- Acceptance must inject a denied declaration and prove no durable admission,
  sequence, receipt, or reference certificate survives; stale or foreign
  proofs cannot establish inherited ownership. Concurrent release/retirement
  and declaration commits must fail closed or commit against the exact same
  reference cut. Verify that normal execution recovery can still settle an
  effect while loader retirement is unavailable. Test both real engines.

## Managed native Host assembly

The native authority now has a durable deployment/admission binding and a
separate declaration-maintenance rail. An unbound populated authority cannot
be adopted implicitly. Previously opened standalone pools recheck the binding
on every transaction, and a Host reconnect verifies the original identity
before opening a replacement schema. The managed scheduler has one durable
lease generation with database-clock expiry. Producer-only managed
connections may submit and read, but cannot claim an execution lease; the
active Host core rechecks its scheduler generation inside each transaction.
This is not multi-Host scheduling or cross-host catalog relocation.

New configuration-bearing writes stage their declarations in the owning
SQL transaction. The loader commit permit and native shared declaration rail
survive until SQL commit; denial rolls back the original job, sequence and
certifications. Session metadata and stable receipt updates do not reenter
the resource admission path. Exact frozen composition certifications and
lease-verified inherited auxiliary ownership are included in consistent
retention snapshots; unowned or contradictory proofs do not establish
absence. This is a trusted application boundary, not a restriction on a
database administrator issuing arbitrary SQL.

Persistent object retirement now has a crash-safe native/local handshake:
the Host first journals a unique command/token in its private local catalog
directory, then durably excludes new database declaration commits. It holds
the existing loader usage/commit locks, recomputes the retention cut and
physical plan, journals physical side effects and finishes the original
database token only after the local journal settles. A failed plan releases
the token only when no physical operation is pending. The exact token is
replayable after a lost SQL acknowledgement. On startup the Host verifies the
selected database and matching durable token before resuming physical removal,
and recovers the local journal before reopening catalog admission. Unmatched
pending proof fails closed; merely dropping a database connection never
unblocks declarations. Stable control, receipts and inherited state do not
wait on this declaration rail.

Host assembly selects one RuntimeHandle and a separate backend-specific
maintenance capability. A native Host creates no runtime.sqlite and will not
fall back to one after an unavailable or incorrect database selection.
SQLite placement/file transfer retains its original implementation; native
file relocation is explicitly unsupported. The local binding contains the
deployment and logical database authority, not a connection secret. Existing
SQLite runtime files are not automatically migrated. Compatibility
`KernelHost::store()` and its extension equivalents are fallible SQLite-only
accessors; normal consumers use `runtime()`.

The daemon build feature is `network-runtime-storage`; the trusted
`--runtime-db-credential` selection resolves a PostgreSQL/MySQL URL separately
from Eval storage. Omitted selection retains local SQLite. The same typed
Host acceptance exercises session start/replay, budget continuity over
restart, workflow and human gates, exact approval/resume, external-effect
counts, reference reads, and native persistent unload/replay. Native-specific
fault fixtures cover an interrupted retirement before physical intent and
after both journals are persisted. The CI workflow provisions fresh isolated
databases for these managed scenarios. PostgreSQL 17 CI and the final
three-platform result remain independent from local WSL evidence.

### Local acceptance cut (2026-12-23)

| Scenario group | SQLite | PostgreSQL 18.7 | MySQL 8.4.13 |
| --- | --- | --- | --- |
| Durable execution, fencing, queue/session/work, cancellation, recovery and budgets | existing shared regression suite | native command/integration suite | native command/integration suite |
| Managed authority binding, rejected declaration rollback, scheduler takeover after expiry, retirement exclusion | existing admission | pass | pass |
| Identical assembled Host HTTP lifecycle: continuous multi-turn/restart, budget exhaustion, direct/attached workflow and human responses, exact approval and external effects, live streaming/interjection/cancel | pass | pass | pass |
| Retained declaration snapshot and persistent unload, stale plan and exact replay | existing SQLite suite | pass | pass |
| Restart after native retirement intent, before/after local durable removal intent | existing SQLite local journal suite | pass | pass |

The grouped WSL run passed 14 native library cases, 13 native integration
cases, the three assembled-Host scenarios and two native retirement
restart cases (32 cases overall). The static platform and framework-boundary
ratchets passed. PG17 and Windows/macOS CI are required release evidence.
This is one selected runtime per Host, not transactional writes distributed
across unrelated stores.
