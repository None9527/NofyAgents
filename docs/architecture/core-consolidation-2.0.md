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
