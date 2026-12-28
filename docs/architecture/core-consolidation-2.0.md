# Core Consolidation 2.0 — performance and lifecycle, not feature expansion

## Current ground truth (2026-12-28)

C8 confined-workspace authorization and matched paid evaluation are the
current stage; do not interrupt admitted model work or change its binary.
Close C6/C7 and C8 with measured results and exact platform/back-end CI.
Then prioritize two coherent engineering stages. No new RSI machinery
or UI scope in this plan.

### Red-team findings verified against the worktree

- History v2 reduces rewritten bytes, **not** materialization complexity.
  Both SQLite durable.rs and network_storage.rs load every predecessor,
  verify raw segment bytes and concatenate the complete prefix. The
  existing write plan also reads the previous chain to compare the full
  logical prefix before allowing incremental storage. At ~1.05 MB,
  repeated save and load medians were 31.072 and 30.673 ms; larger
  history behavior has not been measured in that experiment.
- Head.key and the record bind owner, composition, range, content digest.
  That is intentional identity/authority fencing, not merely a redundant
  hash field. Separating immutable content from the execution envelope
  may allow cross-composition reuse, but equal bytes cannot confer
  access or migrate pending physical effects.
- C2 measured 7,000 ordered reasoning frames at the end of a long
  fixture: 2.352 s end-to-end and 526,600 KiB maximum RSS for the entire
  profiled command. Native reducer and finish alone measured 101 ms.
  This indicates remaining non-codec cost, but neither a dedicated
  Host RSS measurement nor evidence uniquely attributing it to disk.
  The existing DurableEventSink already batches deltas, with durable
  barriers for first/terminal/control events and bounded backpressure.
- The current tracked Rust source is ~349,730 lines including tests.
  media.rs plus media/ has ~235 KB. stage.rs is 3,152 lines / 109,298
  bytes; the first 967 lines are ~36,121 bytes, and the remaining ~73,177
  bytes are primarily test/contract suites. Production/test separation
  matters, not an isolated file-size target.
- C6 experience software holdouts passed 2/3 versus cold 3/3; no
  experience was retained or read. There is no demonstrated positive
  transfer, not a causal demonstration that a memory mechanism which
  was never used is harmful. Freeze speculative online learning
  features without discarding evidence or independent publication
  gates. Resume only for a real recurring task with measurable reuse.

## C9: long-horizon data-plane consolidation

### C9.1 measure first

Use the same native runtime and frozen exact provider bodies; no paid
inference is required for the attribution experiment. Measure new
sessions, long sessions (1, 10, 100 MB archived histories), multiple
concurrent tasks, cross-model/provider routing and Host hard restart.
Keep physical model window within actual provider limits; archived
history size is independent of wire context size.

Break down admission, provider wire codec, event enqueue/backpressure,
event serialization and transaction/flush, subscriber delivery,
checkpoint CAS/read, history proof verification/decode/materialization,
context projection and tool output processing. Capture stage p50/p95,
bytes read/written, transactions per turn, event queue wait, allocation
and per-process RSS (Host, verifier, client; peak and steady). Vary
storage backend and storage speed. Include zero/low-delta controls so
startup and session baseline are not attributed to streaming. Preserve
terminal/usage/physical receipt identity, event order/count, cancel and
restart behavior. Only optimize bottlenecks proved by these paired
measurements.

### C9.2 separate immutable historical content from execution authority

The steady-state hot path should not scale with the size of an unchanged
archived prefix: append/CAS updates metadata and changed tail, with
incremental validated immutable manifest references. Make semantic
source ranges individually queryable; model/build-context can request
original evidence as needed without silently truncating history. Cold
restore and a true full-history export necessarily cost the bytes they
materialize (not an O(1) full read claim).

Keep owner/session/branch authority, admitted composition, resource
versions, lease and pending-effect identity in a separate execution
envelope. Content identity is not authorization. An approved model or
composition transition can attach verified historical references, but
cannot inherit an old model request's execution/settlement authority or
unrelated child access. Public v1 full-checkpoint import/export remains
compatible; arbitrary full writes require full proof/reconciliation.
Use incremental hash/proof caching only within the correct versioned
storage authority, invalidate on changed prefix or migration, and fail
closed on missing/tampered bytes. No relaxed trust in stored cache
indexes. Do not compress model cognition to meet a benchmark.

Gate: sustained hot-path latency/IO/allocation versus 1/10/100 MB
history; correctness on real mixed tasks and model switch, full raw
recall and restart, unchanged usage and effects, SQLite/PostgreSQL/MySQL
and native Linux/macOS/Windows. Report cold/full materialization
separately instead of hiding its linear cost. Any event batching or
storage optimization must retain ordering, backpressure and durable
authority barriers.

## C10: media lifecycle, then reclamation

1. Move stage.rs's native contract suites into separate test modules
   without weakening cross-backend coverage. Organize source lineage,
   ticket/state transitions, physical ingress, catalog port and
   publication proofs by responsibility; preserve public interfaces.
   Do not create another storage authority or split merely to reduce
   line count.
2. Build a read-only inventory/reachability audit across native catalog
   references and history segments, branches/rewind/import/export,
   pending/unknown physical request, job/mailbox/tool/peer publication,
   derivation parents, and active/uncertain reader/writer holds.
   Inventory source state and physical writer closure, not just latest
   prompt references. Classify proven reachable, possibly reachable/
   unknown, and positively unreachable/quiescent. Unknown is pinned.
3. Exercise GC proposals in dry run, recording explicit authority,
   generation/incarnation, expected catalog version, reason, and bytes;
   verify differential reachability against an independent fixture
   oracle, including branches, old history, source/derived pairs,
   lease expiration, pending/unknown operations, crashes, import and
   cross-backend restart. No user workspace or live catalog bytes
   deleted during this phase.
4. Only after the audit is complete, use a native transactional
   deletion permit for positively unreachable and physically quiescent
   objects. Fence to the exact non-reused incarnation; physical deletion
   and metadata acknowledgement must tolerate interruption and retry,
   and stale permits must not delete a newly ingested equal digest.
   Respect user retention/archive policy; no TTL-based deletion of
   reachable originals, no deletion of user workspace files. Start
   physical deletion only in isolated fixtures with concurrent positive
   and negative controls. Production rollout requires separate proof
   of complete reachability and explicit enabled retention policy.

Gate: actual reclaimed fixture bytes, no reachable or uncertain object
loss and exact original-image read/recovery preserved; same native
contracts across SQLite/PostgreSQL/MySQL plus Linux/macOS/Windows.
Report catalog/inventory performance without taxing normal text or
full-detail ordinary image inference.

## Learning gate after consolidation

Prioritize actual goal completion, accurate tool/physical receipts,
low human intervention, fewer redundant calls/rounds, lower latency and
reversible context projection. Do not optimize away reasoning for token
cost alone. Only revisit experience automation when a frozen set of real
repeat tasks shows a concrete information or procedural reuse need.
Compare identical model, tools, permissions, tasks and independent
holdouts; show retention/retrieval and either higher correctness or less
work at the same quality. Preserve failures, and do not report an
unexercised Experience arm as evidence of RSI.


## Implementation sequence and decision gates

C8 closes before changing the shared model runtime used by its active
campaign. Scope proof may be retained as an **explicit** user/product
mode if correctness and isolation are independently demonstrated, even
if reduced approval counts do not produce lower total latency. Neither
the default policy nor an unconditional allow mode changes based solely
on callback count. The initial paid comparison is 16/16 for both arms;
once/root approvals 49/15, requests 16/23, input+output tokens
977,470/1,603,639, wall 417.008/495.176 s, tool errors 4/9. This is a
real approval reduction and a negative end-to-end efficiency result
for this pair. The remaining pair must settle before the final C8
judgment. Diagnose work differences separately from kernel latency.

### C9 bounded milestones

| Gate | Work product | Exit |
|---|---|---|
| P0 | Frozen workload manifests; profiled counters and repeatable report, 1/10/100 MB archives with fixed tail | Independent equality of raw provider requests, model/tool receipts and outputs across controls; measured per-component timings and bytes rather than guesses |
| P1 | Incremental native write path with append witness and stable checkpoint head | Fixed-size sealed prefix no longer read/decoded/hashed for every unchanged control save; CAS/lease fences and exact old public v1 write behavior preserved; tampered/rewritten prefix cannot take append path |
| P2 | Internal history view/range read, explicit cold full materialization adapter; composition-independent content reference with authority envelope | Active-view construction reads only demanded ranges; full source recall reproduces verified bytes; stable same-history cross-provider transition, no implicit authorization, old checkpoints recover |
| P3 | Targeted event transport/serialization/allocator improvement identified by P0-P2 profiling | Matched 7,000-event and concurrent long-task tests show lower end-to-end friction without increasing first-event delay, losing events or changing terminal/usage/effect evidence |
| P4 | Native full CI and real long-task acceptance | All invariant checks and SQLite/Postgres/MySQL plus native Linux/Windows/macOS pass. No unmeasured performance claim or downgraded model cognition. |

The current public RunState exposes a mutable Vec<Message> and many
callers directly use indices and slices. Do not replace all of those at
once. For P1, use an internal authority-only append/commit operation
on a verified immutable prefix with active mutable tail; a caller with
an arbitrary mutated full vector cannot claim it is append-only by
providing a head ID. The append proof must be issued by the native
sealed-transition path and tied to the previous revision, lease/epoch
and exact owner; stale/wrong proof rejects or takes the validated full
path. P2 then migrates specific internal readers (model request,
context evidence, historical tool ranges and projection certification)
behind a common stable logical-index view. Legacy custom integrations
or explicit full-history reads receive the verified full materialization
rather than a silently incomplete Vec. Preserve current user/model
interfaces. Do not introduce a second transcript database.

Measure slope, not just absolute timing. With a fixed new tail and
unchanged active request, target hot control-save I/O and p95 latency
that no longer grow proportionally with archived history. An initial
engineering acceptance target is at most 2x metadata/write bytes and
p95 at 100 MB versus 1 MB on the matched machine after warm-up; report
cold cache and full-read costs separately, and investigate rather than
hide an unachieved target. This is a performance target, **not** a
limit on archives, model context or memory. For requested-range reads
the work should follow the selected range bytes and necessary proof
path. On wire requests that genuinely need more original information,
increased transmitted bytes are legitimate. Model-level acceptance is
equal or higher independently verified outcomes across real tasks; no
fixed token/turn cap to obtain favorable timings.

Compare data-plane durability using fault injection at least at:
new-segment publication before and after root CAS; missing/corrupt
predecessor; checkpoint write with wrong lease or changed generation;
read/write crossover, concurrent root/child, restart while event batch
is outstanding; compaction/evidence retrieval; route switch A→B→A,
active/closed branch, full export/import and storage migration. Check
stable logical indices, loaded original bytes, causal tool-call/result
pairs, no duplicated effect, no fabricated physical usage or missing
media reference. Keep old reader compatibility where promised; do not
hand an older runtime a new manifest that it cannot verify.

### C10 bounded milestones

| Gate | Work product | Exit |
|---|---|---|
| M0 | Production stage/control/contracts separation and complete catalog-reference map | Mechanical behavior-preserving split, existing native and cross-backend media cases unchanged |
| M1 | Read-only snapshot inventory and positive reachability classification | Every source class enumerated, unknowns pinned, independent fixture oracle agrees with classification, exact bytes and reasons reported; no mutation |
| M2 | Reclamation intent/permit state machine in same runtime authority; crash-injection in isolated fixture | Mark candidate, recheck generation/live read-write holds, fence exact physical incarnation, persist deletion outcome/idempotent reconciliation; no new writer/read lease admitted against a fenced incarnation |
| M3 | Real isolated physical delete plus reingest/restart/migration stress | Reclaim exact proven unreachable fixture bytes, no reachable or uncertain byte lost; stale deletion cannot delete new incarnation with equal digest, pending unknown writer is pinned |
| M4 | Platform/back-end CI and retention rollout review | Full cross-platform/native contracts, explicit user/operator retention policy; production deletes remain disabled until live catalog reachability is proved. |

C10 depends on C9's finalized history/reference ownership semantics.
Before M2, identify all native transactions that add/remove references;
make marking a consistent snapshot and commit a fence, not a list
of filenames computed earlier. A new reference racing a candidate
mark must either pin the old incarnation before permit, or fail/retry
with a new incarnation; never let it bind after a valid deletion fence.
Similarly, concurrent reader/writer/derived-parent tokens and unknown
external handles prevent reclaim. The physical object store remains
responsible for exact incarnation deletion; the catalog is responsible
for issuing authority. No agent prompt, filename match, age, token
budget or low storage warning grants authority to delete a source.
Separate optional derivative cache retention from original evidence
retention.

## What is intentionally out of scope

No parallel official agents, new RSI scheduler, automatic generated
tool expansion, new composition DSL, UI, extra per-user configuration
work, fixed small context or tool-round ceilings, or arbitrary
permission relaxations. No GC production action just because a
red-team review notes disk growth. Need-driven simplification and
independent verification are the release criterion.

### C9 P0 first native storage baseline (2026-12-28)

The reproducible diagnostic is the ignored Rust integration fixture
history_p0 and the run-history-p0.py wrapper. Use independent processes
per 1/10/100 MiB, ten closed immutable segments, identical 1 KiB active
tail, nine alternating public CAS save/full-load observations. Clone
time, transaction time, full logical load, post-load exact transcript
comparison, and reopen of the store handle are separated. Every load
matches the full logical transcript; deliberate missing-segment mutation
in the isolated test DB must refuse. Measure on tmpfs then ext4; GNU
time RSS applies to the whole test process (including setup and
verification, not nofyd); WAL file length is not physical disk writes.

First WSL x86_64 debug build, SQLite on tmpfs:

| Archive | Hot save p50 / p95 | Full load p50 / p95 | Clone p50 | Test process peak RSS | Stored root |
|---:|---:|---:|---:|---:|---:|
| 1 MiB | 33.027 / 34.161 ms | 32.426 / 35.431 ms | 0.357 ms | 17,432 KiB | 1,506 B |
| 10 MiB | 300.141 / 302.655 ms | 297.133 / 301.207 ms | 3.893 ms | 50,468 KiB | 1,506 B |
| 100 MiB | 2,984.738 / 2,994.353 ms | 2,942.570 / 2,953.652 ms | 32.427 ms | 371,564 KiB | 1,506 B |

All three have exactly ten immutable segments. Their stored payload
bytes were 1,057,223 / 10,494,413 / 104,866,253; the metadata update
does not rewrite those segments. All samples and cold-handle checks
preserved the exact logical messages; deliberate deletion was detected.
Whole-process user CPU time 0.88 / 8.07 / 79.37 s, no filesystem-block
I/O reported on tmpfs; the nearly linear save/load delay here is not
physical disk latency, even before the ext4 comparison. Public
full-checkpoint save necessarily validates arbitrary replacement;
the profile quantifies the work which a *native append-only* path
must avoid, not permission to weaken the public contract.

Do not simply cache checked prefixes keyed by digest inside public
Checkpointer.save: an arbitrary caller still owns and can mutate
RunState.messages, and such a cache either scans/comparisons old bytes,
retains duplicate history in memory, or weakens missing/tampered
segment behavior. The native fast path requires an explicit append
boundary not a heuristic "old length matches" classifier.

### P1 design gate before implementation

Separate these operations rather than make every public full
Checkpoint a fast-path candidate:

- Verified full restore exports the current public logical version 1
  shape. A native running instance may additionally receive a private
  immutable head/authority witness bound to owner, lease generation,
  checkpoint revision, composition, range and exact current manifest.
  It is never deserializable caller-supplied authority.
- Native append/metadata commit accepts *only* an unchanged fenced
  sealed head reference, a mutable new tail or metadata delta, and
  current expected revision. The native core, not a plugin claiming
  append-only, owns the immutable prefix. Any operation capable of
  rewriting historic state goes through the validated full path or
  explicitly invalidates/rebuilds the witness. Public RunState still
  has its full compatibility view; do not pretend its mutable Vec
  is immutable. Identify which native commit paths are genuinely
  append-only and which hooks/context updates require the full path,
  register them with narrowly typed inputs rather than infer from size.
- Storage transition writes new immutable content and advances the
  fenced manifest/checkpoint root atomically under the existing
  authority. A metadata-only save reads manifest identity and
  relevant integrity references, not all historical payload bytes.
  An index must enforce positive segment existence and immutable
  predecessor relationships transactionally. If implementing an
  explicit catalog, use the same SQLite/Postgres/MySQL authority and
  stable foreign/manifest references; do not create a secondary
  database or stale refcount. Missing/rewritten/misowned dependencies
  cannot produce an accepted witness. Original content is verified
  on materialization; full import, export and cold validation preserve
  all original checks. Any later GC needs these same durable
  references and lease/branch pins.
- A new release/provider routing transition must authorize historical
  content separately from old execution composition. First prove
  unchanged-composition hot saves, then introduce cross-composition
  content reuse behind a versioned manifest and explicit migration.
  Old receipts, approvals, pending model/tool effects and physical
  dispatch authority do not transfer merely because bytes match.

Benchmarks P0 and P1 must compare identical archived evidence, same
new tail and metadata operation and separately report any remaining
full logical rehydration and serialization. Include native control,
restart, arbitrary replacement rejection, child isolation and
tampered/missing/sibling manifest cases; no false "O(1)" claim merely
because the root allocation is small. Keep P1 implementation out of
the C8 candidate until that earlier stage is fully merged.

### P0 ext4 control and event/Host attribution

Repeating the same 1/10/100 MiB checkpoint fixture on the WSL ext4
workspace volume (explicit TMPDIR under the existing build target)
gave hot save p50 33.882 / 304.374 / 2,990.144 ms and full load p50
32.274 / 297.343 / 2,946.277 ms. Root remained 1,506 bytes; all
missing-segment controls passed. Whole isolated process peaks
17,480 / 49,656 / 392,348 KiB respectively. WSL GNU time again did not
report filesystem-block I/O, so this is a filesystem-location and
matched compute comparison, not an exact block-write measurement.
The close tmpfs/ext4 times support eliminating repeated prefix
processing before tuning storage parameters.

Separately the existing native SSE loopback profile was extended with
optional host/client process snapshots and provider/event-clock phase
timings. The matched fixed request contains 112,820 identical-size
bytes, 10 messages, four identical filler turns and one stress turn;
only the mocked reasoning frame count changes. Each stress turn
completed with one physical request, exact ordered deltas/text,
confirmed usage and ledger, no residual processes. No paid calls.

| Reasoning frames | Run wall | Admission | Event-clock delta span | Post-terminal collection | nofyd RSS before / peak after collection |
|---:|---:|---:|---:|---:|---:|
| 0 | 562 ms | 239.5 ms | 49 ms | 4.1 ms | 481.2 / 481.7 MiB |
| 700 | 735 ms | 241.6 ms | 217 ms | 47.5 ms | 482.5 / 487.2 MiB |
| 7000 | 2116 ms | 238.1 ms | 1594 ms | 461.2 ms | 480.2 / 488.8 MiB |

Provider send was 0.102 / 2.181 / 18.699 ms; model-start to first stored
delta was 19/21/19 ms. Host process user+system CPU increments were
610/900/3260 ms, which may exceed wall time due to concurrent threads.
Client process peaks 34.4/35.3/45.2 MiB. This is a direct per-process
measurement rather than interpreting the old whole-command RSS as
Host alone. Most Host RSS was already present before stress (including
previous filler turns); the extra 7,000 frames add roughly 8.6 MiB of
peak Host memory in this fixture. It does not prove which allocation
creates the ~480 MiB baseline. The added event-span and observer
collection times scale with frame count; event-clock timestamps are
not end-user subscriber arrival timestamps. Next isolate actual
event serialization/queue/transaction work and Host initialization/
resident allocations. Do not label the whole 1.55 s increment as disk
writes: provider, adapter, runtime scheduling/queue and persisted
events are still separate possible contributors.

### P0 independent byte-work attribution and digest backend control

A component replay (same ten SQLite immutable row payloads, independently
timed fetch, raw SHA-256 and JSON decode, not an exclusive partition of
one live transaction) reproduced the dominant debug-build cost:

| Archive | Read rows | Raw SHA-256 | JSON decode |
|---:|---:|---:|---:|
| 1 MiB | 1.096 ms | 26.734 ms | 3.735 ms |
| 10 MiB | 6.923 ms | 270.152 ms | 31.205 ms |
| 100 MiB | 65.000 ms | 2713.534 ms | 287.014 ms |

Existing workspace dependency sha2 0.10.9 is explicitly configured
with force-soft; the native 12600KF WSL reports sha_ni. A separate
minimal offline program, exact same sha2 version, matched 1/10/100 MiB
bytes, five iterations each, compared force-soft and library default
runtime dispatch. Every digest matched an independent Python hashlib
SHA-256. No model, network or database involved.

| 100 MiB standalone digest | Median |
|---|---:|
| Debug force-soft | 3822.346 ms |
| Debug default runtime dispatch | 1507.605 ms |
| Release force-soft | 255.094 ms |
| Release default runtime dispatch | 50.805 ms |

The standalone loop does not have the same timing as SQLite's ten
payload replay and is not a release-mode end-to-end checkpoint result.
The upstream x86 backend chooses CPU SHA instructions at runtime and
retains software fallback (not a machine-specific compiler flag).
On other architectures default fallback behavior must be respected;
do not assume accelerator support merely from hardware branding.
This supports evaluating removal of force-soft with exact digest/
old checkpoint recovery and three-platform CI, **separately** from
the history representation change. A faster hash still hashes the
whole history and cannot meet the constant-unchanged-prefix work
objective. Production-profile full checkpoints must be measured
before making any release performance claim. The persistent digest
algorithm and bytes must remain SHA-256, not a different hash.

### P0 matched native SHA backend experiment (WSL)

An isolated candidate removes the workspace-wide `force-soft` feature
from RustCrypto SHA-256 0.10.9; the dependency version, SHA-256 algorithm,
serialized bytes, history identity domain and verification rules are
unchanged. Cargo feature inspection confirmed only default/std remain.
The x86 runtime backend selects acceleration only on a supported CPU;
do not assert equivalent acceleration on other platforms.

The same SQLite-enabled debug test and component replay (ten immutable
segments, fixed 1 KiB active tail, nine repetitions, tmpfs) measured:

| Archived MiB | Soft save p50/p95 ms | Default save p50/p95 ms | Soft load p50/p95 ms | Default load p50/p95 ms |
|---:|---:|---:|---:|---:|
| 1 | 32.811 / 33.080 | 19.614 / 20.256 | 33.108 / 34.093 | 19.123 / 19.992 |
| 10 | 304.660 / 304.735 | 175.557 / 179.710 | 295.445 / 297.390 | 170.686 / 178.328 |
| 100 | 3012.006 / 3013.561 | 1745.983 / 1752.253 | 2958.668 / 2966.006 | 1697.196 / 1712.316 |

The 100 MiB independent raw digest replay fell from 2713.534 to
1390.261 ms; JSON decode 287.014 to 275.204 ms, fetch 65.000 to
67.313 ms. Matched full-process peaks (including component replay)
were 463796 and 463836 KiB. All nine repetitions per size restored
exact full logical transcripts, root stayed 1506 bytes, ten segment
records were unchanged and missing-segment controls refused restore.
The non-SQLite test binary first built in this trial contained zero
tests; its empty result was not counted.

**This is a CPU-backend improvement, not the C9 P1 exit criterion.**
The remaining cost still scales linearly with old bytes. Do not
interpret debug timing as release throughput or the unchanged RSS as
event-path memory behavior. Public fully mutable Checkpoint remains
fully verified. Native execution must separately avoid prefix cloning,
reading, hashing and decoding for a fenced unchanged-history commit;
the AgentHost commit path currently clones all RunState, while
run_inner reads a complete logical checkpoint on entry. The legacy
destructive ContextUpdate replaces the entire message Vec and resets
raw-index provenance, so it must invalidate any native append witness
before a full validation path. No changes to context selection or
model intelligence are implied by the backend experiment.

Cross-backend compatibility was independently exercised in one isolated
SQLite file by a force-soft build, then a default build, then the
force-soft build again. Both the physical v1 legacy checkpoint and
physical v2 segmented checkpoint were saved/restored and appended
through all three revisions. The single immutable segment retained
exactly the same physical key and payload SHA-256 at each revision:
`history-segment-v1:8615a22abeeb48991497be9f0de8375b2a065414ff8b1af4f57be33486acf0cb`,
payload digest `4b3ae33fa25390c35e1efe79cf198679aa9f46cf6a6419039b56700507db9992`.
Python hashlib independently verified the actual stored bytes and the
production length-prefixed owner/composition/end/digest key on both
uncorrupted revisions. The third revision then modified physical bytes
without changing valid JSON structure: v2 load refused while the
unaffected v1 load succeeded. Three standard SHA-256 vectors passed
both builds. Reproducible test: `history_digest_compat`, compile with
`--features sqlite,sha2/force-soft` and with `--features sqlite`, then
run against a new private `sha-compat.sqlite` with revisions 1/2/3
using the soft/default/soft executables. All-feature Runtime library
regression with default backend passed 194 tests, 23 ignored, zero
failures (network tests requiring dedicated DBs not counted).

### P1 implementation boundary after source audit

There are two independent sources of linear work. The native storage
`encode_checkpoint_payload`/network `save_checkpoint` reload and validate
the old prefix, and `AgentHost::commit_with_media` clones the entire
`RunState` before submitting the public full Checkpointer update. The
latter cannot be fixed by changing only SQL. In addition,
`run_inner` and terminal-hook cleanup each independently obtain a
logical full state. P1 targets native *hot* writes first, not cold
restart or all model-request construction.

Prefer one private native live-history owner with an append-only
mutation interface (read-only index/slice, append, explicit
replace-and-invalidate). Ordinary model, input, tool, recipe, hook and
peer-message paths append; legacy destructive context replacement
invalidates the seal before changing indexes. Inspect all helpers
accepting mutable RunState (including finish_user_command and
CommittedToolEvidence::record); narrow their input to read-only history
plus the exact metadata they modify, rather than trusting a convention
that a mutable Vec was not rewritten. Existing SDK logical RunState,
Checkpoint, public save/load and RunOutcome remain the compatibility
boundary. An internal state parameterized by the history owner is a
candidate to avoid duplicating thirty metadata fields; prefer it only
if existing public struct literals, serde wire and type inference
remain compatible. Native history may still be resident in a Vec for
P1, but the sealed prefix must not be cloned or handed to an arbitrary
mutator in the incremental path. P2 removes the cold full
materialization requirement and introduces range-based readers, not
before P1 is proved.

The native segmented-commit authority obtains its seal token from the
same verified load/commit that produced the state: store identity,
owner, composition, fenced lease generation, expected revision,
authenticated head and exact immutable range/certificates. Tokens are
not serialized or constructible by public Checkpointer callers.
Store and AgentHost jointly own this path; do not expose an arbitrary
`trusted_append: bool`. Guarded/native backends opt in through their
actual execution authority; non-native plugins and arbitrary imported
checkpoints keep the full validation path. Both empty-root and
active-tail cases must be supported. No new request-replay behavior.

For storage, inspect one native immutable segment catalog (same database,
no second authority) with stable predecessor/root references and
positive reachability enforced within the same transaction. Only
verified new segments are admitted; once referenced, normal storage
operations cannot mutate their bytes or remove their predecessors.
Composition and ownership remain bound for P1. A versioned physical
format is permissible if old roots are read without data loss and
one canonical write path is defined; old representations are
compatibility inputs, not a second runtime route. A migration must
not require eager rewriting every user database. C10 alone enables
reclamation after all authorities and pins are accounted for. An
external raw database administrator, bit rot, or a disabled constraint
is outside normal native-operation immutability: revalidate the
digest on every materialization/export/recovery and on explicit
integrity scrub; do not claim that a metadata-only commit rehashes
unread bytes. Missing native catalog dependencies, stale heads, or
invalidated tokens must fail closed, not fall back to a lucky cache.

The fixed-tail P1 benchmark cannot be conflated with a pending model
request that intentionally contains a full, exact context. Such a
new request legitimately needs serialization; unchanged pending
request material must be treated as an independent immutable
request-intent artifact in a later measured optimization, never
discarded or regenerated from a different projection on recovery.
Likewise, media publication must preserve its atomic source/paired
tool checkpoint transaction, and projections must either carry
verified exact source certificates or use full validation where
required. Neither can be silently bypassed to improve a benchmark.

Acceptance: same fixture 1/10/100 MiB, equal new tail, metadata-only
and append separately; prove native commit avoids old payload read,
decode, hash and clone by instrumenting those operations, not just
wall time. Require independent full raw export and restart match;
arbitrary public rewrite, wrong owner/composition/lease/revision,
old witness after replacement, out-of-order concurrent update,
missing catalog segment, invalid context projection, branch/export,
media publication and unknown tool/model receipts exercise the true
native path on all three database backends. Keep older public
Checkpointer tests intact. Only then measure real coding/long-horizon
tasks with full and compacted request windows to quantify user-visible
impact, without limiting model context or changing execution decisions.

### P0 matched release-mode native profile

Both configurations compiled with identical `--release --features sqlite`
(soft additionally enables `sha2/force-soft`), the same complete native
SQLite test, nine samples, ten immutable segments, 1 KiB active tail.

| Archived MiB | Soft save p50/p95 ms | Default save p50/p95 ms | Soft load p50/p95 ms | Default load p50/p95 ms |
|---:|---:|---:|---:|---:|
| 1 | 3.485 / 4.098 | 1.295 / 1.477 | 3.499 / 4.293 | 1.472 / 1.998 |
| 10 | 32.248 / 33.135 | 12.167 / 12.561 | 31.629 / 33.196 | 10.907 / 11.838 |
| 100 | 352.531 / 364.452 | 140.672 / 146.645 | 339.328 / 341.194 | 130.171 / 132.345 |

Actual release savings at 100 MiB: 60.1% write p50 and 61.6% read p50.
Component-replay SHA-256 263.889 to 51.031 ms, JSON decode 52.538 to
51.846 ms, fetch 59.719 to 51.616 ms. Full test-process peak was
501720 versus 501948 KiB (including simultaneous replay intermediates).
The root remained 1506 bytes; all three fixture sizes passed full
history equality, reopening and missing-segment refusal. This proves
the backend improvement on WSL in Release, but the remaining
1/10/100 MiB slope and full history memory remain P1/P2 problems.
