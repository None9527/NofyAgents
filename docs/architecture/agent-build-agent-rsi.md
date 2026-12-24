# Agent Build Agent / RSI 1.0: trusted campaign contract

This work composes existing Host, authoring, Runtime and Eval contracts; the optimizer remains a replaceable Agent or Workflow. It does not create a second execution loop, database, release catalog, or evaluator.

## Persistent candidate authoring

Opt in through `tool.kernel_sdk` configuration. The default Omni preset keeps its original operations and no build targets. A trusted deployment can set `sdk_operations`, `sdk_build_targets`, and add the matching `nofy_*` names to the root `allowed_tools` floor. The same operation schemas remain available in CLI/MCP. A build target is scoped to a project ID and system, exact mutable factory names, pinned ModuleDefinition SHA-256 content digests, and original required policy/governance references. The model cannot supply arbitrary release documents to these in-process tools. Required floors are compared as the exact effective canonical set (including inherited Host requirements), not raw declaration ordering. In-process check/publish default to compact module-reference/digest projections; include_bundle=true requests the full locked object. External HTTP retains the full-bundle default. Model, resource, policy, governance, checkpointer and SDK definitions must be pinned; the declared workflow container may be mutable but its nested modules are inspected. Loader normalization that changes pins fails closed.

1. Create/patch the authorized project through the existing ProjectStore. Resolve one snapshot through the Host.
2. `release.check` checks raw declaration and the resolved composition before returning its exact artifact digest.
3. `release.deploy(mode=publish, source.project_id=..., expected_release=...)` recompiles that snapshot, requires its checked digest, and publishes the immutable bundle through ControlPlane. A changed candidate returns a digest conflict without publishing. Direct activation and rollback are not available in this scope. Existing external HTTP release deployments also accept the optional expected_release precondition. It is distinct from expected_revision (active generation).
4. A candidate can be evaluated and activated only through an independent authorized gate.

## Trusted evolution campaign

`nofyd --evolution-profile-file FILE` or `ServerBuilder::with_evolution_profiles` loads a JSON array of operator-owned `EvolutionProfile` values. Keep this file outside editable agent workspaces. Profiles are not sourced from candidate modules. A build target refers to a profile ID only. The profile fixes system, program, 1 32 experiment rounds, cases, A/B thresholds, change policy, distinct guard cases and guard thresholds, and an explicit allow_promotion flag. Cases default to FailOnPause; a trusted operator may select AutoApproveEffects only when every training and guard case has an isolated workspace fixture. This uses the existing Eval-scoped approval machinery, not an approval grant from the optimizer. Eval runs use a fresh paired baseline, not an unverified baseline cache.

An illustrative profile (the actual fixtures and resource pins depend on the user's task):

```json
[{"id":"classifier-v1","system":"classifier","program":"main","round_limit":4,
  "cases":[{"id":"train-example","input":"Classify example","assertions":{"expected_status":"completed","output_equals":"accepted"}}],
  "thresholds":{"min_pass_rate":1.0,"forbid_any_regression":true},
  "change_policy":{"forbid_new_resources":true},
  "guard_cases":[{"id":"withheld-example","input":"Classify unseen example","assertions":{"expected_status":"completed","output_equals":"accepted"}}],
  "guard_thresholds":{"min_pass_rate":1.0},"allow_promotion":true}]
```

The model calls existing operations:

- `eval.run`: the optimizer supplies system, program, candidate_release, decimal round number as eval_id, and cases: []. The scoped SDK constructs the real immutable EvalRunRequest from the trusted profile. Untrusted case/threshold/policy overrides are rejected; the public HTTP Eval path still requires its normal full suite. Profile digest + bounded round maps to one durable eval ID; the existing request-digest transaction rejects a changed candidate for that round. Baseline generation is fixed in the persisted trusted request. The result returns the durable eval_id and decimal baseline_generation.
- `eval.inspect`: query that campaign's receipt; no unrelated records or raw guard cases are exposed.
- `gate.promote`: requires passed eval_id, same candidate and exact expected_revision from baseline_generation. The engine uses the fixed independent guard suite. Stale active generation is rejected. The gate ID is derived from the same campaign/round. On reconnect, an already submitted gate returns its stored receipt even if later generations changed.
- `gate.status`, `gate.abort`: scoped to campaign receipts. The optimizer sees status and publication/rollback receipts, not withheld-case details.
- `release.inspect(view=deployment)`: scoped to a Gate-accepted release. Export the immutable release, not whatever happens to be in the project's editable source. A separate Host imports the exact deployment with expected_release in publish mode, then activates through its own authorized control plane; all dependency locators and credential references must resolve there. The artifact is not necessarily an offline image or embedded dependency closure.

A campaign's content identity and fixed number of rounds survive restart using the existing EvalPersistence records. Changing the trusted profile is a new explicit campaign. The profile is not a general optimization strategy: ranking and candidate creation remain Agent/module logic. The gate can roll back a candidate whose withheld guard fails; rollback changes versions, not external effects already observed.

## Evidence and boundaries

The scripted Host integration exercises an actual optimizer run creating candidates, failed evaluation, successful candidate, guard-triggered rollback, duplicate round rejection, idempotent replay, exact version export, and independent target Host execution. It deliberately edits the project after acceptance and proves the earlier release is what is exported. The same suite is exercised with runtime and Eval each on SQLite, PostgreSQL, and MySQL, and replay after both authorities reopen. The scripted model demonstrates lifecycle behavior, not quality improvement of a real LLM.

This first trusted campaign targets other Agent declarations. Since current Eval jobs share the source Host, they reject target bundles carrying live SDK authoring/evaluation/promotion operations. Self-evaluation of an authoring-enabled optimizer must use a separately isolated Host with scoped experimental authoring and no production control authority; do not weaken this guard or infer isolation from names. Locked process resources require real source/dependency acquisition on a clean Host; current simple deployment fixture uses no locked process payload. Additional code-repair evidence, broader task comparisons and independent self-evolution remain acceptance work. No model weights or Runtime loop are modified.

## Real model acceptance (first independent noncoding task)

The reproducible operator-side harness is `scripts/run-rsi-live.py`. A real DeepSeek-V4.1-Flash-1214 optimizer authored the candidate prompt via SDK project operations (the driver authored only the generic seed and trusted test profile). The payment routing task improved from 1/4 to 4/4 on paired evaluation, with no regressions; both withheld guard cases passed. Measured target-run tokens fell from 9,426 to 2,912. The accepted immutable release was imported into a fresh separately started Host and executed on a new input with the expected label. These are small controlled task results, not a general model-quality or cost claim.

The scoped SDK exposes the granted input projection consistently through the tool catalog, schema discovery, and validation. In particular, arbitrary protocol and idempotency overrides, inline Eval suites, direct activation, and arbitrary export views are not available to the optimizer. The HTTP/CLI contracts retain their full operator-facing schemas. Candidate authoring and promotion authorization remain independent.

The first real coding comparison also completed the verifier for both arms (1/1 each). Its proposed promotion was denied because the model supplied an ungranted request override, motivating the scoped schema change. Subsequent live attempts observed a partial model transport failure and then a paired budget failure before either code arm executed a tool. No coding improvement, guard acceptance, or machine-local workspace rebinding is claimed from these attempts. The scripted suite and independent SQLite/PostgreSQL/MySQL lifecycle checks passed with the corrected scoped schemas. A live trial reports model transport/budget failures separately from elapsed wall-clock timeouts and verifier rejection.

## Independent optimizer evaluation and retry accounting

The independent case Host slice now provides a separately initialized child authority for an authoring-enabled optimizer. A trusted case assertion checks a real accepted child gate, a passed evaluation, an apply receipt, and the active child release, independent of the model's text. Parent and child may use the same project/system names without sharing project, catalog, credential, runtime or evaluation stores. See [independent case Hosts](eval-independent-case-host.md) for the actual scope and retained evidence contract. The first slice is not a substitute for durable workspace and process isolation or for genuine real-model self-improvement.

The subsequent real coding trial had zero confirmed tokens and no tool calls when both A/B arms reached budget exhaustion. In the Runtime, a failed dispatched model attempt settles conservatively at the request's reserved upper token bound if provider usage is unknown; only a proven undispatched attempt releases that cost. Retrying can therefore hit the hard budget before the next provider request. This is consistent with the recorded trial, not proof that a specific provider billed that amount. Do not weaken this accounting or merely raise the kernel default to make the experiment pass. Use measured effective request limits, bounded retries and explicit matched experiment budgets, keep confirmed usage separate from reserved/uncertain cost, and require a mixed independently verified repair suite for a claim of actual capability or cost improvement.


## Real mixed code A/B and strict improvement

The independent leaf execution path now supports actual code repairs with bounded single-process tools and an independently retained sandbox verifier; see [independent case Hosts](eval-independent-case-host.md). The live harness constructs a real leaf source project from the Omni workspace module package and prunes ungranted authoring/dynamic-assembly modules rather than relying on model-visible tool filtering. The optimizer may patch its prompt under the scoped SDK; it cannot edit fixtures or grant new effects.

An optional promotion threshold, `min_token_savings_if_equal_pass`, requires a paired pass gain without regressions **or** equal pass rate with a specified fractional saving in fully evidenced confirmed model-token usage. Missing baseline/case receipts, zero/missing usage evidence, or reserved-only fallback usage cannot support a claimed cost gain. Other pass-rate and redline gates still apply.

A real mixed Flash campaign used ranking tie-breaks and stable normalized deduplication (different tasks), plus a withheld interval-union task. Round 1: baseline 2/2, candidate 2/2, candidate token ratio 1.4951, rejected. Round 2: baseline 2/2, candidate 2/2, token ratio 0.9712 and wall-time ratio 0.5216, rejected because the predefined 5% token-saving threshold was not met. The optimizer reached its budget boundary before promoting anything (165,188 input and 3,944 output confirmed builder tokens); no accepted release or held-out pass is claimed. This is useful evidence of a working, rejecting RSI gate rather than a successful improvement. The subsequent harness bounds builder endpoint reservation to its actual context limit, harvests paired diagnoses even when optimization halts, and supports standalone verification of an unmodified exported seed on a new authority. Future optimization should expand beyond prompt-only changes through versioned, evaluated module composition, rather than loosen an improvement threshold after seeing the data.

Standalone deployment of the unmodified exported seed passed a separate real-model percentage-clamping task after the source workspace was retired (8,386 confirmed tokens, four model calls, four successful tools, independent verifier passed). This proves the clean deployment mechanism; it does not turn the two rejected optimization rounds into an accepted RSI improvement.


## Scoped structural formation

The next authoring profile adds an optional operator-owned `structure` grant to a build target and an independent case blueprint. This is not a new orchestration engine. It uses the existing project SDK, Workflow compiler, Runtime execution, Eval and gate/activation paths.

- `entry_program` and `programs` identify the permitted public entry and exact names/kinds; embedded Agents may have task-specific names. Autonomous event programs are excluded from the current grant.
- Required pinned ModuleDefinition digests and required policy/governance floors cannot change. `available_module_digests` is an optional registered pool, not a requirement to carry unused capabilities. The only newly authorable factory in this profile is `prompt.static`; new executable code or effects require another operator grant.
- Aggregate node, embedded Agent, workflow and tool-runtime counts plus parallelism, loop bounds and human-node permission are enforced on source and compiled candidate, including nested workflow resources. Ordinary execution budgets still govern repeated execution. The independent Host repeats shape/module admission; leaf candidates cannot load the kernel authoring SDK.
- The optimizer uses public `project.patch` operations (upsert_module, upsert_program, remove_module), checks the candidate, publishes an immutable release, evaluates it against an operator-owned suite, and requests gate promotion. No direct activation or hidden authority.
- Eval can require `min_distinct_model_runs`, counted from committed ModelCompleted events for distinct runtime run IDs. Repeated calls by one run do not satisfy a two-run requirement. Output correctness and execution-contract evidence are separate. Old reports do not imply this evidence.

The deterministic integration test constructs a two-specialist Workflow from a registered pool, refuses the wrong program kind, oversized graph and unauthorized module, then passes training, a withheld guard and replay in a clean independent Host. This demonstrates structural authoring and execution of the kernel contract, not real-model intelligence. `scripts/run-structure-live.py` supplies a bounded real-model formation campaign; a passing initial formation still does not establish improvement over a matched baseline. Cost, quality, held-out generalization, execution evidence and independent deployment are separate acceptance gates.


### Real formation evidence

Flash authored the normalization/routing prompts and the two distinct embedded Agent definitions through project.patch, not through a driver-generated candidate. Two campaigns were rejected before specialist inference: the operator's pinned floor initially omitted the frozen `workflow_execute` dispatch and, after that was corrected, the internal `workflow_agent` dispatch. An offline replay of the actual authored graph confirmed the exact child policy rejection and subsequently completed with two mock provider requests after granting **only** those two graph dispatch names. This did not weaken any Eval threshold or enable arbitrary external tools.

The third campaign produced accepted locked release `928f2676ad790615536c01e72e17415685aedd3a6f11c85461c5d03d97eadd99`. Training 2/2 passed (1,129 confirmed tokens, four model completions across distinct child runs, zero tool errors); independent guard 2/2 passed (1,149 confirmed tokens, four steps, zero tool errors), with generation 1 applied by the gate. The successful builder recorded 89,518 confirmed tokens. Earlier rejected builders recorded 133,739 and 86,009 confirmed tokens; these are not target execution costs or complete billing evidence.

A report-reader defect initially blocked export after the accepted gate: the guard case endpoint identifies its archive as `guard-{gate_id}`, not the training Eval ID. The runner now verifies this identity, captures the artifact before additional report reads, and retires the authoring Host before CLI replay. To recover the accepted candidate without another builder call, its original model-authored patch was replayed against the same registered capabilities in a fresh source authority. The reconstructed content digest exactly matched the accepted release, and the exported locked artifact contained two different Agent references. After retiring this source authority, a separate clean Host imported the exact digest and passed a new unseen international high-value payment case (586 confirmed tokens, two distinct model-completed runs, three tools, zero errors). The standalone case retained committed root evidence. This is a real formation, deployment and generalization demonstration, not evidence of a cost or skill improvement over a matched baseline.


## Explicit campaign intent and one-shot final selection

An optional trusted `EvolutionProfile.campaign` distinguishes two contracts:
`{"mode":"formation"}` requires an absent baseline and cannot claim relative
improvement; `{"mode":"optimization","baseline_release":"<digest>","baseline_generation":"<exact decimal>"}`
requires the exact active baseline and generation, independent case evaluation,
no business regression, and a positive strict paired pass-gain or fully
evidenced equal-pass token-saving threshold. An unchanged locked release is not
a valid optimization candidate. Unspecified campaign intent preserves existing
rolling per-round promotion behavior and profile identity.

For explicit campaigns, bounded trial IDs each bind an immutable candidate
and the same frozen baseline. Trial feedback remains visible to the optimizer;
the final guard does not. Each trial uses fresh baseline/candidate execution
under the identical suite and policy. Every trial maps to the same final gate
ID (the reserved slot 0), rather than one guard per round. The existing durable
Eval gate primary key and request-digest CAS atomically bind the selected trial;
only identical request replay is allowed. Terminal scoring rejects incomplete or
mismatched expected case receipt sets; missing baseline evidence cannot count as
business failure or yield a relative gain. A non-cached paired promotion also
rechecks both retained arms against the original thresholds before applying.
The selected Eval record is resolved
from the committed gate, including on restart and export, not from round 1 or
current project content. A rolled-back or aborted final selection is still
consumed. An admission preflight stops new trials after final selection; this
check is not a cross-store transaction barrier for an already concurrent
trial. Regardless of such races, only one candidate can receive this profile's
final guard. First activation retains its existing guard-before-apply behavior.
An already active comparator defaults to provisional activation / rollback for
backward compatibility, but the operator can request an independent
pre-activation guard using guard_before_activation: true. This is a Gate
request field and an operator-owned EvolutionProfile field, not a scoped
optimizer override. No new evaluator or scheduler is required.

The deterministic tests register a three-node comparator and a two-node
candidate bound, while the independent evaluator admits both. Two passed trials
choose different immutable model definitions and each beats the exact baseline;
the optimizer selects the second trial. The accepted and rolled-back variants
both prohibit an alternative final trial, new trial admission, holdout case
dump and unauthorized export. After a Host restart the same gate receipt and
guard case evidence replay without another execution and active generation is
unchanged.

### Real structural optimization evidence

A real Flash campaign established a three-model-node payment-routing comparator
(`7abf099cc66a579b6078b64ab93baa1298004a662c92c2a57630f080f00f30c3`,
generation 1). The normalizer, router and model-based label checker shared the
same operator-pinned model connection, limits and budget. The optimizer authored
a two-specialist workflow under the existing public project SDK. It selected the
first passing trial, `66224fb1ed71330e072a1a5e5b854fe6ca95212bbf0e9340ef517cb44d15cfa9`.

| Matched four-case training suite | Baseline | Candidate |
| --- | ---: | ---: |
| Passed | 3/4 | 4/4 |
| Model steps | 12 | 8 |
| Tool calls | 16 | 12 |
| Sum of measured case wall times (ms) | 18,438 | 3,864 |
| Confirmed model tokens | 1,508 | 2,000 |
| Tool errors | 0 | 0 |

The improvement criterion was satisfied by passage of an additional case with
no regression, **not** token savings: confirmed tokens rose 32.6%. The smaller
graph used one-third fewer model calls and the observed summed case wall time
fell 79%; the latter is a single matched campaign, not a general latency
benchmark. Baseline ran first, then candidate; order and provider timing are
not randomized. Candidate training case event-wall times were 962, 959,
1,016 and 927 ms; candidate guard times were 6,298, 1,086, 1,178 and 1,031 ms.
The guard outlier illustrates timing variability. Baseline per-case timing
attribution was not retained after retiring the source authority. These
measurements exclude external case-verifier work and are not end-to-end
request-to-verified-result latencies. The difference cannot be ascribed solely
to removing one node. The one-shot guard accepted 4/4 previously withheld cases, each
with two distinct model-run receipts (2,055 confirmed target tokens), and
applied generation 2. The locked candidate was exported before the authoring
authority was retired; a clean independent Host passed another unseen input
(510 confirmed tokens, two model runs, three tools, 1.022 s, zero tool errors).
The builder itself recorded 81,286 confirmed tokens. Costs and results are
separate from human engineering effort and provider billing. This is a narrow
real structural improvement with independent deployment evidence, not a
general-purpose autonomous optimization benchmark.

## Tool-backed coding formation and durable approval continuation

A coding formation profile now combines the pinned Omni workspace file tools,
a role-specific read-only Planner and a Coder with narrowly scoped mutation
capability. The model authors both Agent definitions and the workflow. The
pinned native prompt.document adapter binds original task and inspection plan
to a string for the Coder; the Agent node contract is unchanged. This is two
distinct model-bearing Agents plus one deterministic handoff node, not three
model calls by design or an implicit JSON-to-string conversion.

Eval must distinguish an unresolved external effect from the resumable
workflow call slots that contain an approved leaf tool. The initial fixture
failed because the paused root and wrapper were classified as uncertain
external effects. The recovery recognizer now permits only the exact direct
frozen workflow, durable child linkage, waiting workflow-control node and
matching pending leaf ApprovalRequest. It compares the full tool call, including
arguments, before once-scoped approval. It rejects malformed or truncated
reconciliation pages, open reconciliation hooks, model or human retry
conditions, unrelated children and unknown external effects. This narrow
direct-root recovery path is not an automatic approval policy for arbitrary
nested or parallel workflows. Explicit fail-on-pause remains available and
does not execute the paused effect.

The deterministic integration test uses actual file process tools and an
independent Python unittest verifier with read-only test inputs. A Planner
attempt to edit an unregistered tool is rejected without effects; widening
its pinned module is rejected by case admission. A fail-on-pause case leaves
the source unchanged. The successful run verifies distinct Agent receipts,
replay without repeated effects, isolation from the original workspace and
import into a clean independent Host. Unsupported platform isolation remains
an explicit rejection. The Windows optimization fixture separately extends
its outer polling limit from 20 to 120 seconds with better diagnostics: the
older CI job still reported Running at that fixture deadline. This changes
neither actual evaluation limits nor acceptance thresholds and requires new
Windows CI verification.

### Real coding formation

DeepSeek Flash authored the locked release
`181f8df4152d1b135913ea0c64eb2fe0ac5b840a6f916a91d867d26d347d0555`
through the public project SDK. The verified graph contains inspect, bind and
repair nodes; the pinned read-only and edit tool sets remain distinct.
The candidate passed two training tasks, two withheld guard tasks and one
unseen standalone task in a fresh Host after retirement of authoring authority.

| Case | Result | Confirmed target tokens | Model steps | Tool calls | Event wall time (ms) |
| --- | --- | ---: | ---: | ---: | ---: |
| Duration formatting (train) | pass | 22,849 | 8 | 13 | 16,061 |
| Stable inventory merge (train) | pass | 23,929 | 8 | 12 | 26,539 |
| Pagination (guard) | pass | 21,520 | 8 | 12 | 15,212 |
| Rolling windows (guard) | pass | 22,109 | 8 | 13 | 20,086 |
| First overdraft (standalone) | pass | 19,655 | 8 | 12 | 13,168 |

All five cases had two distinct model-run identities, real successful read/edit
receipts, no tool errors and independent verifier success. Each case records
source and isolated effective release, workspace identity, and verifier evidence.
The one-shot guard accepted generation 1 before activation. Confirmed target
tokens total 110,062, separate from 227,229 confirmed builder tokens (21 SDK tool
calls including repeated schema discovery). Event wall time excludes external
verification and is not end-to-end latency or provider billing. This is
formation and independent deployment evidence, not a matched coding A/B
improvement or a general-purpose benchmark.

## Paired tool-backed coding evaluation and candidate-only qualification

A formation case may require two distinct model-bearing runs because it is
demonstrating successful construction. Such a requirement is invalid as a
shared comparison criterion against a competent single-Agent control. The
coding optimization suite therefore uses fresh tasks and identical immutable
workspace bytes, verifier, approval policy, model connection, global tool
rights and aggregate budget for both arms. A one-node Workflow wraps the
single Coder; it can inspect, reason and edit without a separate Planner.
Prompts and topology both change in the alternative, so this measures the
whole declared package rather than the isolated causal value of adding a
Planner. No task is graded on the number of model-bearing runs.

A trusted optional Eval threshold, candidate_workflow_handoff, can qualify
the declared direct upstream Agent -> Prompt adapter -> downstream Agent
pattern without changing case.passed or the shared A/B pass numerator.
Independent case execution collects no more than seven transient workflow
node facts (a seventh means the exact single-attempt chain was not observed).
Qualification binds the frozen program's explicit input/adapter/output edges
to the committed start/end receipts, checks exact task and prior Agent output
in the adapter input and identical adapter output in downstream input, then
requires complete control markers, matching tool-program wrappers, distinct
durable leaf Agent runs and their own ModelCompleted receipts. The compact
archived proof stores only identifiers, cursor positions, role capability
IDs and the root evidence digest, never the task, plan or raw rendered text.
Role tool-pack and shared binding sets, common model, adapter module,
required upstream policies and field names are checked against the immutable
operator-supplied threshold. The independent case provider still enforces
the content pins and workspace isolation. The threshold is optional; it is
not a new fixed runtime loop or a universal constraint on workflows. It
recognizes this direct single-attempt chain, not arbitrary nested graphs.

A candidate with missing linkage or a mismatched adapter can still have a
correct repair according to the shared task verifier; it is not eligible for
promotion under this contract. The same candidate qualification is applied
to the final Guard. Existing rollback/recovery and one-shot selection remain
unchanged. The deterministic real-tool regression executes a single-Agent
and a two-Agent repair using the same workspace/verifier and observes both
passing (1 vs 2 distinct model runs); removes or changes candidate proof
and observes a rejected gate without altering either pass count; and checks
that an incorrect repair with two linked model runs still fails the verifier.

For operator inspection, GET /api/v1/evals/{eval_id}?include_cases=true
continues returning candidate cases by default; case_arm=baseline or
case_arm=candidate explicitly selects an archive. The compact scoped
optimizer SDK refuses case-arm selection even without include_cases; the
Guard endpoint rejects case_arm entirely. The public DTO and generic
CLI/MCP operation contract expose the same optional selector. A cached
baseline has no fresh per-evaluation archive; response evidence_source
cache_not_archived and baseline_cache_hit=true distinguish it from a
fresh empty or partial result. Operator comparison refuses missing,
nonterminal or cached comparator evidence. Native SQLite/PostgreSQL/MySQL
tests preserve the selected fresh baseline archive across Host restart.

Cross-platform test maintenance: the previous storage CI failed the new
unsupported-platform case before reaching the intended isolation check,
because the request lacked its mandatory protected-parent-root binding. The
test now supplies that binding and still requires IsolationUnavailable.
The Windows scripted structural optimization fixture also encountered a
legitimate nonterminal response from the bounded SDK inspect. It now
continues polling with distinct call IDs (bounded attempts) and checks the
terminal result before advancing. These are test setup and asynchronous
client corrections, not extended runtime budgets or weakened isolation.

### First real paired coding campaign: correct rejection

DeepSeek Flash authored the candidate graph and its two prompts via the
public project SDK; the baseline was a competent single-Agent workflow with
the same model, tools, independent case fixtures and aggregate budget.
The exact baseline was
f31fdb4d282e2c68086ac28e07a849fb870e65bdd3ca75a2de4652bde59e9695,
generation 1. The candidate was
21f90aabf5cbd3ef3a9bc45a6a2e50d6f8738e12e03d4ccc4bf1e333052f0a78.

| Fresh matched coding suite | Single Agent | Planner/adapter/Coder |
| --- | ---: | ---: |
| Passed independent verifier | 3/3 | 3/3 |
| Confirmed target tokens | 38,537 | 65,869 |
| Model steps | 14 | 24 |
| Tool calls | 20 | 37 |
| Sum of case event wall times (ms) | 43,055 | 51,785 |
| Tool errors | 0 | 0 |

| Case | Single Agent tokens / event ms | Linked candidate tokens / event ms |
| --- | ---: | ---: |
| Dependency ordering | 8,744 / 7,038 | 21,967 / 16,918 |
| Atomic reservation | 14,684 / 16,336 | 18,967 / 13,911 |
| Meeting rooms | 15,109 / 19,681 | 24,935 / 20,956 |

Both fresh arms retained complete case and independent verifier evidence;
all six external verifier exits were 0, and all candidate cases contain
the exact two linked leaf model identities, immutable adapter and committed
handoff proof. All baseline cases have one model-bearing run and remain
correct shared-task passes. Target tokens rose 70.9%, model steps rose
71.4% and the measured summed event wall time rose 20.3%. This one bounded
campaign is not a latency benchmark; the reservation case was faster for
the candidate and provider timing varies. No quality gain or required 5%
token saving at equal pass rate occurred.

The gate-qualified evaluation rejected the alternative on the improvement
threshold, not on topology or business correctness. The original baseline
remained active, the builder completed without trying promotion, the
withheld Guard was untouched and no independent candidate deployment was
claimed. Builder confirmed usage was 160,927 tokens over 13 model usage
receipts; this is separate from both arm execution costs. This negative
result is useful: the platform can build and execute an alternative and
retain it as experimental evidence without forcing an inferior version
into service. Future coding research should test when specialization is
useful (e.g. substantially larger cross-file or parallel independent tasks)
and allow single-Agent or adaptive plans as well as fixed multi-Agent
workflows. It must not assume that more Agent instances improve a task.

## Adaptive direct workflows with measured concurrency and a single effect lane

The earlier matched coding experiment rejected the forced split. For this
phase the optimizer is free to author a single-Agent workflow, a staged
workflow, or an independent readonly fan-in with a single integrator, rather
than being rewarded for a particular topology. The shared task verifier and
the required no-regression/pass-gain or evidence-backed token-saving rules
remain unchanged. Time and concurrency are observed, not a one-run
promotion criterion.

The operator can optionally declare a single_effect_lane in a bounded
structure grant: explicit disjoint sets of registered readonly and effect
tool-pack IDs, with at most one direct executable Agent node referencing
any effect pack. Candidate authoring and the independent case provider
validate the same source/effective document. This deliberately restricted
direct-workflow contract rejects undeclared tool packs, dynamic tool
sources, recipes, middleware, hooks, nested workflow resources, direct
tool-runtime/Human/Loop dispatch, multiple effect-bearing nodes (including
repeated Agent references), and whole-node retries of the effect lane.
The content-pinning and confined tool policy still enforce the actual
capability boundary. The operator, not a heuristic or the model, supplies
the pack classification; the restriction is opt-in and is not a general
replacement for resource conflict arbitration. No parallel write authority
is inferred from names or from separate Agent definitions.

The deterministic cross-file fixture reuses the actual confined workspace
process tools. Two distinct readonly analyses have a bounded rendezvous,
so a serial scheduler cannot pass. Both inspect their separate source,
then the pinned deterministic Prompt adapter binds the original task
and both outputs to a single effect-bearing integrator. The same test
fixture is executed by a competent one-node control and by the fan-in;
both patch two real files and pass the readonly integration unittest.
Durable child and event identities prove overlapping analysis model
intervals and that the integrator starts after both have completed.
A modified candidate that attaches the pinned write pack to a second
Agent is rejected before any model call. Actual case replay preserves
both verifier and root evidence without repeating effects. Unsupported
platforms assert explicit isolation unavailability with the mandatory
workspace/protected-root binding.

A generic compact model_overlap_evidence projection is derived from
committed ModelStarted and ModelCompleted cursor pairs in the isolated
root history, regardless of workflow topology. It records the maximum
simultaneous completed spans and the distinct run/cursor witnesses
sharing a cut, bound to the same root evidence digest. Duplicate,
unsettled, orphan, or oversized traces produce no claim. It does not
infer overlap from Agent count, nor claim a wall-time speedup from event
ordering. Operators can inspect it alongside the fresh baseline and
candidate archives; no extra raw prompt/response data is copied.

### Real adaptive cross-file campaign: a single-Agent choice and verified rejection

The first bounded authoring attempt spent 79,790 confirmed model tokens
without reaching candidate publication or any target evaluation. It
repeated schema discovery, attempted a forbidden baseline deployment
export, and the provider returned completion_length (authoring output
was inadmissibly truncated). This is an authoring failure, not evidence
that the target task or topology failed. The corrective authoring attempt
supplied exact valid SDK patch examples for a single-node and fan-in graph,
kept the optimizer's choice of topology/prompts, and expanded only the
builder completion bound from 4,096 to 8,192 tokens within its existing
total budget. The matched target settings, fixtures and thresholds were
unchanged. The dry-run succeeded before the one actual paired comparison.

Flash chose an improved single-Coder Workflow (one Agent, one graph node,
parallelism 1, graph-only host). The exact baseline was
3faec77896e95826821d0c83fb7921b4557a43b2dd5bfe68cb0437ec4fec6343,
and the model-authored candidate was
741d9b80b2f2c5447d1feaa6565f4925eeaa2372c50832b0e088d0a298fdd3f1.
The original baseline passed all three independent cross-file task
verifiers; the candidate passed identity repair only (1/3). Invoice and
event-report repair both had failed runtime status and real external
verifier exit 1. Baseline verified completed model overlap peak was 1
on every case, and the successfully completed candidate case had peak 1.
No parallel execution is claimed for the live experiment.

Baseline confirmed target usage was 41,498 tokens across 14 model steps
and 28 tools. The candidate had 26,926 *confirmed* tokens, but the failed
cases explicitly have incomplete usage evidence, so a cost reduction is
not supported. The invoice case's retained child termination recorded
protocol/completion_length: the provider truncated tool call arguments
at the token limit. The truncated call did not execute. The other failed
case retained a run_failed classification and failing verifier, but the
compact archive did not preserve its exact nested provider termination
code. Avoid attributing both failures to the same cause without evidence.
Business/verifier evidence is complete for all six case authorities;
the runner now distinguishes verified business regression from incomplete
confirmed usage rather than treating absence of billing evidence as
absence of a task result.

The one measured A/B evaluation rejected the candidate on two regressions
and the absolute pass floor, with no gate request. The original baseline
remained active, both withheld Guard cases stayed unexecuted, and no
standalone deployment was attempted. Successful authoring consumed
126,297 confirmed builder tokens (12 usage receipts, nine SDK tool
starts), reported separately from target usage and the previous failed
authoring attempt. The current deterministic parallel proof is a capability
demonstration; the live candidate that chose a single Agent does not
establish when parallelism improves task performance.

The direct single-effect-lane validation also rejects extra host tool
packs, dynamic host tool sources or hooks, so the workflow host cannot be
used as an uncounted effect lane. The live author's inspected graph already
used a bare graph-only host; subsequent negative tests exercise rejection
of a host with a pinned write pack. Future experiments should match tasks
on size while varying actual dependence (independent modules versus a
shared cross-file invariant). Another concrete kernel follow-up is
to preserve exact structured leaf-model failure codes in retained case
archives and consider bounded recovery of an incomplete provider response
before any tool effect can be dispatched. A completion length error is
not a safe completed tool call; recovery must not bypass effect approval,
receipt fencing or token accounting.

## Model completion limit: explicit pre-effect recovery

The adaptive coding case exposed a concrete protocol failure:
Chat Completions ended at its token limit with incomplete JSON tool
arguments. A valid-looking prefix is not an invocation. The existing
lexical repair deliberately does not invent closing braces, quotes or
arguments. The new optional model setting is:

    {"completion_length_retries": 1}

Zero (default) retains the fail-closed behavior; one or two explicitly
allow a fresh, independently metered model exchange after a settled
length-limited response, before any local call from that response is
admitted. This option does not increase max_output_tokens. The new
request includes a short corrective instruction to produce one smaller
complete local call, without retaining the discarded assistant
invocations, fabricated tool results or incomplete JSON in durable
history. If a truncated batch contains an otherwise complete sibling,
the entire batch is discarded before retry; only the later complete
response can reach tool validation, governance and approval. Provider
hosted tools are not eligible because their side effects cannot be
assumed to be absent, and the option cannot be combined with the
explicitly permissive complete_partial length policy.

Chat Completions, Responses and Messages share the same bounded protocol
policy. Their wire reducers distinguish length-limited empty argument
fragments from a genuinely complete empty object: in particular an
empty Messages tool-use stream placeholder at the cap cannot be
silently coerced into an admissible call. Normal lexical normalization
for a nontruncated empty argument remains compatible. Missing,
invalid, or all-zero provider usage rejects the response without a
new retry. These rules are not a retry for network timeout, auth,
uncertain provider transport or an already-dispatched external effect.

The declared physical request admission includes the opt-in length
retries in addition to the existing structured-finalization repairs
and protocol fallbacks. Each retry uses the same model and response
cap, within the admitted total requests and governor reservation.
Confirmed provider usage of prior complete exchanges is accumulated
into the final successful response, including the discarded length
attempt, while only the final completed response's calls/messages are
exposed. A terminal length failure with positive confirmed usage now
also carries a compact numeric driver-owned receipt (input/output
tokens and physical request count), rather than losing those reported
counts. Raw protocol failure details cannot populate this reserved
receipt key. The existing failed-run budget settlement remains
conservative; an operator must not equate reservations with billed
tokens, and failure usage is not fabricated into a successful
ModelUsage receipt or an Eval cost saving.

Independent Eval case archives now include model_failure_evidence:
a bounded redacted projection of committed root/leaf model
termination events, associated with the exact root evidence digest.
It retains run ID/cursor, allowlisted category/code, retryability,
HTTP status when valid, and the separately labeled numeric
confirmed-response usage if present. Unknown provider codes are
classified as other; raw messages, arguments and details are not
retained in this projection. Missing historical projection and an
observed empty receipt set remain distinguishable. A compact
training diagnosis can give a fixed completion_length recovery hint
without injecting provider text or exposing withheld guard data.

Deterministic acceptance exercises actual protocol programs, local
synthetic JSON/SSE providers and the ordinary Agent/approval/governor
path. Across the three wire protocols a partial call is never exposed
as completed, a later valid call is admitted only after a fresh
exchange and both positive usage counts are returned. Tests also
cover default rejection, bounded exhaustion, missing usage,
conflicting hosted/partial policies, complete sibling discard,
cancellation while retry is in flight, insufficient pre-dispatch
budget (zero transport requests), and a reconstructed Agent resuming
from its checkpoint after approval (one effect, no repeat model call).
The retained independent real-tool coding fixture injects a scoped
nested model failure and verifies that the original leaf code and
numeric receipt survive archive and replay without provider text.
These are deterministic transport/execution tests, not a new paid
comparison on the previously withheld task suite. The model module
source digests and pinned Omni imports are updated together.

For streaming consumers the transport emits an explicit
completion_length_retry status after the completed rejected response
and before issuing the new request, with the discarded physical
request index and confirmed numeric usage. Earlier streaming deltas
are observational and may be displayed, but must be treated as
discarded; they never become a committed ToolCall. Tests assert the
status exactly once and preserve the default acceptance of an
explicitly complete empty JSON object at the cap.


### Independent guard before production activation

Opting in to guard_before_activation requires a nonempty guard suite and
a registered independent case Host, including for inline and linked Eval
requests. The guard executes the pinned candidate in that isolated authority
while the existing production release remains active. Guard failure or an
abort before apply does not create a promotion or rollback receipt and does
not increment the production generation. The guard case records are bound
to the exact candidate, independent authority, program, case digest,
workspace and timeout; the gate checks the stored identity and exact case
set and recalculates the configured threshold verdict and aggregate evidence
before CAS. A concurrent external activation supersedes the gate without
activating the candidate. A successful guard gets one apply; the durable
apply receipt transitions the gate to Accepted without rerunning the guard.
If apply has already committed when an abort arrives, recovery records the
actual receipt and rolls back against its promoted generation; this is not
an imaginary atomic transaction across the two stores.

The structural optimization integration probes block the independent guard
at actual model execution and inspect the production activation before
releasing it. Successful and failing guards, duplicate final selection,
post-terminal Host replacement, abort and competing activation are checked.
The original provisional/rollback tests stay in place; actual PostgreSQL and
MySQL integration tests exercise the new pre-activation mode.

The previous completion-recovery commit exposed drift between the canonical
model module and embedded standalone Host examples in full workspace CI. All
eight bundled examples now embed the exact current Chat Completions protocol
source and settings schema, and the module synchronization gate checks
these artifacts, including a deliberately stale fixture. This preserves
strict artifact identity rather than weakening the original Host assertion.


### Mixed completion and transport-failure evidence

A completion-length retry can discard a complete, counted provider response
and then lose the next transport response. The original transport error and
retryability are preserved. For a terminal typed model error without the older
completed-length aggregate receipt, the driver adds a narrow partial receipt:
the number of dispatched requests, the original physical request indexes and
provider-reported input/output tokens for positively counted discarded length
responses, and the number of other dispatched requests not classified by
that receipt. Unclassified is not zero cost. These fields are derived from
the driver's own dispatch and finish boundaries, not parsed from arbitrary
streaming status events. The protocol failure bridge and external
reconciliation use path strip reserved runtime usage claims; historic
external records are retained unchanged. A trusted native adapter is itself
part of the Host trust boundary, and provider-reported counts are not an
independent billing audit.

Successful ModelUsage already aggregates completed retries; no extra
partial receipt enters those totals. The terminal failure projection keeps
the partial receipt separate from the legacy completed-length aggregate,
validates bounded ordered distinct request indexes and nonzero counts, and
does not treat a missing response as a successful model result. The budget
ledger still conservatively settles dispatched failures at the reserved
upper bound. No cost saving can be inferred from an incomplete case. This
is terminal typed-error evidence for one adapter execution, not a full
per-call billing ledger: cancellation, lost worker before terminal commit,
subsequent governance-level retries, non-object error details, or unclassified
other protocol exchanges can leave usage unobserved. A successful outcome
after a governor-level retry does not retroactively manufacture evidence
for earlier failed attempts.

Deterministic local providers across all three wire profiles return a
counted discarded response followed by a deliberately broken response body.
The ordinary governed Agent path preserves the transport error, executes
zero effects, makes no third request, and uses the same conservative budget
receipt on replay. Independent nested-case failure extraction and exact
SQLite, PostgreSQL and MySQL Eval archive round trips keep the known counts
and unknown remainder separate, without provider text or fabricated usage.


### Matched topology qualification (operator experiment)

The earlier adaptive campaign contained only cross-file dependency cases.
The new opt-in `--coding-adaptive-matched` pilot includes two training pairs
(text and numeric tasks), one separate record-processing holdout pair, and
a separately deployed routing case. Each paired case has two source files,
one faulty expression per file, four readonly verifier tests, and the same
tool, model, case budget and timeout policies. Each pair is approximately
matched by source size and domain, not by claimed equal cognitive difficulty.
Disjoint functions have no cross-file import; coupled functions invoke the
other file. Reference repairs are local operator fixtures, never part of
the submitted case workspace, prompt or deployment. A deterministic mutation
test runs each original, both single-file repair variants, and the fully
repaired source: only both repaired files pass the unchanged verifier.

The optimizer authors one fixed package and can choose a single competent
writer or readonly specialists feeding one writer. The model is not forced
to collaborate. A single candidate evaluated across both strata does not
constitute task-adaptive dispatch or isolate a causal topology effect from
prompt changes. The operator records the tested graph even on training
rejection. Train comparison uses fresh matched arm archives and reports both
business and overall pass counts, confirmed tokens only when the relevant
arm's usage is complete, tool calls, completed model overlap if witnessed,
and sum of case wall times (not campaign elapsed time or writer-only time).
Tool-call counts are not counts of actual file mutations. Small synthetic
cases only qualify the experimental path, not a general recommendation for
large codebases. The independent holdout is checked before activation; it
is candidate-only qualification, not a second A/B trial. One fresh artifact
deployment case is likewise candidate-only. Negative or inconclusive
results retain the original baseline. No case, model, budget or verifier
is rewritten after observing outcomes.

Both measured arms share one optional completion-length retry per logical
request, within the existing physical call and token reservation caps.
The builder also uses this bounded policy. At most one authored trial:
8 paired training executions, 2 holdout executions only after training
passes, and 1 deployment case only after gate acceptance. With 12 physical
model requests per case and 40 for authoring, the maximum is 172 admitted
requests; no automatic second campaign. The configured total-token ceilings
are 100,000 per case and 240,000 for authoring (1,340,000 aggregate ceiling,
not expected usage or independent billing). This pilot is not evidence
of efficiency until a real paired evaluation completes.


### Matched pilot results and controlled topology

At `433d0cfa`, an actual-model optimizer selected a single writer. Both
arms passed 4/4 train cases. Baseline/candidate confirmed tokens were
46,833/95,310, tool calls 36/56, case wall sums 43,962/78,266 ms.
Disjoint tokens 18,775/32,414; coupled 28,058/62,896. Both peak completed
overlap one, all eight business/usage archives complete. Training rejected
the cost regression, baseline remained active; neither holdout nor fresh
deployment ran. The authored prompt prescribed repeated search and reread,
consistent with extra steps but not a proven causal mechanism. These are
two single-agent packages, not single versus multi-agent.

The new operator experiment publishes three immutable deployments:
A competent writer; B two readonly analysts feeding a pinned prompt
adapter and identical writer with scheduler cap one; C exactly B with
cap two. Published B/C documents must compare equal after changing that
field alone. No authoring model calls or activation. Responsibility
groups A/B are prompt-scoped; readonly capability is enforced by policy.
No additional writer, dynamic dispatch or whole-writer retry.

Two train pairs of four source files each and two faults distinguish
independently diagnosable subsystem failures from shared-contract
integration failures that survive either single repair. A separate
record-processing pair is candidate-only holdout. Six cases, 24
deterministic verifier runs check each original, both single mutants and
fully repaired source, including expected diagnostic failure indices.
Reference repairs stay operator-only, case quality is approximate.
Rotate arm order, retire authoring Host, then run locked artifacts on
fresh independent scoring Hosts with distinct trial authority.

The optional bounded two-input fan-in witness extends completed model
overlap. It checks frozen graph, exactly eight root node facts, distinct
wrapper/control/leaf lineage and both actual upstream outputs plus
original task in adapter input, with rendered output passed to writer.
The receipt preserves only identifiers, role references, cursor intervals
and timestamps, not raw task/plan text; missing/repeated facts and
unrelated overlap do not give proof. Serial nodes must not overlap.
Concurrent witnesses are bound to actual analyst leaf spans. Old archive
rows do not acquire this evidence retroactively.

Report quality, confirmed/unknown usage, fork-to-join and writer times,
case wall sum and subprocess elapsed including admission and verification.
Tool calls are not actual file mutation count. Host-observed overlap is
not simultaneous provider compute. A/B measures delegation package
overhead; B/C isolates scheduler configuration, subject to model/queue
variation. No routing claim. Equal-pass candidates require at least
5% fully evidenced token savings, or a pass gain without regression,
and topology proof. A passing holdout remains research only, not
activation. Twelve training executions and at most two untouched
holdouts, 12 physical requests and 100,000 admitted tokens per case:
168 requests/1.4M token theoretical ceiling. No authoring or automatic
repeat after timeout/uncertain external execution.


#### First controlled model observations: stop at a recoverable case

On `b71aca43`, the actual-model trial completed the independent catalog
case in all three arms. Single/serial/parallel confirmed tokens were
11,135/24,029/24,611, case wall times 10,613/32,700/28,570 ms, and
tool calls 10/24/24. Distinct model runs 1/3/3 and committed overlap
1/1/2, with specialist fan-in evidence in both arms. Parallel was
12.6% faster than serial by case wall time. Committed fork-to-join time
was 23,959/11,568 ms, while writer time was 8,697/16,956 ms; whole process
elapsed 13,740/36,308/32,159 ms. Thus overlap reduced the measured fan-in
span, but writer variance eroded the total gain. Neither improved
token cost or wall time versus the single writer on this case.
This is one matched observation, not a general topology conclusion.

The next coupled case in the serial arm hit its first analyst's
three-step local limit before any writer ran. Root job was Waiting,
not terminal: 3 physical model calls, 6,457 confirmed tokens, root caps
12 calls/100,000 tokens, no blocked global budget, one retained child
reservation and two reserved tool calls, no active budget operation.
This is resumable budget semantics, not established accounting leakage.
The standalone evaluation helpers were retained (300 s idle timeout)
and the experiment stopped without running any additional case.
No guard was evaluated and no release activated. The root evidence
remains intact, not rewritten by an operator cancellation or timeout.

The operator now records the scored row and observed process count
before stopping on a waiting/unclassified/retained-process boundary.
This is conservative research orchestration, not a new kernel lifecycle
decision. A completed result with a failed verifier is distinguishable
from a suspended task, and no process absence authorizes settlement.
A later disposable-evaluation finalization contract must separate
immutable scoring observation from resumable runtime disposition,
explicit abandonment with effect/cancellation evidence, and idle
process teardown. Do not force-settle an unresolved reservation or
resume a paid experiment automatically.
