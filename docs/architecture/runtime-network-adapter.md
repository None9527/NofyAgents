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
- Local WSL real-service validation passed all three contract cases against
  PostgreSQL 18.7 and MySQL 8.4.13 (independent actual DBs), including lease,
  checkpoint CAS, budget receipt replay and cross-engine authority isolation.
  MySQL uses TLS for fresh caching_sha2_password authentication: a warm auth
  cache is not evidence that plaintext full authentication works. CI uses
  TLS-required for this disposable service; production must configure
  appropriate certificate trust and identity verification.
- Compile/Clippy and a real-service contract are maintained separately. The
  contract exercises concurrent independent pools, stale/foreign fences,
  checkpoint CAS, exact dispatch claims, receipt conflicts, recovery and
  both engine identities. Local database daemons are disposable fixtures,
  not a production database. CI must run PostgreSQL 17 and MySQL 8.4.

## Next indivisible command group: run, job and mailbox

Do not implement a second Supervisor loop or route an execution to SQLite
for unimplemented commands. Port run records, current thread ownership, jobs,
managed actions, child membership and mailbox/control receipts as one native
authority group. The core invariant is the current leased root, original
release/snapshot and exact submitted command. Validate child ownership and
route identity inside every native transaction.

Use stable lock ordering (metadata, root lease, current thread/run, then
sorted child/job/command keys). Budget floor locks are acquired in a stable
ordered list when compound effect settlement spans multiple floors. Keep the
original canonical JSON and command IDs, but use typed index columns for
querying and constraints. Do not rely on MySQL's default collation for any
business identity; compare the original string exactly.

A root event stream requires a native monotonic commit cursor. Neither an
auto-increment/sequence allocation nor a process-local mutex proves commit
order. Serialize cursor allocation and append with the owned root. Reopen
and replay must return all committed pages without relying on notification
delivery. Cross-process notification is a hint; database reads are the truth.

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
