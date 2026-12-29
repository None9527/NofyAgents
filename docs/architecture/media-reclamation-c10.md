# C10: native media and retained evidence lifecycle

Baseline: main 6eaf605c. C9 has one native v3 history writer, legacy
logical/recovery compatibility and positive root→node→blob constraints.
The operator-facing media inventory is not a consistent snapshot, an
absence proof or a deletion permit. Preserve complete normal inference,
raw evidence and model autonomy. Nothing in C10 adds a context limit.

## M0: separate contracts, not authorities

Move the shared backend and source-origin test suites out of media/stage.rs.
The same contracts remain used by SQLite and actual PostgreSQL/MySQL
fixtures. No change to production transition behavior.

## M1: typed positive observations and unclosed coverage

Existing native state is conservative: Reachable is monotonic; Abandon
cannot turn Reachable into Abandoned. Verified is still publishable and is
not garbage. Abandoned is non-revivable for publication, but does not
prove that physical writes stopped. Only the existing exact closure
receipt establishes writer quiescence. A verified descriptor is not
proof that a source can be read, nor proof that it has no retained pin.

A cold audit of one logical checkpoint uses the native verified decoder
(v1/v2/v3, source archives, predecessor and root identities) in the same
native transaction. The diagnostic reports exact typed descriptors, their
positions and derived-parent IDs, refuses conflicting descriptors and
marks known opaque values. Inspection may materialize large history; it
is not a hot append operation and makes no global completeness claim.

Source/admission map to complete before any permit:

| Source | Existing authority | Retention requirement |
|---|---|---|
| Job attachment and replay | job admission transaction; publish_job_media | retain published originals |
| Pending, accepted, and historical mailbox | mailbox transaction and immutable acceptance | retain even if later input is compacted or rejected |
| Peer envelope/ACK | media_handoff native offer and acknowledgement | retain pending/accepted transfers and their original |
| Tool output and derived parent | terminal checkpoint commit, exact previous parent and read receipt | retain original and ancestors while any typed reference needs them |
| Current and cold history | verified checkpoint decoder, native v3 catalog, legacy v1/v2 archives | restore logical raw messages, not just active tail or projected text |
| Branch seed / rewind / adoption | session operation prepared branch and target root, fenced checkpoint update | retain logical prefix and captured source independently of current parent |
| Submitted / pending model and tool work | pending model request, hook/source preparation, native effect records | preserve exact known intent; unknown effects remain pinned |
| Active or uncertain physical read/write | media read holds, exact writer admission and closure | positive release/closure only; lost ACK, expired lease or killed future is not proof |
| Exports, migration, retired placements | native transport/retention contract and operator-managed manifests | explicit coverage and verified completion; unsupported placements remain pinned |
| Opaque dynamic extension state | module-owned value and adapter contract | never interpret a missing native reference as global absence |

Important source-level finding: the trusted public full Checkpointer.save
interface accepts arbitrary logical v1 checkpoint input. A prospective
typed media descriptor may therefore appear in a committed cold prefix
even after the catalog stage became Abandoned. Existing actual read
authorization still refuses that stage; nevertheless media collection
must not infer absence from stage state alone. The shared independent
fixture writes real locally closed abandoned media, commits a reference
in a physical v3 cold prefix, appends a hot tail and pending model input,
then confirms exact retention evidence and refusal of mismatched descriptors.
This deliberately exercises the late-reference path independent of
the normal job publication flow.

## M2 decision gate and implementation

Build a read-only classification and independently prove coverage of all
native admission points. No need for a second always-mutating refcount
system. At permit time, retain every known reference and incomplete or
unsupported source. A paginated observation cannot grant authority.
A candidate's committed fence and future reference admissions must share
the same Runtime authority: SQLite serializes native writers; network
native transactions already take the authority row FOR SHARE. Evaluate
an exclusive maintenance transaction (acquire before shared locks, never
upgrade during admission) against actual PostgreSQL/MySQL behavior.
Any approach that cannot fence concurrent root writes, branch seed,
mailbox/peer or other future pins must refuse permit. Admission after a
fence may reject the retired physical identity, never revive it.
Do not make ordinary text/model calls traverse cold history solely for GC.

First physical experiment is limited to positively closed, never-published
abandoned incarnations in disposable stores; no reclaim of Reachable
media, retained history nodes or source ancestors until an explicit
retirement and export contract is implemented and proven. A supported
physical adapter deletes exactly the nonreused incarnation after native
permit; lost ACK is reconciled against the same tombstone. Raw workspace
paths, digest equality, age, or an inventory scan are never deletion
authority. Production collection remains disabled until coverage is
positive, operator retention policy explicit, and all backend/platform
and fault-injection gates pass.


### M1 implementation checkpoint

The diagnostic history sweep examines native logical roots and retained
physical v3 chunks (verified digest/size/count), including detached
legacy companions conservatively. It reports matching checkpoint and
chunk identities for one reference, including derived-parent hints.
Network diagnostics are not an absence proof; no row is mutated. The
closed abandoned candidate is only nominated for further root audit;
published, publishable, unknown writers, and read/peer observations keep
their retain disposition. Dedicated PostgreSQL/MySQL databases isolate
the cold-history fixture from unrelated network contract state. This
matches the SQLite fixture and explicitly tests a physical v3 root.


### M2/M3: native cut, physical receipt, recovery

- A fresh explicit maintenance request checks the exact ticket and confirmed
  writer closure; it must be a never-published Abandoned incarnation with a
  known blob descriptor. SQLite takes the original IMMEDIATE write
  transaction; PostgreSQL/MySQL obtain exclusive authority-row ownership
  before observing roots. A stale inventory observation never grants a permit.
- A separate read-only dry run exposes ticket/authority, known blob length,
  expected stage digest, schema version and positive reason. It uses the
  same native inspection and has no capability to authorize deletion. The
  actual permit always reevaluates a fresh fenced cut.
- The cut positively checks native checkpoint roots, archives and chunks,
  job submissions, mailbox inputs, native peer/read records, prepared session
  requests and branches, derived producers, execution outcomes, event tool
  results, and reconciliation/management receipts. Unknown decoding, opaque
  checkpoint state, pending unresolved commands, and corrupt identities
  refuse the cut. This is a conservative *first* collection scope, not a
  claim of global liveness or collection completeness for arbitrary plugins.
- The first permit writes schema marker 6 and durable admission fencing
  atomically. Updated writers check new typed reference admissions against
  permanent per-incarnation tombstones. SQLite adds verified writer-protocol
  triggers to prevent still-open old connections from bypassing the checks;
  network adapters use the authority marker under their normal shared lock.
  No per-append full-history sweep. Ordinary untouched v5 databases keep v5.
- The exact immutable permit binds source identity, physical incarnation,
  descriptor and intent. Only a backend explicitly supporting idempotent
  reclamation can perform the delete; native confirmation follows a positive
  acknowledgement. Crash/cancel after delete but before ACK replays the same
  permit, never a new incarnation or a digest-matched object. The tombstone
  persists after confirmation. A POSIX unlink can retain allocation while a
  foreign raw OS handle is open; the receipt certifies the backend operation,
  not storage-volume free space or host virtual-disk compaction.
- Managed placements, imported/exported archives, published media, history
  eviction, arbitrary opaque references and automatic collection policies
  remain out of scope. No new agent tool, user-facing setting, global TTL,
  fixed media size, or automatic production deletion.

Local native fault-injection (WSL, SQLite): verified/publishable and
unknown-writer cases rejected; late raw v1/v3 and native incremental history
pins rejected; competing pin/cut has exactly one winner; same-content new
incarnation survived replay after deliberately lost physical ACK. Isolated
16 MiB physical source returned all 16,384 KiB of guest tmpfs allocation
while an independently read protected 4 KiB control remained intact.
The open-handle negative control retained 4 MiB after unlink (free space
unchanged), then restored those blocks on handle close.
Actual network native contracts remain release gates, not inferred from
SQLite. Full platform CI is not claimed until the exact candidate passes.

### Local release gate (WSL, 2026-12-29)

- Runtime + Host, all features: 860 passed, 0 failed, 82 ignored (61
  test suites, including the compile doctest); six targeted media cases
  separately passed. The ignored native network contracts are not counted
  as successes. Strict all-targets/all-features Clippy and formatting passed.
- Native history release profile: actual 1/100 MiB of sealed content, 10/1000
  physical history nodes, fixed 1 KiB hot tail, nine timed commits per run,
  three independent runs per combination. The v6 case first creates an
  isolated native permit to enable actual permanent writer guards; both
  cases verify a full logical reopen outside the timed hot path.

| Native schema | Archived nominal bytes | Root bytes | Median run p50 | Median run p95 |
| --- | ---: | ---: | ---: | ---: |
| v5 | 1 MiB | 1579 | 120 us | 235 us |
| v5 | 100 MiB | 1583 | 143 us | 393 us |
| v6 | 1 MiB | 1579 | 159 us | 221 us |
| v6 | 100 MiB | 1583 | 120 us | 233 us |

All 12 profiles passed full reopen and receipt checks. Individual p95 samples
varied (119–635 us); do not infer a speedup from this short noisy test. The
v6 median-of-run-p95 ratio 100/1 MiB is 1.05x and the root size is unchanged
relative to v5 at equal history size. No observed full-history cost in the
ordinary delta hot path. The explicit maintenance sweep remains cold and
intentionally conservative. Network/platform acceptance follows in CI.


### Post-confirmation storage recovery boundary

Unix local deletion synchronizes the containing directory before returning
success; Windows currently has no equivalent namespace flush for
`remove_file` (the existing `sync_directory` is a no-op on Windows, as
write-through rename is handled separately). Confirmation is historical
adapter success; inventory's Reclaimed state is not fresh physical absence
or proof of power-loss durability. Explicit trusted re-reconciliation now
always reasserts delete against the exact non-reused original incarnation,
even after confirmed ACK, propagating adapter sharing or permission failures
rather than returning historical success as current absence. No automatic
production sweep is enabled. A disposable fixture restores the old
namespace entry after confirmation, re-reconciles the exact tombstone and
checks that the equal-content new incarnation remains readable. The native
Windows fixture also holds a non-delete-sharing handle and checks that the
retry fails until that handle closes. This fault injection models a
surviving metadata acknowledgement with a rolled-back namespace; it is not
an actual power interruption or proof of Windows storage durability.

Local revalidation on WSL: media lifecycle targeted 6/6, strict
all-targets/all-features Clippy passed, Runtime + Host all-features
860 passed / 0 failed / 82 ignored over 61 suites. The synthetic
post-confirmation namespace restoration was exercised on SQLite here;
PostgreSQL/MySQL and the native Windows sharing test remain CI gates.
