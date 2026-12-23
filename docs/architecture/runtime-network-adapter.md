# Native network Runtime authority

This is an implementation boundary, not a declaration of completed network
Runtime support. The Host chooses one complete authority; the PostgreSQL/MySQL
substrate must not be registered until it implements every required domain
command and the shared integration suite.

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
- Local WSL real-service validation passed all nine contract cases against
  PostgreSQL 18.7 and MySQL 8.4.13 (independent actual DBs), including lease,
  checkpoint CAS, budget receipt replay, cross-engine authority isolation,
  plain Program FIFO/run/mailbox/events, managed approval/action
  receipt transactions, and native session preparation, admission, policy,
  release adoption, branching, title claims and ledger-root continuity.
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

## Next indivisible command group: background work + original recovery

The new adapter implements LeaseAuthority, Checkpointer, InputInbox,
MailboxSender, BudgetStore, ExecutionHistoryReader, ApprovalLifecycle,
SessionLifecycle and SessionQueries;
it is not yet a RuntimeAuthority and must not be supplied to the Host.

1. Background work ownership and origin/session/digest binding in the
   managed admission transaction; work controls require the caller's original
   proof, and managed-run capacity pruning must retain active and referenced
   execution. This completes the remaining JobLifecycle and WorkLifecycle
   operations without stubbing unsupported commands.
2. Administrative abandonment plus model/tool/Hook recovery and their
   coupled ledger/child/checkpoint receipts. Native scope floor locks must be
   acquired in stable order in one transaction. Do not split a compound
   effect settlement across independent driver transactions.
3. Complete RunLifecycle, RecoveryLifecycle, remaining read/query
   projections and committed cross-process notification hints. Then implement
   matching maintenance ownership, retention, backend selection and the full
   Host acceptance suites.

## Finish before selecting the new backend

1. Native job/session/work/approval/effect/recovery compound transactions.
2. Retention inspection and native maintenance capability, with equivalent
   admission/retirement/activation guarantees. SQLite physical file backup
   does not define the network maintenance API.
3. Host injection of one complete RuntimeHandle and matching maintenance
   authority; reject unsupported configuration before starting execution.
4. Full backend-parameterized scenario suite, including real competing
   processes, database-clock expiration, lost commit acknowledgements,
   session/job ordering and immutable receipts. Verify PG17, MySQL8.4 and
   SQLite; the substrate-only tests are not this release gate.
