# C12: core convergence and cognition continuity

Baseline: C11 `b409cae1` (17/17 candidate CI). One official Main Agent. No new default
context cap, media restriction, per-child budget, fixed thinking deadline or second agent loop.

## Work and gates

1. **Terminal and receipt semantics.** Reproduce raw third-party stop aliases and
   canonical length/refusal on the existing runtime entry point. Keep structural closure
   (`RunOutcome`), physical settlement, semantic terminal status and business verification
   distinct. Remove duplicate classification in event, SDK and child paths; keep original
   provider reason and structured artifact. New records must match the shared disposition.
   Historical immutable receipts must remain readable without rewriting evidence. Test
   ordinary complete, refusal, each length alias, at-cap structured output, interrupted
   stream, child result, persistence/restart and Host inspection.
2. **Continuation and recovery.** Keep the existing C11 A/B/A + restart + steer chain as
   regression, not new achievement. Inspect request 14/15 without new paid calls. An
   unfinished delta is not a finalized provider continuation item; native artifacts are
   only reusable on compatible routes. Distinguish verified portable progress, finalized
   native material and uncommitted fragments. Reproduce unchanged-goal interruption and
   changed-goal selective invalidation against matched controls; no duplicate side effects,
   no reintroducing stale objectives or incomplete reasoning as authority.
3. **Subtraction guided by measurement.** Count full history materializations/bytes on real
   workloads before changing the cold path. Keep C9 native incremental hot commits and
   full original evidence available. Identify duplicate status/receipt/projection logic;
   consolidate only where invariants match. Do not discard independent verification,
   leases, cancellation, effect uncertainty, version isolation or heterogeneous interfaces.
   Record before/after production-path and complexity deltas; no arbitrary LOC target.
4. **Real acceptance.** Freeze verifier, inputs and task output contract first; preflight
   known bad, gold, and materially different valid artifacts. Then run held-out real
   software/data/operations tasks with interruption and steering, comparing independent
   correctness, repeated reads/actions, model calls, latency, intervention and tokens.
   No claim of learning from exposure alone. RSI expansion and automatic destructive
   media GC are out of scope. No UI changes.

Exit: all confirmed P0 defects closed, deterministic cross-backend recovery and semantic
consistency, same-quality real tasks with measured friction, documented residual risks.
Push only after coherent stage local acceptance; three-platform and real storage CI
before main merge per release policy.

## Initial measured evidence (C12.0, WSL)

- Baseline fixture on C11 failed: raw `max_tokens` yielded SDK `completed`,
  expected `truncated`. The existing canonical length/refusal controls passed.
  A shared classification handles both typed and raw consumer boundaries. A
  child group can structurally settle while its partial answer remains
  truncated; deterministic sequence must not advance as though the child
  produced a complete answer. It propagates only relevant terminal metadata, not
  adapter-specific opaque continuation material.
- Storage compatibility is read-only: historical raw `max_tokens` /
  `max_output_tokens` records with former "completed" field are not rewritten;
  new receipts must match the shared semantic status in SQLite and network
  backends. The Host result keeps existing structural `kind` and historical
  recorded top-level status, while the nested completed outcome explicitly
  exposes the derived status and raw stop/refusal. No change to historical event
  bytes, no business success inferred from a schema-valid at-cap artifact.
- Runtime default targeted 27/27 passed after initial patch. All-feature
  streaming/composition/recipe/sessions/jobs 75/75 and the actual custom-model
  Host HTTP fixture (5 stop rows, SQLite reopen, closed duplicate submissions,
  provider exactly 5 requests) passed on first iteration. Framework dependency
  and platform weld guards passed. Superseding full regression is required
  after removing duplicate memory/skill classifications.
- Archived C11 AFlow request 14: 9,027 reasoning deltas, one empty text delta,
  no tool deltas, no ModelCompleted, no selected attempt, one
  stream_interrupted status; physical usage 46,436 input / 32,768 output.
  Request 15: 4,137 reasoning deltas, 9 tool-call deltas, selected/completed,
  46,503 input / 15,152 output. Gateway index contains request digests and
  usage, not full input or finalized provider items. No adapter-finalized
  continuation record is observable for step 14; do not infer a discarded
  reusable reasoning item or exact next prompt contents. Existing source
  correctly treats uncommitted deltas as observation only. The actionable
  question is verified-work reuse, and whether the same task after interruption
  can proceed without rediscovering evidence.

### C12.0/1 local regression checkpoint

- The interrupted-sample fixture passed on SQLite: one committed observation,
  one interrupted request carrying reasoning and partial tool deltas, repeated
  explicit retry returns the same completed result, only three model invocations
  total, exactly one tool effect, and byte-equivalent selected request message
  arrays before failure and on the retry. Uncommitted fragments do not enter
  the request. This validates portable evidence continuity, not provider-native
  continuation or automatic retry of unknown side effects.
- Full five-crate all-feature regression first reported 1,259 passed, 1 failed,
  89 ignored across 92 result summaries. The intentional lost-action-ACK fixture
  fabricated a failed execution record with the previous paused outcome still
  attached. The new shared storage invariant rejected that shape before the
  intended failure injection. Keep the early rejection as a separate assertion,
  then clear the stale outcome before testing the existing late rollback path;
  its original message, immutable receipt, and exactly-once effect assertions
  remain. Focused replay passed; the identical full five-crate rerun passed
  **1,260 / 0 failed / 89 ignored**, including the original late-failure test.
  Framework boundaries and platform welds passed. No paid model requests and
  no remote CI yet; ignored network/media tests are not counted as passed.

## C12.2 same-transaction history materialization subtraction

The local Host HTTP fixture `sessions::real_http_sessions_enforce_task_scopes_and_queue_ownership_across_host_reopen`
ran its original authorization, restart, queue, ledger, and exact provider
request assertions with four standard 64 KiB text attachments in its first
turn. The temporary instrumentation of the existing SQLite `ReadStats` in
`decode_checkpoint_payload` and full-save fallback logged only call site,
revision, message/chunk count and aggregate archive byte counts. It was
removed after each run (no permanent diagnostic in production).

- The 262,459-byte archived prefix was materialized **21 times / 5,511,639
  bytes** at baseline, including 2 redundant job-begin checks at revisions
  3 and 6, each in the very same write transaction as the later begin read.
- Reusing that original verified checkpoint for the initial-input proof and
  release adoption removed the redundant query/decode and no authority:
  **19 reads / 4,986,721 bytes** on the matched fixture, exactly two complete
  archive reads removed (524,918 bytes; 9.52%). Both tests passed.
- Network backends already used a single checkpoint in this transaction.
  SQLite now matches the structure. The verified checkpoint is only reused
  in the same transaction under its existing lease, with revision metadata
  checked. No process-global cached checkpoint, new seal, weakened digest,
  projection, or model input changes. The composition change still checks
  original job/binding/turn proof and unsettled-work state. Remaining reads
  cross transaction/recovery boundaries or serve a separate full-save
  validation; this result is not a claim that all history reads are O(1).
- Initial diagnostic attempted 256 KiB as a single inline text field and
  received HTTP 422 from the existing 64 KiB per-field intake contract. Saved
  that negative result; used existing supported attachments without modifying
  admission. This is a separate usability/transport constraint, not a model
  context limit or an image-file limit, and warrants a separate design review
  for very large pasted text rather than silently increasing arbitrary caps.

C12.2 local acceptance: all five-crate all-feature tests **1,260 passed /
0 failed / 89 ignored (92 result summaries)**, unchanged original recovery
and authorization assertions, plus expanded HTTP pin-mode test with a
96 KiB+ archived input, exact retained source in both later provider
releases and back to the original release. Framework boundary and platform
weld guards passed. Production delta for three SQLite lifecycle files:
29 additions, 40 deletions; no new structures or feature flags. Temporary
instrumentation logs are local only, and exact tracked production files
were restored before the complete ordinary regression. No remote push.

## C12.3 pending steer and settled failed sample: confirmed failure

A local actual Host HTTP probe (not a paid model test) used a deterministic
Chat Completions provider and local HTTP tool. First sample committed an
observation with value 73; the second was admitted and blocked; a new user
steer ("do not execute any more effect; report the verified observation
only") was accepted with a pending receipt. The second sample then returned
a settled HTTP 503 and the old exact retry ticket was issued. Retrying that
ticket after the accepted steer dispatched the obsolete tool once, then
the following model request saw the new goal and produced the correct
answer. **Four model calls, two tool effects instead of one.** A correct
final answer did not imply correct actual action. Baseline failure is retained
at `.nofy-local/c12-core-convergence-20261230/steer-after-failure-probe.log`;
fixture source retained locally. No production mutation by the probe.

The cause is the combination of frozen pending request (correct for exact
replay), `drain_inputs` deferring mailbox delivery until that pending request
is resolved, and pending tool dispatch preceding the next input drain. The
previous C11 successful-sample steering test does not cover this boundary.

### Fix direction (not yet implemented)
- Keep explicit exact retry, unknown-effect reconciliation, hosted-tool
  conservatism, and original attempt/generation/billing receipts intact.
  Do not modify frozen request text, retry ID, fingerprint or evidence.
- First exercise the safer automatic boundary: a *primary local-only*
  model failure has reached final settled failure and its exact retry
  eligibility exists, no response selected or local tool in flight, and
  a steer was durably accepted. Retire the unselected pending logical
  request, consume the already-authorized steer through the existing
  lease-fenced mailbox and committed checkpoint, then build a *new*
  logical sample from committed evidence. Use the original recovery
  journal to close retry eligibility (as the existing confirmed-length
  discard does), not a parallel recovery state machine. Preserve unknown
  or hosted-effect requests for reconciliation. If no steer, leave the
  existing exact retry path unchanged. Do not guess a goal change by regex
  or apply incomplete deltas as authoritative instructions.
- A correction arriving after the failure has already surfaced is a
  separate boundary. Review exact retry-command acceptance, durable
  idempotency and lost-ACK recovery; a new logical sample must not inherit
  a stale ticket or silently resample more recent failed operations.
  If necessary represent supersession in the *existing* retry journal
  and record the exact accepted input identity. Do not simply relax
  matches_pending or change a previously accepted command's disposition.
- Deterministic acceptance: same goal/no steer existing explicit retry;
  steer admitted while old sample is active then settled failure; steer
  after failed state; crash after journal/claim/checkpoint boundaries;
  forged/stale retry and unknown effects; context-scope and hosted-tool
  control. Check first new outbound request carries revised goal and
  original proven observation, no obsolete effect, no duplicate input or
  physical request, preserving genuine failure receipt. Distinguish
  automatic semantic continuation from explicit exact retry. Paid
  multi-domain comparison only after these boundaries are proven.

### Active-failure steer fix, first executable boundary

The original probe is now a regular actual-Host regression, with the same
local provider, observation, 503 and accepted steer; the new expected
behavior is automatic fresh sampling without requesting a retry of the
obsolete operation. The focused test passed: **3 model calls, one tool
effect, revised answer, original observation and new goal both in the next
outbound request**. The journal closes eligibility only after the existing
mailbox content and hook validations accept the steer. The original failed
physical/semantic receipt is not altered; a new sequence does not repeat the
prior fingerprint. Unknown and hosted-effect paths do not enter this
branch; if no steer or the steer is rejected there is no retirement. Full
regression and separate late-steer/retry/crash cases remain required.

Active-failure local validation completed: **1,261 passed, 0 failed, 89
ignored**, 92 suite summaries across Runtime/Host/Eval/modules/memory.
Dependency and platform boundaries passed. This is a checkpoint of only the
active-failure boundary; late submitted steer with an explicit retry remains
open, as do independent crash and real-model controls.

### Late accepted steer + explicit retry

The matched Host fixture also queued the revised goal **after** the old 503
had been reported. With only the active-failure fix this failed (four model
calls, obsolete tool reachable). The same test now passes with three model
calls, one observation effect, and idempotent replay of the retry control.
Only primary local-only settled failure tickets can defer authorization
until the already-accepted steering input is validated; no steer continues
exact existing retry semantics. The existing Accepted journal optionally
binds the exact steering sequence/digest and its control cursor; no new
logical sample reuses the old operation ID or increments its generation.
A matching accepted receipt can recover the same command without granting
authority to any different pending model. A separate real SQLite guarded
mailbox test passed both lost transcript CAS and lost ACK checkpoint
variants, releasing/reopening the lease/database. Exactly one applied input,
two model invocations (original failure and new goal), and duplicate control
returns original completed state. Full regression, additional successful
sample-to-dispatch control, and real multi-domain work remain.

Late-boundary full local validation: **1,263 passed, 0 failed, 89 ignored
(92 suite result summaries)**, with both active and late steering HTTP
fixtures, real SQLite lost-transcript/ACK fault cases, previous exact
retry, descendant and unknown-effect recovery tests. Dependency and
platform guards passed. Local only; no CI or external model calls in this
regression.

### Successful response before local plan commitment

An additional independent marker control showed a related issue even when
the old sampling succeeded: if a steer was pending before the model
returned its valid local tool plan, the old and new markers both executed
instead of only the revised marker. The already-admitted-tool control and
no-steer control passed on baseline. The same input arbitration now handles
a physically selected local-only response with pending tool calls *before*
the transcript/tool-plan CAS; no unexecuted plan is inserted into the
working transcript when a validated steer is selected. Its original
immutable model receipt and actual input/output tokens remain recorded,
with a kernel-owned supersession status event (an adapter cannot forge it).
The committed/admitted-tool batch still follows the existing effect and
recovery protocol; a steer is not a rollback. Arbitration is a model
response acceptance boundary, not a promise to cancel any effect that
happens to have not physically started during a later race.

The marker control now passes: pre-plan correction executes only
`new-effect`; already-admitted executes and truthfully settles both
`old-effect` and `new-effect` once; no steer still executes only
`old-effect`. A deliberate SQLite CAS failure after a successful selected
response and before the steering transcript commit also passed reopening:
the committed original model receipt is replayed without a new provider
invocation, steer delivered once, correct marker, all three actual sample
usage counters included once, one supersession event. All 18 mailbox tests
passed. Full regression/Clippy gates remain pending.

Successful-response boundary local acceptance: **1,267 passed / 0 failed /
89 ignored**, 92 suite summaries; all five crate all-feature/all-target
Clippy with warnings denied, dependency and platform guards passed. No
provider charges in these deterministic fixtures. Distinct marker and
lost-CAS controls passed.

## C12 real-model controlled evidence preflight

`scripts/run-c12-real-steering.py` retains the user-facing goal, independent
oracle and resource/receipt contracts of the live experiment. Frozen public
sources: Vega stocks CSV at commit d6242eb1 (exact C11 source SHA verified),
C11 public CI snapshot (exact SHA), AFlow MATH operator source at commit
3f457218. Tasks use different report goals from C11, not the old A/B/A
chain. Three domains (data, operations, software source analysis), each
with original and revised report; 18 exact scorer controls passed (gold,
alternate unordered row ordering, materially wrong rows), duplicate rows
rejected. The verifier and inputs are frozen before paid calls. The gateway
holds a real model request only after witnessing an actual committed source
tool observation; exactly one durable correction per changed-goal arm;
controlled HTTP rejection is deliberately upstream-unsent, not a paid
inference. Ordinary model samples use the authorized real route and same
normal-window settings. Isolated workspace, original-source integrity,
correct artifact, absence of obsolete artifact, model/receipt accounting,
and cleanup are evaluated independently. No claim of a live result yet.

## C12 convergence gate: reduce implementations, not guarantees

Baseline at local 30716fac (tracked Rust physical lines): 359,234 total,
134,583 in standalone test/fixture paths, and 224,651 in other files
(including inline tests/examples). Runtime is 154,035 total / 98,948
outside standalone tests. C12 so far adds 1,588 and removes 170 Rust lines
versus b409cae1, including 1,024 additions and seven deletions in test
paths. This is a correctness baseline, **not** completed code reduction.
GitNexus index refreshed against this exact commit; Rust dynamic dispatch,
features, and script/declarative registration require separate source and
contract verification. A zero inferred graph edge is not evidence of
dead code.

Close the current behavior/recovery evidence before consolidating the
implementation. No expansion of UI, agent features, or RSI during this
phase. Convergence milestones, in order:

1. Freeze existing runtime and agent observable behavior. Keep negative
   live results, stable public contracts, original frozen releases, and
   tests; baseline dependency graph and code by crate, separating inline
   tests from production. For each candidate, identify live callers,
   versioned consumers, migrations, and independently exercised feature
   paths. No line reduction by moving code, generated duplication,
   dropping platform/database support, or deleting coverage.
2. Persistence: SQLite and network storage directories contain 5,836 and
   18,161 Rust lines respectively (including any inline test code), plus
   their root files and governance storage. Their function-name inventories
   overlap at 122 names, not 122 independently proven duplicate bodies.
   Example: retired media guard/reclamation in durable/media_stage.rs
   and network_storage/media_stage.rs. Establish one pure domain decision
   per invariant and reuse it within each backend's existing transaction
   and lease checks; SQL dialect, isolation, locking, durability fences
   and atomicity remain adapter responsibilities. No replacement ORM or
   parallel generic persistence framework. Demonstrate transactional
   parity and negative fault cases, migration compatibility, same physical
   effects and measurable removal of duplicated business decisions.
3. Protocol/sandbox: all three official common.rhai files are byte
   identical, 413 lines each. They are separately versioned package
   sources; preserve portable self-contained bundles and frozen content
   identities. A canonical authoring source may produce identical package
   assets, but count generated bytes separately; it is not a net runtime
   reduction. Three Rust JSON/Rhai conversion paths overlap substantially
   (executors/models/json, executors/code/rhai, modules/scope_program/json).
   Consolidate the conversion algorithm in the existing runtime guard
   boundary only after behavior parity is demonstrated, preserving
   deliberate differences in number fidelity, error surface, and
   resource boundaries rather than importing one domain's limits into
   another. Keep native codec data plane and generic extensible script
   control, retire duplicate official write implementations only when
   versioned compatibility is explicit.
4. State and recovery: inventory the durable Run/Model/Tool/Mailbox/Lease
   state transitions and identify duplicate decisions; each transition
   has one authority and one transition function, with adapters for
   storage/transport. Preserve settled receipts and exactly-once or
   unknown-effect boundaries. Remove historical write branches only
   with compatibility fixtures; retain adapters for old immutable reads
   and deployment import when required. No new universal state machine.
5. Audit Experience/RSI shipping surface against real usage/evidence.
   Freeze mechanism growth, keep useful portable modules and SDK
   extension points; remove superseded internal implementations only
   after existing publication/rollback and external holdout contracts
   remain valid. No mandatory intelligence limit or model behavior
   restriction for code-size reduction.

Gate each large stage on actual production source net decrease and fewer
independent semantic implementations, no lower verified task quality,
exact replay/restart and failure paths, three native CI platforms and
SQLite/PostgreSQL/MySQL contract parity. Report before/after source,
dependency/transition count and latency/RSS where relevant; do not promise
an arbitrary total line target before auditing reachable implementations.
Split logical commits, no push until explicit authorization.

Live evidence at 30716fac: release binaries built; data-successful-steer
passed independently (five physical settled model calls, 71,831 confirmed
tokens, 16.862s, revised report only). The subsequent same-goal controlled
HTTP400 trial executed one real call and one locally rejected gateway
request; Host reported failed without a model_retry ticket. The harness
incorrectly assumed that a local gateway's knowledge of upstream-unsent
was available as trusted Runtime authority, then dereferenced null.
This is NOT permission to manufacture a ticket, infer zero provider
usage, or retry the same physical request. Retain pre-retry/ledger/cleanup
and stop the fault cohort; use separately authorized, independently
verified recovery-authority controls for future real faults. No claim
that the incomplete real cohort passed. Independent positive arms finished without replaying the failed case:
operations 5 calls / 56,120 tokens / 15.482s and software 7 calls / 72,326
tokens / 15.464s. All three successful-steer cases passed exact independent
artifact and infrastructure checks, with no obsolete artifact and unchanged
sources: 17 real settled model calls, 200,277 confirmed tokens, 47.808s
summed task time. All four isolated trial cleanups reported zero remaining
orphans. One separate actual inference plus one local HTTP400 rejection in
the stopped fault arm are not counted as passing positive cases.

### Structural convergence at local 73a8921b

- 2085e6a9: the three bounded Rhai/JSON converters now reuse one algorithm
  in the existing guard. Original model/scope/tool numeric and error
  policies are preserved. Production Rust minus 284 lines; with added
  tests, minus 206. Targeted executors/modules 216 passed, 0 failed,
  5 ignored; Runtime/Host/Executors/Modules/Server all features
  1,281 passed, 0 failed, 99 ignored; strict Clippy passed.
- 73a8921b: WorkControl, cancelled-child model recovery and tool evidence
  admission reuse common deterministic decisions inside each database's
  original transactional authority. The stricter existing network
  identity checks now also apply to SQLite, including exact cancelled
  child execution identity; legacy child tool checkpoints without a run
  ID remain supported, foreign IDs do not. Production minus 100 lines,
  new tests +213; net +113. Runtime library 211/0/31, jobs 16/0/0,
  mailbox 18/0/0; network substrate compiled but 17 native DB cases are
  ignored here (no disposable PostgreSQL/MySQL). Six-crate strict Clippy
  passed; no-default Runtime compiled with existing optional-path dead
  code warnings. The two structural commits together remove 384
  production lines and 93 total Rust lines; C12's correctness work is
  measured separately, not claimed as a repository-wide net decrease.
  Three-platform CI and real network database validation remain pending.

Final local revision 44b2463f: Runtime, Executors, Modules, Host and Eval
all-feature regression 1,159 passed, 0 failed, 93 ignored (84 suite summaries). This is a different crate set than the prior Server-inclusive run, not a direct change in coverage. Native DB/three-platform CI remain pending.
