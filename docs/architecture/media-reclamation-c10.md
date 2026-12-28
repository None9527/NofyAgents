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

## M2 decision gate (not implemented)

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
