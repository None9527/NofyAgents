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
