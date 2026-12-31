# Stage D: low-friction frozen context and physical request ownership

Local candidate: Main 0.3.21 / context-compaction 0.3.9. Integrates the
C17 independent SDK hosting correction (7f532587); no intermediate CI
push or main merge. This is a bounded architecture convergence stage,
not a claim that the whole working context has constant-time cost.

## Boundaries

- Agent reasoning, tool selection, exact original media, context recall and
  provider capacity are not limited to make a benchmark look fast.
- Logical RunState, Checkpoint, model request and task invocation schemas
  remain readable. Native history catalog and lease-CAS remain the only
  storage authority. A snapshot source is an opaque receipt from a
  successfully committed tool boundary; it is not a module-supplied path.
- New native optimization is optional for external Checkpointer adapters.
  Unsupported stores keep the C17 full logical snapshot behavior. No
  alternate journal, new DB table or unconditional dual write is added.
- Scope settlement, durable receipts, cancellation, human control, exact
  provider result, and old module version semantics remain authoritative.

## D1 — shared live tool boundary

LiveState holds an immutable Arc snapshot with copy-on-write mutation.
Ordinary synchronous tool views no longer copy the full transcript merely
to dispatch. A retained child/evidence view preserves exact old messages
and nonhistory fields across subsequent parent changes. Mutations clone
only if a retained reference requires divergence. Public RunState stays a
logical value. Native history seals are still invalidated by arbitrary
mutation/replacement; append preserves the old immutable prefix.

Same-process Debug operation profile, 12 repetitions, old deep copy vs
new Arc acquisition (ns; acquisition only, not tool/Agent latency):

| Prior text bytes | Old median | New median | Old max of 12 | New max of 12 |
| --- | ---: | ---: | ---: | ---: |
| 1 MiB | 46,743 | 35 | 322,214 | 503 |
| 10 MiB | 649,897 | 278 | 4,278,160 | 813 |
| 100 MiB | 34,437,583 | 577 | 37,912,394 | 1,241 |

Retained state may still require a full copy on actual divergence;
we do not claim that all distinct parent states become zero-copy.

## D2 — native immutable task snapshot fork

The already committed source root supplies its immutable v3 catalog
head and hot-tail metadata. The frozen tool context carries a weak exact
Arc binding to an opaque lease-bound NativeHistorySeal. Admission verifies
source owner, composition, revision, epoch, relational head, and digest
of the exact serialized source-root bytes. The existing catalog creates
an independent destination lineage over that same visible prefix. The
destination root and C17 task/marker/index/proof records commit in one
native transaction under the original fence. Source reassignment, late
sibling CAS failure or same-version root-payload corruption cannot
publish a partial snapshot. The original root may then be replaced.

Existing C17 canonical logical snapshot digest remains unchanged, so old
snapshot proofs retain their meaning, and restored logical state is
verified. No new identity format or second history catalog. The source
root contains only the tail, plus all nonhistory RunState. Raw media
remain references; reachable history nodes and original bytes are pinned.

Actual SQLite A/B: two *different* parent states at each size, same
workload and same program; C17 path is forced by omitting the native source
capability, not by weakening validation. Source replaced, then both
snapshots reopened and checked against original ordered state.

| Old prefix | C17 checkpoint payload bytes | Fork checkpoint payload bytes | Shared immutable blob bytes (both) | Old admission us (2) | New admission us (2) |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 MiB | 2,102,882 | 5,970 | 1,048,739 | 51,685 / 52,182 | 32,461 / 33,039 |
| 10 MiB | 20,977,250 | 5,970 | 10,485,923 | 512,650 / 505,009 | 305,782 / 306,855 |
| 100 MiB | 209,720,930 | 5,970 | 104,857,763 | 5,093,993 / 5,127,162 | 3,095,404 / 3,088,813 |

The 100 MiB checkpoint root payload is ~99.9972% smaller; this is
stored payload size (not cumulative physical I/O; blobs are additional).
Hashing the full canonical RunState still costs seconds, as measured.
Full recovery, true COW divergence and unsealed-source cases are not
O(new tail). No result asserts a model latency improvement. Actual
PostgreSQL 18.7 and MySQL 8.4.13 passed the same native source/fork,
rollback and recovered state contract; local runtime source corruption
fault injection also passed on SQLite. CI uses PostgreSQL 17.

## D3 — physical request handoff

For persisted requests, the pending post-hook/post-policy exact request
becomes the sole retry authority in the same checkpoint that clears the
redundant prior prepared hook view. An interrupted pre-admission hook
retains its prepared state; legacy nonjournaled paths retain their
original completion boundary. The model journal still owns physical
request receipts; no mock success, unknown retry or policy bypass.
A large-input fixture with a hook-modified physical request lost the
primary result commit; one hook, one model call, exact persisted request
and correct recovered result. Existing hook, model journal and prepared
context suites passed 19/19. The actual value request is still materialized
and persisted; this change removes only a redundant earlier representation.

## D4 — local projection source proof reuse

Only active local projection sources covered by the verified immutable
native history seal reuse the exact source digest. The current range,
input anchor, native tool shape, entire overlay and projection ownership
remain checked; unsealed/new ranges and public SDK state always validate
fresh. A raw rewrite invalidates the seal. Native epoch/historical scope
proofs remain independently validated, not silently treated as identical.

Actual SQLite profile, six repeats, strict logical view vs sealed
projection; both generate exactly equal working messages, leave original
history intact, and reject a changed input boundary and mutated source.
The median of six samples is reported as the mean of the two middle
observations (microseconds).

| Prior text | Strict view | Sealed view |
| --- | ---: | ---: |
| 1 MiB | 30,654 | 48.5 |
| 10 MiB | 307,667 | 61 |
| 100 MiB | 3,157,176 | 76.5 |

These timings cover this projection operation, not end-to-end context
construction or model inference. No hidden cap or change in note contents.

## D5 — planning estimates versus actual model capability

The official context-compaction 0.3.9 selects indexed_compaction_v2.
The desired context size still guides compaction planning. The heuristic
text estimate cannot preempt an otherwise valid request; the route's
actual recognized limits or provider rejection remain authoritative.
No added user configuration burden, and existing indexed_compaction_v1
and scripted policy behavior is preserved for frozen releases. Native
context factory builds without the Rhai feature, while interpreter
specific tools/session policy remain feature-gated and legacy script code
fails explicitly when not enabled. The no-Rhai test passed: V1 stops before
physical admission, V2 forwards exact larger input once, and a true
provider capacity refusal remains a refusal.

## D6 — original media retention and conservative coverage

The actual SQLite/PostgreSQL/MySQL reclamation contracts now include a
mixed, segmented transcript with an original media object reachable only
through a child's immutable snapshot after source replacement. An
independent earlier authorized disposable cut completes physical deletion
while the new snapshot retains the exact original media bytes. Reopened
storage recovers exact ordered child context and the same child journal
reopens again: one dispatch total. The original late-pin/reclamation race
remains unchanged, and new unknown-coverage candidates are refused.

This test exposed an existing conservative C17 integration gap, not a
new fork-specific failure: arbitrary checkpoint data, pending tool
arguments/results and unclassified journal fields can cause native GC to
refuse **new unrelated** reclamation proposals even with no direct
matching checkpoint. It is unsafe to treat such heterogeneous content as
absence. The test preserves the rejection and the already-authorized cut
still completes. A later phase needs typed coverage of native collaboration
metadata and externally supplied values, not a heuristic whitelist or
an unconditional garbage collector. No claim of universal GC availability.

## Final gate

Targeted real triple-backend, model journal/hook, sealed projection and
no-Rhai tests passed. Static architecture and strict workspace all-target
all-feature Clippy passed, including module synchronization (18 packages,
15 imports), contract checks (43 operations and 41 MCP actions), release
packaging (16/16), platform and SQLite gates and native feature matrices.
The final uninterrupted local CI-equivalent workspace sequence passed
**1,941 Rust tests / 0 failures / 125 explicitly ignored across 169 test
result groups**, including the independent native SDK and no-Rhai V2
context test. Python discovery passed 213 tests, with four explicit skips
(217 tests total).

The complete real storage workflow sequence passed all nine step groups
on isolated SQLite, PostgreSQL 18.7 and MySQL 8.4.13. It recorded 114 Rust
passes, zero failures and six explicit conditional ignores across 19
result groups; those conditional downstream/frozen DB cases were exercised
by dedicated real network runs, including both managed and caller-sized
independent SDK hosting paths. Four prepared-topology tests and three
owned-daemon crash/recovery phases passed; all actual network Runtime,
Host session/retirement, isolated campaign, release handoff and Eval
storage tests succeeded. The crash fixtures verified single physical
effects and no unknown verifier replay. Counts overlap with the separate
workspace invocation and must not be summed as unique tests. Real
Windows/macOS execution and GitHub CI are still remote acceptance, not
claimed from local WSL evidence.

Initial exact official Main real-model smoke on the user-authorized
DeepSeek route passed four of four goals and all terminal/physical/ledger
checks. Configured planning target 512, actual input about 9K provider
tokens per request, no early estimate-induced pause. Four physical
requests, 36,851 input plus 218 output provider-reported tokens, zero
unsettled/unknown receipts, hard Host restart between the second and
third turns, historical versus corrected values independently matched.
The /compact text request did not produce a compaction event in this
user-text-only fixture; it is valid evidence for intact long input and
restart continuity, **not** evidence that a real compaction occurred.
A separate tool-output fixture requires an actual compaction event and
exact historical recall after removing its isolated source file.

The separate tool-output experiment with planning target 2,048 completed
all four business goals and reconciled five physical requests, but its
strict compaction requirement failed (zero events). The closed source was
too large for that fixture's planned compaction sample range. An
independent eligible fixture at target 65,536 and threshold 1% did
produce one compaction. It exposed an existing evaluation-accounting bug:
the main-loop model_started count was one while the reconciled native
ledger and independent gateway agreed on two physical requests
(one compaction, one main inference; token receipts agreed exactly).
The evaluator now uses the existing strict physical_call_receipts helper,
not the main-loop event count; missing/unreconciled counters and mismatched
gateway deltas fail. The direct single-sample test also requires exactly
one physical call. Both prior experiments remain recorded as failed strict
campaigns, not retroactively reported as passes; no uncertain operation
was repeated. A fresh eligible model chain tests the corrected oracle.

The final independent eligible real tool chain passed all four cases,
including actual read_file, correction, source removal, owned Host hard
restart and exact hidden historical seal and corrected current value.
There were four compaction events and nine settled physical calls
(54,332 input, 7,369 output tokens). Main-loop calls by case were 2/1/1/1,
whereas physical requests were 2/3/2/2; all independent gateway counts,
token accounting and terminal checks match. No unknown receipts, orphan or zombie remained after owned-process cleanup. The real model answered from its retained working view
without invoking context_evidence in this run; do not mislabel this as
an observed original-evidence API read. Exact original evidence remains
covered by the native projection and storage tests.

## CI follow-up (2026-12-31)

The first combined candidate ef8bcc0d produced 11 successful jobs, two
failed jobs, and four macOS runner cancellations before any job steps.
The Windows default-feature workspace failed to compile the shared frozen
snapshot fixture (job 163653279891: optional network-storage UUID was not
available with SQLite alone). The release gate failed exact preset
regeneration (job 163653280164: context_window description was missing
from the generator). Neither demonstrated an execution-semantic defect.
The shared test fixture now uses the existing tempfile random identity
instead of the optional UUID dependency. The preset generator emits the
existing schema's identical advisory description, without changing the
schema constraints. Assertions and production execution are unchanged.

Corrected local gates completed in WSL with exit 0: SQLite-only 214
passed / 0 failed / 11 ignored; default whole workspace 1,939 passed /
0 failed / 38 ignored (167 suites); preset regeneration exact diff;
scripts/check-release.sh 1,258 Rust passes / 0 failures / 53 ignores
(99 suites, including 15 real sandbox tests with zero ignores),
Python 213 passed / 4 skipped, and deterministic replay 7/7 with zero
regressions, no orphans and full recovery parity. Dependency boundary and
platform ratchets passed. These invocations overlap and are not additive.
The earlier remote real backend contract passed; the corrected candidate
still requires remote CI, including the cancelled macOS jobs.
