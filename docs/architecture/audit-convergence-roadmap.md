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
   serialization bytes, DB write/read bytes, latency P50/P95, RSS, outcomes.
2. Reuse single authority and proven immutable history/request identity;
   append task/message mutation records with exact CAS and retention references.
   Child snapshots become immutable refs to exact original evidence; no loss
   of heterogeneous state/permissions. Status/list/wait uses bounded descriptors
   and pagination; detailed results remain separately available. Distinguish
   total history from instantaneous capacity. Remove arbitrary cumulative
   caps only once the data plane can sustain actual scale, not by raising them.
3. At a safe point batch ready authorized peer reports in cursor order; maintain
   exact delivery, user steering and approval priority. No semantic regex
   filtering or hiding errors. Independent assertions on effect/result identity,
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
