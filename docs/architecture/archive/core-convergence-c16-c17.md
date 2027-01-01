# C16–C17: backend-neutral Supervisor and scalable collaboration

## Scope and acceptance

C15 candidate `c423dd29` was frozen and pushed to an isolated CI branch.
The C16 and C17 changes advance together in a single local branch; no further
intermediate CI pushes. This stage is about the existing Runtime, not the
UI or a second agent loop. It does not introduce a new storage authority,
a global task scheduler, model quotas, or user budget presets.

C16: make the existing generic Supervisor available to a downstream
network-only Runtime SDK. Preserve SQLite-specific defaults when that
feature is enabled, and keep native transactions in their respective
adapters. The generic orchestration may use the existing typed and erased
RuntimeAuthority contracts. Strict native SQLite, PG and MySQL contracts
must share the same execution behavior. The full public tool/workflow,
approval, recovery and session machinery should not vanish under a
network-only feature build. A bare Runtime still need not link any SQL
implementation.

C17: preserve exact attached-task identity, immutable parent invocation
snapshots, lifecycle receipts, and peer message ordering while replacing
cumulative serialized whole-ledger writes. Observation of a descriptor
is not permission to execute a task, and reading peer messages does not
advance the receiving Agent's durable consumer watermark.

## Observed C15 baseline

A test-only Probe measured real calls through the existing SQLite
Checkpointer. The logical JSON counters include the Probe serialization
and measure contract-boundary bytes, not actual physical disk writes.
DB/WAL lengths are end-of-workload file lengths; they are not cumulative
I/O. Peak RSS is process high-water including measurement overhead and
prior workloads. Physical write_bytes could not be measured in these
fixtures. No model calls were used.

| Workload | Accepted | Logical JSON bytes | Save p95 |
| --- | ---: | ---: | ---: |
| 65 sequential attached tasks | 64 | 1,736,025 | 3.97 ms |
| one task, 1 MiB parent history | 1 | 2,098,613 | 80.33 ms |
| one task, 10 MiB parent history | 1 | 20,972,981 | 818.60 ms |
| one task, 100 MiB parent history | 1 | 209,716,661 | 8,190.30 ms |
| 128 messages × 16 KiB | 128 | 136,097,393 | 74.00 ms |
| 256 messages × 16 KiB | 256 | 542,237,489 | 151.08 ms |
| 1025 small messages | 1024 | 52,487,527 | 7.46 ms |

The 256-message fixture ended at 8,790,016 DB bytes and 8,198,832 WAL
bytes. The former whole-Board JSON copied ~517 MiB in logical serialization
for ~4 MiB of useful payload. The old task admission and settlement each
persisted the full frozen parent state. Both cumulative limits were
demonstrably reached; they were not hypothetical risks.

## Storage design

A minimal Checkpointer atomic-group port is used instead of introducing
a new database or parallel authority. The existing physical checkpoint
tables, transaction fences, exact CAS revision checks, retained history
catalog and media-admission checks serve each row. The port rejects duplicate
keys and invalid revision transitions before mutation, uses canonical
lock order, and never emulates atomicity with a sequence of independent
saves for third-party stores. Existing logical checkpoint adapters that
do not implement the newer atomic group contract retain the compatible
legacy format and original 64/1024 cumulative limits, not the native performance claim. Native SQLite/PostgreSQL/MySQL, the bundled in-memory authority and no-store ephemeral scopes no longer impose those cumulative limits; an external adapter can opt into the atomic contract without product settings.

A deterministic, composition-bound record key namespaces the marker,
record, lookup and snapshot proof in the existing database. The old
journal key becomes a small versioned CAS marker, migrating a persisted
v1 journal only within one native transaction. A failed/ambiguous write
leaves the live scope poisoned pending reopen and observation of actual
storage. No dual writer is needed.

A task descriptor, immutable invocation arguments and snapshot identity,
and exact result are separate records. Descriptor pages do not deserialize
results or frozen parent histories. Terminal settlement changes only its
descriptor/result and current active metadata. Original frozen RunState
is persisted in an ordinary top-level logical checkpoint so existing
history segmentation, projection validation and media retention can
inspect its real structure. An identical snapshot can be reused rather
than reserializing or duplicating it at each settlement. A genuinely new,
distinct complete logical snapshot may still require materialization;
avoid conflating this with the later context/history data-plane work.
The C17 measurements should distinguish exact same-snapshot reuse from
distinct parent states.

The Board publishes a monotonic cursor, exact sender/id/content lookup
and immutable message atomically. Recipient cursor is still owned by the
receiver's checkpoint. The read model exposes ordered pages and batches
ready messages without acknowledgement before durable Agent progress.

All collaboration records live in the existing authority's checkpoint
inventory. Typed media in snapshot history remains directly visible and
arbitrary provider/application JSON remains conservatively opaque. C17
does not reinterpret opaque fields as negative evidence for reclamation,
and does not free snapshots while durable work refers to them.

## Exit gates

- C16 network-only downstream normal/development dependency graph excludes
  SQLite and Rhai; compile actual consumer, exercise both
  `RunSupervisor<NetworkRuntimeCore>` and erased `RuntimeHandle` from the
  public SDK. Run typed/erased Agent, Tool, Workflow and crash/control contracts
  on each available native adapter; distinguish compiled PG/MySQL ignored tests
  from real CI execution.
- C17 same-workload before/after data, >64 tasks and >1024 messages, exact
  ID conflict/replay, migration, restart/unknown ACK and cancelled admission,
  original media source retention, authorized cursor/revocation and real
  parent snapshot proof. Test per-task descriptor and exact result retrieval.
- Full combined local suite, strict Clippy, format/architecture/platform
  checks, independent native SDK, actual process fixtures and GitNexus exact
  final SHA before one combined independent CI push. Do not count ignored tests
  or stage C15's old CI as new-stage acceptance.


## Initial C17 measured comparison (same local fixture)

| Workload | C17 accepted | C17 logical JSON bytes | C17 p95 | Change |
| --- | ---: | ---: | ---: | --- |
| 65 sequential tasks | 65 | 178,198 | 4.40 ms | 89.7% fewer logical bytes; small-case latency not improved |
| 1 MiB unique parent snapshot | 1 | 1,052,010 | 71.78 ms | 49.9% fewer logical bytes |
| 10 MiB unique parent snapshot | 1 | 10,489,194 | 681.76 ms | 50.0% fewer logical bytes |
| 100 MiB unique parent snapshot | 1 | 104,861,034 | 6,817.83 ms | 50.0% fewer logical bytes; snapshot creation is still expensive |
| 128 × 16 KiB messages | 128 | 2,327,894 | 2.28 ms | 98.29% fewer logical bytes |
| 256 × 16 KiB messages | 256 | 4,656,982 | 2.25 ms | 99.14% fewer logical bytes |
| 1025 small messages | 1025 | 1,857,414 | 1.30 ms | old cumulative limit removed |

Three tasks sharing the same 100 MiB snapshot wrote only 104,866,456
logical bytes in six commits. The snapshot is persisted once and subsequent
tasks/settlements refer to the same immutable state. The subsequent
short operations' p50/p95 were ~3.43 ms; with only three observations this
does not describe the first large snapshot cost. The unique 100 MiB profile
process high-water RSS was ~483,052 KiB versus ~818,636 KiB in the earlier
profile, but these high-water values include the Probe and preceding workloads;
do not represent them as isolated production per-call RSS.

The 256-message native DB/WAL final file lengths were 3,575,808 and
4,157,112 bytes. These measurements are logical boundary serialization and
observed file lengths, not exact physical writes. They demonstrate a real
change in storage behavior, not an end-to-end model throughput claim.

The C17 native Board also includes per-target direct/broadcast cursor
indexes to avoid rescanning unrelated history, with positive recipient
and exact cursor proof tests. The Agent continues to own the committed
delivery cursor; read and wait are non-consuming. Old frozen v1/v2 tools
retain their original manual read result contract; the active
`agent-collaboration@0.1.2` package declares the paginated tool, selected
by official Main `0.3.20` without a new user preference. The official
run-list uses lightweight attached descriptors and a distinct opaque
continuation cursor; task inspect/wait still return exact stored outcomes.

First shared native batch contract: memory and SQLite 2/2 passed;
PG/MySQL 2 compiled/ignored. The SQLite test induced an actual
late insert failure with a trigger and checked earlier rows absent,
reopen and original lease fence rejection. C16 independent
downstream network-only SDK assembled and compiled typed and erased
Supervisor calls, with actual forbidden-dependency graph inspection;
1 pass, two live native DB fixtures compiled/ignored. The public
supervisor SQLite fixture passed actual Agent, Tool, Workflow,
single effect recovery, approval and stale fence behavior.

### C16 read rail, witnessed failure and correction

The existing dedicated SQLite read-only rail is reused for verified
pure session/grant/list projections and advisory queue reads. Admission,
fenced effect operations and durable mutations stay on the write rail.
A real independent SQLite BEGIN IMMEDIATE writer with an uncommitted
display-name/grant change made the old projection test time out in 2.06s.
After the change the expanded group of more than twelve public projection
reads returned last-committed data in 9.383ms; the writer rolled back
cleanly. This is a measured contention-path improvement, not general
model latency or all-query speedup. The generic orchestration no longer
owns the SQL-only bodies of work/reconciliation/job persistence or
SQLite stable event update; concrete implementations remain behind the
existing adapter boundary with the original transaction semantics.

### Official paged-tool approval boundary

An actual Build-mode Agent using the new v3 installed tool proved that
internal send/read/wait were mistakenly paused by generic interactive
approval. The negative fixture failed with an unexpected paused outcome.
The v3 text/control actions now use the existing root-local session-control
admission branch; v1/v2 frozen contracts are unchanged, and v3 send_media
still goes through the original permission path. The same native
SQLite Supervisor contract then passed: send/read/wait completed without
operator approvals, while the distinct media offer remained paused with
one pending approval. This is an observed correction, not removing
workspace or cross-agent media authority.

The earlier isolated C15 candidate finished its own actual GitHub CI
17/17 (13 platform jobs and 4 storage jobs, exact c423dd29). As directed,
the joint branch did not stop or merge at that checkpoint, and it does
not use those results to claim C16/C17 native database acceptance.

### Combined pre-approval-fix workspace gate

All-workspace/all-target/all-feature strict Clippy, feature checks and the
two independent SDK graphs passed, followed by 166 workspace test suites:
1,934 passed / 0 failed / 120 explicitly ignored, exit 0. The separate
SDK consumers each passed one test; the two native network live tests are
ignored locally, not counted as passed. This full workspace build was
compiled before the narrow v3 Build-mode approval correction above,
so it is evidence of the joint baseline, not a claim that the identical
source passed every test. The final affected Runtime/Host/daemon and
public SDK contracts are rerun on the corrected source; final combined
CI will exercise the exact complete candidate on all platforms/databases.

### Final corrected-source gate and idle profile

Final affected-path chain exited 0: **64 suites / 827 passed / 0 failed /
107 explicitly ignored**. This includes the complete Runtime rerun
(694 passed / 66 ignored), actual Host HTTP 98/0/31, real daemon crash (5),
SDK (17) and official Main (8) suites, both independent SDK consumers
and three explicit scale profiles. These are overlapping verification
layers, not totals to add to the prior 1,934 workspace passes. Final strict
whole-workspace Clippy and formatting, network-only + workflow public
Supervisor fixture compilation, and daemon/sandbox/CLI rebuild all passed.
The exact current candidate still requires full remote native CI; real
PostgreSQL/MySQL fixtures remain explicitly ignored in local WSL.

Final native scale rerun after the child identity index and all other
tests completed (same fixture, exit 0):

| Workload | Accepted | Logical JSON bytes | Local p95 |
| --- | ---: | ---: | ---: |
| 65 sequential tasks | 65 | 205,099 | 4.64 ms |
| 1 MiB unique parent | 1 | 1,052,423 | 70.15 ms |
| 10 MiB unique parent | 1 | 10,489,607 | 653.00 ms |
| 100 MiB unique parent | 1 | 104,861,447 | 6,417.02 ms |
| 128 × 16 KiB messages | 128 | 2,327,894 | 2.45 ms |
| 256 × 16 KiB messages | 256 | 4,656,982 | 2.33 ms |
| 1025 small messages | 1025 | 1,857,414 | 1.28 ms |
| three tasks, identical 100 MiB parent | 3 | 104,867,695 total | 4.25 ms subsequent short operations |

For 256 messages the reduction remains 99.14% in logical bytes
and about 65× local p95 improvement (151.08 ms to 2.33 ms), not a model
latency estimate. Single unique 100 MiB state still incurs a real
materialization cost; same-state reuse and terminal settlement no longer
rewrite its original history. The small 65-task workload has 88.2%
fewer logical bytes but slightly higher measured p95; do not claim a
speedup for this workload. Retain the accepted original 64/1024 limits
only for unsupported legacy Checkpointer adapters; native and in-memory
scalable adapters pass above them without an artificial total quota.

C16/C17 local gate is closed. The user authorized a single isolated
combined CI push only after both stages completed; no intermediate stage
commit was pushed, and main is not changed by this local acceptance.

### C17 independent downstream hosting correction

The sole combined CI push at 52569038 triggered platform run 52845833233
and storage run 52845833210. The latter reached the independent
network-only SDK live fixture, then aborted (SIGABRT) in the MySQL test.
Earlier real PostgreSQL/MySQL command, atomic checkpoint and collaboration
fixtures passed. The aborted process did not establish downstream PG
execution or any later storage steps.

Both native backend failures were reproduced in WSL using the *unmodified*
candidate and independent unoptimized Cargo consumer: libtest's ordinary
2 MiB thread stack overflowed. PostgreSQL with an 8 MiB diagnostic stack
passed; GDB captured the nested inline async polling frames. This is not
a recursive execution or a database-specific failure. The independent
temporary package did not inherit the workspace's pre-existing
RUST_MIN_STACK configuration, and the bare async API has a documented
caller-owned stack contract (docs/runtime-hosting.md). No production stack
budget or execution behavior was changed. Exploratory async boxing did not
establish arbitrary small-stack safety and was not retained.

The revised downstream fixture now exercises both previously supported
hosting modes: the public managed process entry and the caller-owned
current-thread Tokio runtime on an explicitly sized host thread. Both run
typed and erased Supervisor execution and durable readback on PostgreSQL
and MySQL. Actual isolated PostgreSQL 18.7 / MySQL 8.4.13 in WSL passed
all four live fixtures in 0.89 s with no RUST_MIN_STACK override; dependency
graph and SDK smoke test also passed. The CI PostgreSQL version is 17.
This validates the existing hosting contract, not 2 MiB bare async safety.

The original exact remote run completed 16/17 jobs overall: all 13
platform jobs and three of four storage jobs succeeded. Only the
backend-contract job failed as described above. The independent fixture
correction was then verified by locally replaying the full backend-contract
workflow from the real database command contract step through the final
evaluation store contracts using the original test commands and isolated
local databases (only endpoint/runner paths differed). All nine workflow
steps passed, plus the managed entry contract. Rust reported 116 passes,
zero failures across 19 summaries (six harness-ignored cases were executed
in the corresponding explicit live invocations). The four prepared native
topology tests passed, and all three SIGKILL/standalone leaf recovery phases
verified exact effects, original authority retention and cleanup. The
dedicated PostgreSQL and MySQL instances were stopped after verification.

This is local recovery evidence for the one failed remote job, not a
17/17 result for a new remote SHA. No production Rust file changed in this
correction and no second CI push or main merge was performed.
