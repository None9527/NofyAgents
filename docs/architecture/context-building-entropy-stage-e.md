# Stage E: Context Building and useful information

Status: local acceptance complete; based on C17/Stage D convergence and
corrected release gate 36585bd4. Cross-platform CI follows one combined push.

## Scope and acceptance

Context organization is an intelligence problem, not a universal token cap.
An effective view preserves current goals, constraints, independently observed
facts and their provenance, superseded facts, uncertain hypotheses, useful
failed approaches, open work and alternative paths. Lower bytes alone cannot
establish lower uncertainty or improved intelligence. Repeated stable context
may improve reliability and provider caching. Unknown observations stay
unknown; raw authoritative evidence remains independently retrievable.

* Runtime owns exact evidence, typed identity, lifecycle, admission and
  recovery. It must not select semantic relevance through regex or fixed caps.
* Context sources and the Main Agent own revisable semantic working views and
  may request original evidence, use more context, or change strategy. Native
  deterministic projection/selection does not claim semantic truth.
* Provider receipts establish actual metered tokens, not per-component token
  attribution or verified billing; provider cache is not semantic relevance.
* Quality gates precede cost comparisons: verify outputs, constraints,
  correction and historical recall independently. Then compare total physical
  calls, tool retries/repeated reads, maintenance, user interventions, latency,
  bytes, tokens, cache known/unknown. Do not optimize a mean at the expense
  of failed holdout cases. Do not lower the actual route's supported media
  fidelity or restrict access to authorized capabilities.

## E1. Measure before changing behavior

The existing private, operator-only campaign gateway now optionally measures
canonical component bytes and content identities keyed within its observation
epoch, with exact request-body length, message roles/types, tool schema sizes,
actual physical usage, provider-reported cache if present and response
milestones. The schema does not retain raw content, names, or component
digests without a campaign key. It forwards original bytes unchanged.
The existing independent ledger is still the sole dispatch authority.
The report matches physical attempt intervals against the task ledger,
preserves unknowns and rejects missing/overlapping coverage. Per-component
sizes are not tokens; content-part breakdown is nested rather than additive.
A repeat is exact multiset identity against the preceding request of the same
session; ordered prefix is measured separately. It is not a judgment of waste.
First session request does not imply a provider cold cache. First SSE data
is a transport milestone, not pure model TTFT. Source semantics and
pre-dispatch construction timing require measurement at their own boundaries;
do not infer them from provider wire roles/latency.

Initial ordinary official Main 0.3.21, real DeepSeek-V4.1-Flash-1214,
independent frozen data and CI triage artifacts (including a hard Host restart
between task submissions, no forced compaction), each 2/2 verified:

| Domain | Actual physical requests | Input tokens | Output tokens | Initial wire bytes | Initial tool schemas | Initial system message | First input tokens | Last input tokens | Total task wall ms |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| data | 9 | 174747 | 4682 | 24841 | 17454 | 5798 | 6827 | 24713 | 34466 |
| CI triage | 11 | 133446 | 5523 | 24882 | 17454 | 5798 | 6804 | 16855 | 35508 |

Tool schemas are roughly 70% of the initial wire bytes, not necessarily
70% of input tokens. In the data case the final request had 27553 canonical
tool-result bytes and 16085 assistant bytes, while the tool schemas were
18690 bytes. On the CI triage run 98816 input tokens were reported cached
and 34630 uncached (not billing). The initial data observer recorded request
shapes but not individual response cache metadata; recover only reliably
reconciled task-level cache observations from existing native usage events.
The independent data task-level native events report 112640 cached and 62107 uncached input tokens; per-physical response-cache fields are still unavailable for that first measurement. A full capability catalog and stable instructions are useful; do not hide
tools or delete contracts solely on this evidence.

A fresh no-tool arithmetic goal also sent about 6.6K provider input tokens.
The first dialogue control had strict output mismatch on three of four
cases: the model gave the correct quantities and source identities but
included units and receipt descriptions in strings. The original prompt did
not state that the oracle demanded bare digits and bare receipt IDs; this is
a fixture contract mismatch, not established semantic failure. The original
failure is retained. The fresh clarified contract passed all four cases with
one physical call each, including contradictory guess, newer verified
receipt, historical facts and same-session hard Host restart:
6634, 6693, 6873, 7025 provider-reported input tokens respectively. No tool calls were needed.

## E2. Remove proven pre-dispatch structural friction

The normal read-only ContextSource path previously computed
content_digest(state.messages) even when no prepared source plan existed or
would be created. This full-history digest was discarded. The runtime now
hashes only when establishing a durable plan's input identity or verifying
an existing completed preparation. A pending admitted effect still consumes
its original plan before revision replacement; the current owned transcript
is immutable during ordinary source contribution; original identity and
persisted scope remain unchanged. No model messages, tool availability,
media, logical rounds, or provider budgets change.
The exact removed hash operation (debug profile, five measurements):
1 MiB median 29.479 ms; 10 MiB 291.149 ms; 100 MiB 2938.813 ms.
These isolate the discarded operation only, not an end-to-end speedup.
Prepared source recovery, cancellation, original input digest,
revision invalidation, and direct source order are independently tested.

Independent direct-call debug profile of 256 closed plain-text scopes
(three repeats, no model or DB), using the existing Runtime rlib:

| Raw text MiB | Projected messages median ms | Atomic source index median ms | Historical scope index median ms |
|---:|---:|---:|---:|
| 1 | 0.145 | 51.670 | 26.525 |
| 10 | 3.984 | 505.599 | 253.183 |
| 100 | 42.565 | 5011.992 | 2548.230 |

Each index returned exactly 256 valid spans. These are separate isolated
function calls, not an end-to-end measured request total or production
release-speed claim. The remaining index materialization and repeated
canonical-size calculation are real scaling work; design the next change
around proof-preserving reuse and lazy candidate enumeration, not a hard
history cap or skipping verification. This stage does not alter the native
selector, so the compaction and recovery contract remains unchanged.

## E3. Evaluate semantic organization as a falsifiable hypothesis

Compare ordinary native view and explicit closed-boundary compaction on
the identical frozen independent tasks, using the same model, settings,
tools and verifier. The operator control asks for manual compaction only
on follow-up; it is not a proposed user-facing preset. Count actual
accepted projections separately from requested compaction, rejected or
length-discarded maintenance. A failed summary must retain original
evidence and cannot be scored as an effective reduction.
The first CI triage compaction trial preserved both artifacts but activated
zero projections: one confirmed context-length discard retained original,
then the original task completed. Physical calls 12 vs 11, input 149374 vs
133446, output 39278 vs 5523, wall 132433 vs 35508 ms. This is evidence
against treating every natural boundary or /compact command as a useful
maintenance intervention; it is not a successful compressed-view A/B.
The second data arm verified both artifacts and produced one actual
deterministic native epoch projection after the follow-up request
(estimated 36,665 -> 29,022 tokens in the planning representation, no
maintenance model call). Its existing compaction-usage counter remained
zero: the new report distinguishes projection events from paid model usage.
The ordinary run took nine physical requests and 179,429 total tokens;
the manual arm took 14 requests and 472,010 total tokens, but nine requests
and 251,280 tokens were already consumed on the first task before the
manual instruction. The first-task baseline took five requests and
84,434 tokens. These stochastic trajectories are not matched working
states; the increase must not be attributed causally to the projection.
Both independent artifact verifiers passed. Do not generalize from a
stochastic pair. See post-change validation below.

## Remaining decision points

- Attribute exact pre-dispatch preparation: projected history, stable
  instructions, authorized tool schemas, contributed sources, hooks,
  serialization, and independent transport/first-data/settlement timing.
  Do not duplicate event stores, run a new LLM per build, or attach raw
  private content to telemetry.
- The native policy currently constructs projected/history-span and epoch
  index metadata before checking its threshold. Profile the work on full
  and projected histories, then evaluate an exact lazy candidate index
  (same threshold, manual trigger, protected ranges and active proof
  validation). Do not skip safety checks merely to remove a scan.
- Counterbalance conflicting evidence position. Compare equal-evidence,
  approximately equal-size chronology versus explicit active/superseded
  relationships; score current value, retained historical value, unchanged
  supporting fact and the derived decision independently. Use the actually
  smaller projection as a separate arm; useful organization is not measured
  by length alone. Provider-specific deferred tools may reduce model-visible
  tokens without reducing the serialized schema array. Evaluate discovery
  separately, including rare authorized tool recall.
- Quantify task-specific semantic uncertainty with independently scored
  corrections, superseded claims, missing facts, source retrieval and
  goal completion in software, operations, document/data, multimodal and
  cross-route tasks. Compare against full context under equal permissions
  and models. A candidate should not replace the default without evidence
  of same or better task quality and reduced overall friction. Keep future
  context-window and model choices flexible.

The first whole-workspace invocation ran with umask 077 and exposed a
pre-existing Unix test fixture assumption, not a production privacy
failure: new credentials file was already 0600 and the test incorrectly
expected rejection. The owner-only temporary fixture now explicitly makes
its negative example 0644 before asserting rejection, then 0600 before
asserting acceptance. Existing Windows ACL checks and production permission
verification are untouched. The corrected exact test passed at umask 077
and 022. No assert is weakened; the corrected gates passed.


## E4. Post-change independent acceptance

Fresh binaries built after the local gate, same real DeepSeek route, five
isolated cohorts. Provider attempts exactly reconcile with the task ledger;
no uncovered attempts, unknown dispatches, residual orphans or zombies.
Artifact verifiers, not an exact DONE acknowledgment, determine the two
real multi-turn domain scores.

| Cohort | Verified goals | Physical calls | Input tokens | Output tokens | Sum of task wall ms |
|---|---:|---:|---:|---:|---:|
| Dialogue and correction | 4/4 | 4 | 27230 | 354 | 8262 |
| Forced historical evidence continuity | 4/4 | 9 | 59143 | 4638 | 32566 |
| CI triage artifacts | 2/2 | 9 | 107980 | 4381 | 36578 |
| Historical data artifacts | 2/2 | 11 | 211366 | 7120 | 44138 |
| Evidence organization control | 6/6 | 6 | 49954 | 1258 | 22860 |
| Total | 18/18 | 39 | 455673 | 17751 | 144404 |

No human gates. The ordinary dialogue input sequence was 6628, 6687,
6863 and 7052 tokens, all without tools; the simple request transmitted
24072 bytes, of which 17454 were tool schemas and 5798 system. The
actual ops/data work again had no forced maintenance; candidate call
counts improved 11 to 9 for ops but grew 9 to 11 for data. These single
model trajectories do not demonstrate an overall inference speedup.

The deliberately stressed evidence fixture uses a 1% compaction threshold
with a 65536 planning window, not an everyday default. All four exact
evidence goals passed, including the hard Host restart after the isolated
original file was removed. Three actual maintenance usage events were
recorded, one associated with an explicit original-retained projection
event; the other two are separately classified as other projection events
rather than inferred from token usage. No claim that all three reduced
the model-visible view. The gateway observed provider cache fields even
where native maintenance usage lacked a cache observation; these are
separate sources and the latter remains unknown.

Both positions of the conflicting receipts were tested with identical
facts and fresh sessions. All six controls passed every one of the seven
independent fact/decision assertions (42/42). Each single physical call
sent 9087 input tokens / 36425 wire bytes for chronology, 9100 / 36501 for
explicit active/superseded labels, and 6790 / 24843 for the smaller view
without audit-only distractors: 25.28% fewer input tokens and 31.80% fewer
wire bytes versus chronology. No performance advantage of equal-size
labels was established (ceiling); this small synthetic controlled sample
does not establish a universal semantic-reduction rule. Preserve the
ability to retrieve all original evidence and decide dynamically.

Local validation: original whole-workspace all-feature run 1939 passed,
1 failed (the environment-sensitive fixture above), 126 explicitly
ignored. The corrected nofy-fs library passed 53/53 plus one isolated
child test; exact release gate 1258 passed, zero failed, 53 explicitly
ignored, including all 15 real sandbox tests. Python 217 passed, 4
skipped; strict Clippy, formatting and workspace dependency firewalls
passed. Deterministic real-sandbox replay 7/7 with zero regression,
orphan count zero and recovery parity 1.0. Final binary build succeeded.
These overlapping gates are not additive. Cross-platform CI remains a
separate acceptance condition.

Result: remove the demonstrably discarded full-history digest and ship
the opt-in audit instrumentation, not a guessed semantic filter, tool
visibility reduction, fixed token ceiling or compulsory compaction.
The next work should profile and converge proof-preserving indexed history
selection and then measure capability discovery and context organization
against genuinely harder held-out tasks.
