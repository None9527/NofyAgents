# Audit convergence: correctness, authority, long-horizon scale

Baseline: C14 main d7bb73a0; local C15 candidate 06583703. Six independent
source reviews on 2026-12-30. This document is the scope and exit contract,
not a claim that any unmeasured optimization is complete.

## Target, non-goals and evidence

One official Main Agent, flexible heterogeneous Agent/Workflow/Tool/Event
programs, one trustworthy execution authority, optional component executors,
uniform platform-independent contracts with platform-specific implementation.
The Agent decides the semantic work and adapts to the goal. The Runtime
protects exact actions, identities, permission scope, cancellation, durable
receipts and recovery. It must not invent task budgets or restrict models in
the name of efficient engineering.

No second Main loop, second storage authority, fixed per-child budget, new
middleware tower, arbitrary context/media cap, or weakening of independent
verification. Preserve old immutable release identity. Do not unify materially
different SQL and lock sequences. All performance claims require same-workload,
same-model or explicitly deterministic control experiments. Count source
reduction separately from tests; more importantly count unique authorities and
repeated work, physical effects, requests, latency, memory and disk writes.

## Stage A — C15 correctness closure (implementation active)

| ID | Finding and evidence at audit | Acceptance |
|---|---|---|
| A1 | SQLite finish_run_native updates old run payload without active root + immutable identity proof; jobs::finish can move Closed to Waiting on exact replay. PG/MySQL has stronger terminal check. Static source risk. | Same real typed port fixture across SQLite, PG and MySQL: valid finish, exact replay no-op, changed outcome/identity rejected, superseded root rejected, no lost evidence or new provider/tool effect. Check job/session, ledger, event and receipts; same native transaction. |
| A2 | begin_execution / validate_begin lack parity checks on SQLite plain/job path; recovery rejection may legitimately settle a new failed command while preserving previous paused root. Static source risk. | Reject mismatched checkpoint/run/thread/composition/submission, invalid job status and FIFO violations; recovery rejection preserves old root and atomically records only its own failed receipt, with all three DB variants; no blanket early return on action settlement. Relevant recovery and crash suites stay green. |
| A3 | Rhai 1.25.1 tokenizer honors max_string_size; independent actual library experiment: same 512-byte literal rejected cold at 256, accepted at 1024, reused high AST evaluated at low to Ok(0). | Actual Nofy protocol/scope warm/cold orders agree with fresh compilation; same identity cache reuse preserved; no runtime policy changes. Distinct executor caches, only compile-semantic identity. |
| A4 | C15 file storage merge accidentally makes fs2 unconditional in lean native SDK; previous no-follow reads and shared lease open can block on FIFO before type check. | Opt in at existing Host/Sandbox/managed Memory boundaries; native downstream graph no Rhai/fs2/SQLite/sqlx where not required; default+full FS tests. Verify no-writer FIFO promptly refused by descriptor type, retained ownership/unlock/commit-uncertain semantics and no-follow intact. |
| A5 | Scope::spawn inserts live task before await save; cancellation can bypass error cleanup. Board already poisons ambiguous ack. Conditional source risk. | Fault inject interrupted save while owner remains alive, same-ID retry/reopen, zero spurious successful views or duplicate launches; if ambiguous fail closed with original evidence and recover exactly once. |

Four independent work packages A1/A2, A3, A4, A5, then integrated all-feature
tests and actual SDK consumer. Reproduce failures before fixes where possible;
record exact observed failure and distinction between source evidence, real
fixture and real-world outcome. No larger replacement of task journal in A5.

Closure: local clean commits on the existing branch, all affected crate unit
and integration tests, actual daemon/CLI/Host acceptance, strict Clippy/fmt,
module/architecture/ratchet gates and GitNexus index at exact SHA. CI-only
push after user authorization; Linux/Windows/macOS + actual PG/MySQL/SQLite
contract CI must pass before main. No silent downgrade or force push.

## Stage B — C16 one generic Supervisor, backend-owned transactions

Evidence: lib.rs gates supervisor under sqlite; supervisor.rs uses
SqliteStore/check_lease/db_error/rusqlite plus SQLite default type. Most
execution, lease renewal, child observation and worker dispatch already generic
over RuntimeAuthority. Host runs RunSupervisor<RuntimeHandle> for all stores;
network_storage/observe.rs shared_supervisor_contract is unnecessarily
sqlite-gated. The project already has shared typed ports and one runtime driver.

Implementation sequence: after A correctness gate, inventory module dependencies
and public re-exports; separate concrete SQLite implementation into existing
backend-specific code (or domain-private cfg module). Generic orchestration
uses neutral lease and domain errors; SQL/database time/lock order/commit and
notification fencing remain in adapters. Keep existing public paths where
appropriate, do not add a new crate or optional-client configuration burden
without evidence. Separate read-only SQLite APIs now acquiring the writer
rail only after concurrent last-committed-data acceptance; measure watcher
fan-out before optimizing. Preserve backend-specific numerical/lock semantics.

Exit: independent external network-only Runtime SDK uses
RunSupervisor<NetworkRuntimeCore> and erased RuntimeHandle, no rusqlite,
libsqlite3-sys/nofy-sqlite-journal or Rhai in normal graph. Actual PG/MySQL
Agent/Tool/Workflow, cancellation, stale lease/terminal replay/unknown effect
cases, independently observe committed results. SQLite and all Host fixtures
pass; Host local metadata can remain SQLite. No new authority.

## Stage C — C17 scalable attached task and peer messaging, not fixed budgets

Evidence: tasks.rs Scope::spawn counts 64 cumulative tasks; Board::send counts
1024 cumulative messages; each Task carries full parent RunState and
Journal::commit serializes whole Ledger. Lists/finish serialize entire outcomes,
automatic coordination reads one report per next model turn. These are source
paths, not measured e2e bottlenecks.

1. Establish real previous-version baseline with 65+ sequential attached tasks,
   1025+ ordered peer reports, 1/10/100 MiB parent history, and simultaneous
   children. Test mid-flight cancel, restart, branching, same-ID conflicts and
   ack uncertainty. Report complete task/result graph, model requests, clone and
   serialization bytes, DB write/read bytes, latency P50/P95, RSS, outcomes. Start with a no-model
   Board fixture at 128/256 messages of 16 KiB each: estimated cumulative
   logical payload copies are 129/514 MiB versus final useful payload 2/4 MiB
   (arithmetic estimate, not measured disk traffic). Instrument serialization,
   lock hold time and actual DB/WAL bytes separately.
2. Reuse single authority and proven immutable history/request identity;
   append task/message mutation records with exact CAS and retention references.
   Child snapshots become immutable refs to exact original evidence; no loss
   of heterogeneous state/permissions. Status/list/wait uses bounded descriptors
   and pagination; detailed results remain separately available. Distinguish
   total history from instantaneous capacity. Remove arbitrary cumulative
   caps only once the data plane can sustain actual scale, not by raising them.
3. At a safe point batch ready authorized peer reports in cursor order; maintain
   exact delivery, user steering and approval priority. No semantic regex
   filtering or hiding errors. Automatic delivery advances the recipient
   checkpoint's consumer cursor; manual reads do not acknowledge consumption.
   Check restart before/after recipient checkpoint, send revocation, and
   lost commit ACK with same-ID replay. Independent assertions on effect/result identity,
   order, delivery, failure recovery and model task success.

Exit: same logical work/evidence and fault cases, no duplicate physical effects,
   no silently dropped reports, 65+/1025+ pass without arbitrary total limits.
   Demonstrate data plane cost scales with new work and requested read range,
   not repeatedly cloning all parent history. No claims of e2e throughput from
   synthetic byte-only benchmark.

## Stage D — long-horizon context and physical request friction

Evidence: per-turn full history epoch/scope validation, raw range digest and
metadata scans remain; PendingModel freezes a complete model request, optional
hooks can freeze a second view. Default 262144 context window with heuristic
text estimate may pause even when actual route supports more. Do not confuse
C9 hot checkpoint write results with context building costs.

Profile before redesign: history 1/10/100 MiB layered scopes + native epochs,
cold and warm, no-compaction/auto context, model switch, exact original media,
large tools, streaming, and crash recovery. Separate context validation,
projection construction, freeze/persistence, DB, event and provider time.

Reuse immutable sealed history proofs and exact request objects under the one
authority; invalidated/new range revalidates, no stale proof reuse. Serialize
the same physical request once while retaining exact forensic/replay identity.
Separate provider-declared real capacity, explicit deployment constraints and
approximate estimates; estimates inform model-managed organization, not
manufacture a fixed hard limit. A known real route incapacity must fail honestly
or route through the explicit supported path.

Exit: same independent quality/evidence, cross-gateway and original-resolution
media acceptance, lossless re-read, repeated-run time/clone/write/RSS evidence.
Only claim validated savings at equivalent task success. Keep reference project
lessons (Codex coordination/storage boundaries, DeepSeek Session/Loop scoped
ownership, Comma unified ingress/ledger and host-owned I/O), not their unrelated
product topology or limits.

## Workload invariants for the subsequent convergence stages

- The existing developer-facing generic Checkpointer is a logical CAS store;
  writing index and task/checkpoint as two independent calls never creates an
  atomic admission. Any new scalable task/message operation must reuse the
  native authority transaction and the original lease. A generic in-memory
  test authority implements the same command semantics, not a different
  production algorithm. Existing serialized journals need a verified,
  idempotent migration or explicit old-version read, not a concurrent dual
  writer.
- Admission identity = exact root/parent/invocation, task_id, driver identity,
  arguments, and immutable snapshot identity. Snapshot content may deduplicate
  but does not convey execution authority. Snapshot includes the actual
  nonhistory RunState as well as history evidence and media references; do not
  pretend a pointer to the current conversation reconstructs a past task.
  A frozen snapshot cannot change when the parent is steered. Reference
  retention/GC must include unacknowledged launches and recovery leases.
- Status/await/join observations may read small metadata, but result/evidence
  read must return the original body, in order. A frozen prior public response
  format may be projected from the same current authority; no second backend
  or scheduler. Start/cancel/settle persists receipt before exposing success.
- Task history size is not resource capacity. Optional deployment limits,
  provider admission, physical concurrency, and explicit task budget still
  have truthful scope. Do not recycle an unresolved external effect, do not
  block users merely because 64 previous children finished. Model autonomy
  and human interaction are the acceptance subjects, not an operator's
  preconfigured plan.
- Context estimate, configured capacity and attested provider capability
  must be separate facts. A heuristic cannot become a definitive provider
  limit. Explicit deployment constraints remain respected; when capacity is
  unknown, expose estimate and allow evidence-preserving organization or real
  provider result, rather than silently inventing a universal cap.

### A2 control-admission refinement (reviewed before implementation)

Two independent source reviews established that moving the entire old
authorize call earlier would still be incorrect. It writes the controller
journal by a fenced CAS. Also attach_job acknowledges initialized input and
changes job state to Running before begin. The rejected-control path must not
restore a caller-provided old receipt after it was overwritten. The current
network adapter correctly rejects mismatched normal root/action results; do
not relax this check.

Use the existing authority and native transaction, not a new journal/table:

- Split descendant retry/cancel controller checks and Saved mutation from
  persistence: an opaque PreparedControl contains the exact control command,
  controller key, observed checkpoint revision, and optional next checkpoint.
  Keep the existing bounded controller data/route checks, epoch arithmetic and
  exact accepted-command replay; preparation performs reads only.
- Pure preflight happens before initialized ACK, session policy evaluation,
  or begin writes. A rejected command uses the existing command settlement
  path (Err) without changing root, job or session. Root-only retry keeps its
  actual model recovery and steering path; its controller conflict check may
  be done read-only before begin. A typed control admission validates the
  current root, original program, lease and optional management action
  receipt/digest/head, and the exact controller key derived from
  composition/thread/run. Revalidate expected controller checkpoint revision,
  including no-op replay, and original initialized input proof.
- Reuse SQLite begin_run_in_tx and save_full_checkpoint; factor the existing
  network begin_execution tx body into an internal helper, reuse native
  save_checkpoint_full with the original checkpoint epoch. One commit covers
  controller CAS, initialized job status and begin admission; no raw unchecked
  checkpoint write or parallel authority. New root/controller mutation cannot
  be reported as a failed command on uncertain transaction outcome; leave the
  original command pending and use exact durable replay on restart.
- Do not require an action receipt for an unmanaged SDK's valid direct
  recovery; when present, check its exact original control and FIFO within
  the transaction. Ordinary execution and command settlement remain existing
  contracts, not alternate agent loops.
- Verify both plain unmanaged root and submitted jobs: completed direct
  root receipt must not mutate without an explicit running begin; exact
  terminal replay is no-op, explicit legitimate resume remains possible.
  Extend the existing child_cancel invalid_recipient_cursor_or_command_body
  fixture: verify rejected action finished with its own error, original root/
  job/session/checkpoint unchanged, same ID replay exact, subsequent valid
  command not blocked, zero duplicate physical effects. For actual native DB
  acceptance, the same typed fixture must execute via real PostgreSQL/MySQL,
  not substitute mocks or claim an ignored test passed.

Implementation is intentionally gated on the first batch's full regression:
do not mix partial cross-backend redesign with currently unverified edits.

### Implementation and witnessed acceptance (local WSL, 2026-12-31)

The initial convergence candidate was `06583703`. The first audited
correctness batch was committed locally as `c3aac83f`; it did not include
the descendant-control transaction changes. Seven deliberately adverse
fixtures had failed on the old source: three receipt/identity/FIFO fixtures,
two high/low compile-cache identity fixtures, an unopened-reader FIFO
fixture, and cancellation while an attached task admission was awaiting
persistence. Each passed after its own repair. An initial integrated run
also exposed five real existing recovery-contract regressions from enforcing
public Running admission on an internal exact historical evidence replay;
the internal reactivation now validates the exact persisted old receipt,
rather than weakening the public admission contract. Targeted Runtime
recovery (134 passes), actual Host HTTP recovery and actual daemon SIGKILL
recovery passed before the first commit.

A2 subsequently replaced speculative mutation and receipt restoration with
pure PreparedControl plus the same authority's atomic begin. It retains
explicit read-only accessors for a third-party backend to implement the
contract; unsupported backends fail closed. The normal result settlement
and independent command settlement recheck action identity and FIFO under
the native transaction. An administrative Abandon still owns its separate
priority lane; older closed roots can settle their own pending action
without reacquiring a new root's authority. No storage schema or second
journal was introduced.

A second independent audit exposed two related cases: an unavailable
preflight read could be permanently settled as a semantic rejection, and
an unknown post-admission cancellation ACK was mislabeled as a failed
Agent execution. The latter was reproduced against the first A2 source
(actual test saw `failed` instead of the required `running`). The
descendant-control preflight now distinguishes a proven rejection from
indeterminate authority/evidence failure with a private typed result.
The latter remains pending; accepted grant and exact command can resume,
including after controller evidence becomes unreadable and is restored.
No text matching of Error strings is used. A successful native exact
pending-cancel absence is represented as false; DB/lease/codec failure
is an error. Ordinary root-only model retry still uses existing model
recovery semantics. The preflight reads are protected by exclusive root
lease discipline; the transaction grants the controller CAS, root, input
proof and job status together, not all arbitrary descendant read evidence
in one snapshot. Any future concurrent writer using the same root lease
must preserve that invariant or add explicit evidence revision validation.

Observed on the final control source before final integration:
12 child-cancel + 19 child-retry + 67 deterministic + 9 durable +
21 jobs + 8 model-recovery = 136 passed, zero failed. This includes
rejection with independent finished receipts, exact replay, SQLite trigger
rollback and reopening with no duplicate effect, and lost cancellation
ACK plus temporarily unreadable journal recovery. The native raw SQLite
contract also passed, covering identity, stale lease, initialized proof,
controller CAS and no-write replay, ordinary/coupled settlement FIFO,
Abandon priority, and legal independent settlement of an older closed
root. Its shared PostgreSQL/MySQL tests are compiled but ignored locally;
the real storage CI now explicitly runs both. The first A2 live build
passed 98 Host HTTP and 33 daemon/server regression tests (131 total),
including five actual process-crash reconciliation tests. That build
precedes the final preflight/ACK classification fix; do not count it as
the final complete integrated gate.

No external push or main update has been made. The final gate is a clean
local whole-stage checkpoint only after its actual completion; real
three-platform and network-storage CI remain separate remote acceptance
under explicit push authorization.

#### Final local gate

The final nine-crate all-feature no-fail-fast run finished all 124 test
suites. It produced 1,734 passes, one failing Runtime library fixture, and
109 explicit ignores (exit 101). The sole failure was the Human decision
fixture passing both a malformed root record and forged action digest and
assuming a particular rejection order. The new action identity check
correctly rejected the forged digest first. The revised fixture independently
asserts all three rejection invariants (root status shape, root/action
outcome correspondence, action identity), then uses a genuine SQLite trigger
to fail **after** valid root/job writes and at the final action receipt,
proving rollback. It retains the real reopen and exactly-once file effect
checks. No production code changed in that correction.

The strengthened individual test passed, then the entire Runtime library
was rerun: 219 passes, zero failures, 33 ignored, exit 0. Replacing only
that unchanged-implementation suite in the nine-crate results gives
**1,735 passes / 0 failures / 109 ignored across 124 suites** (not one
uninterrupted all-green invocation). Server HTTP alone passed all 107,
including the slow real workspace/process tests; actual daemon crash
reconciliation and all remaining suites completed. The separate independent
native SDK consumer passed 1/1 and its normal graph contains no Rhai, fs2,
or database drivers. All-workspace/all-target/all-feature strict Clippy,
repeated Runtime strict Clippy, format, contract, framework boundaries,
lint ratchets, module sync, platform welds, SQLite journal checks, and
format-blind-spot checks passed. Network-only test compilation, bare
Runtime and network+workflow compilation succeeded. Existing
feature-specific warnings are not claimed to be a warning-free lean build.

The 109 ignored tests are not passes. Native PostgreSQL/MySQL and Windows/
macOS still require the next CI run of this exact candidate. Keep the
first rejected run and separate replacement suite as evidence; no score
rewriting or weakening of assertions.


## Stage D — bounded-copy long-horizon execution and evidence convergence

C16/C17 closed the native task admission and recovery authority; the
independent network SDK consumer fixture then verified the documented
managed runtime and explicitly sized caller-owned runtime without a
workspace stack override. Stage D preserves those contracts while reducing
copy, persistence and projection work and making official V2 context
planning advisory, not a new inference boundary. See
[Stage D implementation and exact evidence](core-convergence-stage-d.md).

Local acceptance: 1,941 Rust passes, zero failures, 125 explicit ignores;
213 Python passes and four skips; actual nine-step three-backend workflow
114 Rust passes, zero failures, six conditional ignores, plus four topology
and three owned-daemon recovery phases; strict workspace Clippy and static
gates exit zero. Real official Main with DeepSeek completed the independent
four-case chain, including four compactions and nine settled physical model
requests, source removal and hard restart. These results do not establish
cross-platform acceptance until the exact candidate remote CI passes.

Residual: distinct immutable snapshot canonical hashing still scales with
the full history, as do uncached/historical proofs and exact physical
request materialization. Unclassified arbitrary task journal data still
blocks new unrelated media reclaim cuts conservatively; follow-up should
establish typed reference coverage without changing unknown to absent.
Continue only from measured costs and realistic workloads. No universal
context cap, forced media shrinking, second Main, or unsafe reclaim heuristic.
