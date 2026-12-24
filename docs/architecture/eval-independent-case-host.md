# Design: independent case Hosts for authoring-capable Agent evaluation

Status: the in-process independent case Host slice is implemented below; the original design describes the broader target, including workspace and process isolation work that remains.

## Why this boundary is needed

A release containing tool.kernel_sdk development or gate capabilities currently resolves through the live server's registry. EvalEngine's shared-Host path rebinds workspace resources for each case, but that does not isolate a capability whose factory captures the live ProjectStore, EvalEngine or KernelContext. Cloning the compiled program or registry would copy those captured handles. No amount of prompt instruction, project name filtering, or read-only test files fixes that boundary. The current RSI profile therefore rejects live authoring in targets evaluated in the shared Host.

For Main Agent evaluating a version of itself, the tests must still be able to exercise real construction, Eval and gate operations, but only against an independently seeded experimental universe. The same component contract should work for non-Omni Agent architectures.

## Proposed port and authority model

EvalEngine continues owning durable suite admission, baseline pairing, verdicts, guard checks and release promotion. Add a narrow trusted CaseHostProvider port, not an alternate Agent execution loop. The request freezes execution mode (shared_host or independent_host), experiment profile/fixture digest, original locked release, program, arm, case ID and attempt identity. Provider is configured by the trusted embedding; a candidate cannot choose or weaken it. Default shared_host stays backward compatible. An independent mode must fail closed if the provider is absent, never fall back silently.

Provider returns an owned case lease comprising KernelContext, experiment authority identity, worker lifecycle and evidence retention handle. In the server implementation, build a new KernelHost through the normal builder, with a fresh local state root and a fresh registry created from trusted base factories. Register AuthoringExtension and KernelSdkExtension against *that host's* ProjectStore, ModuleStore, EvalEngine and weak context. Do not clone the live registry after factory registration. Credential resolution is a host-selected allowlist of test credential references, not the parent credential authority. No live project stores, catalog, approvals, runtime DB, Eval DB, control tokens or SDK handles are mounted. Nothing listens publicly. Candidate module declarations use the original release digest; dependency/source artifacts must actually import from the authorized test bundle or source locator before restoring the candidate in the fresh registry.

The independent Host may use disposable SQLite even when parent Runtime/Eval use PostgreSQL or MySQL; parent and child storage authority and lifecycle are separate. Destination backend selection must be explicit if expanded. OS sandboxing of user processes remains enforced by ordinary resource policy; this in-process service isolation does not claim isolation from untrusted native Rust extensions. Only trusted factories may enter the registry.

## Durable case execution

Move the existing single-case execution seam to receive locked SystemBundle rather than a CompiledSystem tied to the parent registry. Compile/restore on the selected CaseHost, bind and materialize workspace there, use the same Supervisor, budget, managed-run and history ports as a normal task. Refactor shared path through the same contract. Parent EvalEngine needs no knowledge of implementation-specific SDK factories or databases.

Case authority identity derives from durable eval ID, arm, case ID, immutable environment identity, and attempt. Persist this identity before executing; case initialization is atomic/idempotent, fixture content immutable. An ephemeral tempdir that disappears after process death is insufficient to guarantee no duplicate work. Store the child run/workspace/receipt durably under managed experimental state, reopen after crash, fence stale workers using normal runtime ownership. Cancel flows through to the admitted child run and reconcile exact effects; do not assume a request timed out before committing. If an execution cannot safely resume, preserve its failed/unknown evidence and require an explicit new attempt, not a hidden replacement.

Before discarding an independent Host, retain the original event/cursor evidence and execution receipts under a stable CaseEvidenceLocation (experiment authority, run ID, content digest and location/manifest). EvalPersistence remains authoritative for the scoring result and links to evidence; never point a child run ID at the parent history reader or destroy source evidence on success. Retention and migration use explicit contracts. Baseline cache identity includes execution mode, environment/fixture identity, scoring version and release/model identity. Do not reuse shared-Host cache entries in independent-Host comparisons. Apply the same rules to withheld guard cases.

## Scope and acceptance gates

- Candidate's tool.kernel_sdk must be compiled against child stores with only permitted fixture target grants and profile IDs. Authoring-enabled self-cases can activate fixture-local candidates, but can neither discover nor mutate parent systems/projects/gates. Test with the same identifiers in parent and child to catch accidental cross-resolution. Test denied parent-only credential lookup, direct activation attempts and external resource injection.
- Seed one controlled experimental project and trusted campaign via the provider, not via the optimizing model. The real candidate uses its own permitted project/SDK operations to propose, build, evaluate and promote an improved declaration. The independent comparison's guard/verifier remains outside the candidate's accessible data. Use a separate live provider configuration for the later real-LLM trial.
- Prove genuine recovery: kill/reopen at case admission, after child completion before parent receipt, and while waiting on bounded work; retry with identical identity, preserve full evidence, reject stale/cross-authority receipts. Test cancellation and expiry. Use parent SQLite/PostgreSQL/MySQL; verify native Win/mac where supported and report unavailable OS capabilities explicitly.
- For accepted releases, export the exact immutable Gate-accepted deployment, then import and run on a separately configured Host. Test locked process locators on clean cache, absence of source authorization as a controlled failure, and never embed raw API credentials. Source archive is a separate deliverable.

Do not put optimizer policy, decisions about what to evolve or a canonical Agent loop into Runtime. The next coherent work package is this execution/evidence port plus a concrete independent-Host provider and fault-injection tests, followed by matched-condition actual LLM task trials. The existing scripted campaign is a lifecycle control, not proof of semantic improvement.

## Implemented first slice: in-process independent experimental authority

The opt-in `EvalRunRequest.case_host` selects an immutable operator-owned profile ID. Shared evaluation remains the default. The provider port receives a content-addressed case identity, locked bundle and timeout, never a parent KernelContext. Shared and independent arms use the existing EvalEngine scoring and gate transitions. Independent profiles require a fresh paired baseline; the guard inherits the exact admitted evaluation profile, not a model-controlled override. A missing profile fails closed at admission and recovery. Scoped EvolutionProfile configuration can reference a case Host; the model-facing schema still does not offer that selection.

`IndependentCaseHostProvider` creates a private child state root from the immutable case identity, locks it over setup and worker drain, persists an identity/deadline manifest before admission and a separate idempotent seed receipt, and uses ServerBuilder to rebuild child ProjectStore, module registry, Runtime, Eval and KernelSdkExtension. No live parent SDK factory, project store, control handle, credential store or database is cloned. Each arm and withheld guard uses a distinct child SQLite authority. The deterministic child run/thread identity is bound to that authority, so completed work is reused when parent case scoring was not persisted. Retained root history is not deleted on success; the parent result includes the authority identity, run ID, exact release, cursor range and SHA-256 digest of committed root events and execution record. The original child catalog, Runtime and Eval databases remain in the retained private authority. No public listener is opened.

For authoring-capable cases, `assertions.case_gate = {"gate_id":"...","system":"..."}` requires the specified real child gate to be accepted, backed by a passed child evaluation and an actual apply receipt, with its candidate still active. Observation runs after the child worker drains, with the same exclusive authority lease held through the read. A model's completion text alone cannot pass. The observation records the child gate state, candidate/active release and receipt content digest. Shared-Host evaluation rejects this assertion. The gate ID for an authorized inner profile/round is obtainable through `EvolutionProfile::gate_id_for_round`.

### Daemon operator setup

The optional `nofyd --case-host-profile-file FILE` loads a single versioned fixture blueprint. Compute its stable ID without starting the daemon using `nofyd case-host-profile-id --file FILE`; reference the resulting ID in the outer trusted EvolutionProfile's `case_host` field. Example structural configuration (pin actual canonical ModuleDefinition digests, not release or model names):

```json
{
  "blueprint": {"pinned_module_digests": [], "allow_prompt_changes": true},
  "credential_authority": "local",
  "credential_env": {},
  "seed_projects": {},
  "evolution_profiles": []
}
```

This empty sample intentionally authorizes no executable model or SDK modules. Fill the blueprint with exact operator-selected pins, fixture project Source values, and fixture-local evolution profiles. Test model references can resolve only explicitly mapped `NOFY_CASE_SECRET_*` environment variables. Use the logical credential authority required by the locked bundle, not the live credential store; no raw secret belongs in the file. The complete configuration and child profiles form the identity. Seed setup is trusted and must be idempotent. The SDK factory only grants exact declared fixture build targets and pins; mutable module types are restricted to static prompts in this slice.

### Actual limitations and next acceptance

This is independent **in-process Host/store authority**, not a general OS sandbox for arbitrary native code or unrestricted external effects. Durable fixture-only workspace cases can now retain the original files and substitute the stable workspace path into inputs. Parent-scored sandbox verifier receipts are now supported for the retained fixture (real Linux single-process acceptance below); unpinned capabilities and dynamic assembly remain explicitly refused; default in-process profiles deny direct directory/process resources. Explicit operator leaf profiles may admit only the confined subset described below. Nested independent case Hosts remain refused. Resource-bearing releases must not be considered portable yet. Next: rebind before effectful admission to child-only resources, preserve verifier/deadline/cancellation evidence across restart, and evaluate dedicated code-repair tasks with a mixed held-out suite. A separate process boundary and least-privilege external resource contracts must be validated before broadening the capability set.

## Entry-point and evidence validation

The ordinary child program admission hook rechecks the pinned module grant for all admitted child programs, rather than only the original optimizer bundle. The initial effect boundary rejects direct workspace, process, dynamic assembly, HTTP tool/MCP and executable-hook capabilities even when their module digest is pinned. Inline, pinned source artifacts remain available for the model protocol; external artifact acquisition is not silently inherited.

A real daemon smoke test is reproducible with `python3 scripts/run-case-host-smoke.py --nofyd-bin PATH --nofy-bin PATH --out REPORT.json` (default local SSE fixture; it requires exactly one child-credential-authenticated call while the parent credential reference is empty). The local mock returned the expected label with measured confirmed usage 42/1 input/output tokens. The explicit real DeepSeek-V4.1-Flash-1214 mode returned the same required label on one independently hosted call, 49 input + 15 output tokens, with a retained-authority evidence digest and a passed Eval. The first shorter-idle-timeout live attempt failed without confirmed usage, so no improvement claim or repeated large paid trial follows from this smoke. This establishes real model transport and fixture-local credentials in the actual daemon entry point. It does **not** establish autonomous real-model self-evolution or portable code/workspace deployment.

The integration test exercises an authoring optimizer with independently configured child registries, paired training arms and a guard. It performs actual four-round child candidate authoring, rejection, promotion and rollback, asserts the child accepted gate/active release, and rejects a case with matching text but a nonexistent gate. It pre-completes a child run before parent evaluation starts and reopens that exact durable case authority; the parent reuses its run ID, output and content digest rather than re-executing it. An overlapping attempt cannot acquire the case lease. The same-named parent project remains unchanged. Parent SQLite/PostgreSQL/MySQL contracts run against independently provisioned databases. A real kill/restart at intermediate execution checkpoints is a remaining stronger fault-injection gate, distinct from the tested completed-child replay.

## Durable workspace binding and replay

The independent provider retains a private fixture directory before publishing its immutable case manifest. A separate bounded workspace receipt binds the fixture digest, staging-directory name, and both original readonly digest maps. Materialization flushes the fixture tree before publishing the receipt; unadmitted staging directories cannot be selected by a run. The case manifest pins the receipt digest and exact canonical directory. Reopening a published case verifies those identities without creating missing data or recomputing the original readonly baseline. The original absolute deadline is unchanged. The parent compares the complete retained managed request (including release, input, thread and parameters) before replaying the deterministic run; the child worker and its resource drains finish before readonly evidence is observed. The parent exposes `case_workspace_identity` beside the original run evidence digest.

The existing optimizer recovery integration now uses the workspace input substitution, a retained repair marker written by the test fixture after the child finishes, and an unchanged protected file. It confirms old run/evidence identity, retained bytes, original readonly evidence, and refuses a missing published directory. This is a receipt-boundary replay test, not a physical crash test or proof of candidate process execution. The initial independent policy continues denying directory, process and dynamic assembly module definitions. No parent path is imported for candidate use; the subsequent process-grant stage must rebind definitions before publication and validate the derived release against its original pins. The original workspace binding cannot be replaced by a verifier receipt.

## Retained verifier observation

Independent scoring runs only after the child worker and execution resources drain, with the lease held. The verifier uses the trusted parent sandbox service and the exact retained candidate workspace, not the candidate's model or child SDK. A bounded, read-only workspace snapshot digest plus exact root event digest, verifier specification and input identify the receipt. Publish a durable dispatch marker before invoking the sandbox and a terminal receipt afterward; a completed receipt is replayed only when its identity still matches the observed workspace. Interrupted or lost dispatch receipts fail closed as unknown, with no invisible re-dispatch. The verifier timeout is separately bounded from the agent-run deadline. The retained case result includes the verifier receipt digest. Real Linux single-process isolation is tested explicitly, and other platforms retain structured unsupported-isolation behavior. Tree-mode verifier mounts remain subject to ordinary sandbox directory constraints; nested parent-state layouts are not yet a portable tree execution capability.

## Explicitly granted workspace-process leaf profiles

This capability is implemented for explicitly opted-in single-process leaf profiles; ordinary authoring profiles remain process-denied. Namespace/tree execution is still outside the initial grant.

1. Keep existing authoring-capable in-process profiles. Introduce an operator-selected leaf-code profile with exact original definition pins, explicit installed runtime mount grants (including execute/read-only distinction), and a retained fixture requirement. Do not inherit the parent's environment/credentials, ProjectStore, process-session handles, dynamic assembly, MCP/HTTP, external artifact sources, or unrestricted runtime-image acquisition. The initial leaf profile does not mix SDK authoring writes with external process grants.
2. During case opening, validate the original locked bundle and pin set without building or importing any original filesystem-bearing definitions. Derive the child document by rebinding only audited workspace-bearing factories (directory, cwd/scope, nested workflow). All directory grants must resolve to the one retained fixture root, not a candidate-provided absolute path. Other native configurations remain exact pins.
3. Compile the derived document only against the independent child registry; compare resolved factory contracts and module definitions against the approved original/derived pairs. Persist the source release digest, effective release digest, workspace receipt digest and trusted profile identity before effectful publication or run admission. Reopen must recover the same effective release; a different digest means a new experiment, not replay. Never union original and transformed workspace module digests into executable grants. The core Runtime retains its normal compositional contract; this is a case-provider boundary rather than a new global Agent loop.
4. The admitted compiled leaf program must carry the exact approved tool dependencies. Only independently verified runtime paths may be mounted, read-only with explicitly permitted execution; only the retained workspace is writable. Require real enforced Linux isolation, no network proxy. Process sessions and additional mount sources need separate grants and validation. Missing or unsupported isolation must be reported, never replaced by an unconstrained execution fallback. External code and fixture files are still untrusted even if their schemas are valid.
5. Exercise actual tool execution in an independent workspace: candidate process writes a repair, protected files stay unchanged, the parent's verifier observes the actual bytes after the child execution domain drains. Inject process death at fixture publication, run admission, candidate terminal commit and verifier dispatch/completion boundaries. Recovery preserves the exact lineage, refuses conflicting or missing bindings, and never silently performs an unknown effect again. A completely lost authority directory requires a parent-side admission intent record, not an inferred fresh trial.
6. Only after the mechanical contract passes, use matched actual-model coding cases with varied defects and held-out fixtures. Compare pass rate and cost separately; test real deployment on a clean authority. A successful syntax check, exported release, or fabricated completion text is not proof of task success.

### Implemented acceptance evidence

A leaf grant contains exact native runtime mount path/canonical path/execute tuples and a configured helper path and content digest. The provider compares the actual installed pinned helper digest, not just the binary path. The parent and case authority paths are denied as runtime mounts. Leaf mode admits only single-process no-network sandbox declarations and non-executable retained workspace directory grants; the existing native sandbox controls execution. The original source definitions are never imported into an independent leaf Host. The effective bundle is compiled against the child registry, the original/effective factory descriptors and declared module set are checked, and a durable binding commits both release digests before the effective bundle is installed. Only derived exact pins are checked at child execution admission. The separate in-process authoring profile retains its existing capability rules.

The parent persists the exact child binding before managed admission, and the effective managed-request digest before submitting the run. A missing child authority after intent is a permanent conflict; a dispatch marker without a retained managed record is an unknown effect and must not rerun. Lost or changed verifier receipts are also permanent conflicts, rather than an indefinitely retried transient error.

The Linux integration exercises an actual sandboxed tool writing a fixture repair marker and attempting (and being denied) a write to the original source workspace. It then replays the identical terminal child with a real read-only verifier, verifies exactly one repair, and checks that lost binding / complete authority directories cannot be silently rebuilt. The standalone process crash harness `scripts/run-leaf-case-recovery.py` physically SIGKILLs its own nofyd at two distinct boundaries: after tool write before receipt (rejected after restart, marker only once) and during verifier dispatch before completion (terminal error after restart, no duplicated verifier). Both retain the original authority and dispatch marker, preserve the parent file, and leave no orphan process in the test harness cleanup. The first verifier-crash attempt revealed a genuine permanent-versus-transient error classification bug; the corrected run terminated with the unknown effect instead of retrying indefinitely.

Real DeepSeek Flash leaf evaluation repaired the ranking fixture in 4 model calls / 4 tool calls, zero tool errors, 7,510 input + 422 output confirmed tokens and roughly 4.7 seconds of case runtime; the independent Python verifier passed, the candidate had a distinct effective release and retained workspace/verification receipts. This does not establish RSI superiority or arbitrary process capabilities.

### Standalone locked deployment verification

The SDK's `EvalEngine::evaluate_locked_case` and operator CLI `nofyd case-host-evaluate` use the same independent case execution, durable admission and scoring paths without importing an original source release in the scoring Host catalog. The input is a locked exported deployment (no external runtime acquisition), operator profile and trusted case file. The source workspace need not exist. Choose a fresh private state directory and a stable trial name for replay:

```sh
nofyd case-host-evaluate --profile-file leaf-profile.json --deployment exported.json \
  --case-file fixture.json --state-dir clean-state --trial standalone-repair --program main
```

This is a standalone verified case execution, not promotion or a paired Eval; it retains the independent case evidence rather than fabricating a parent catalog publication. Runtime paths remain explicitly operator-granted, so it is not an assertion that native binaries are portable across operating systems.

The standalone path was exercised with the actual DeepSeek Flash model on a different percentage-clamping repair, an exported seed deployment and a retired original workspace. A fresh scoring Host with no source catalog re-bound and completed the release: 7,671 input + 715 output confirmed tokens, 4 model calls and 4 tool calls, zero tool errors and a passed Python verifier. That is an unmodified seed deployment proof, not an accepted optimized release. The deterministic standalone CLI regression additionally runs the same exported package twice with the same retained trial identity after retiring its source path; the effective release, run, root evidence and verifier receipt all match and the repair marker is written only once.

## Standalone scoring boundary and native disposition

A score and the runtime's current status are different facts. An independent
worker join permits the verifier to inspect its retained workspace; it does
not imply that a recoverable job, attached child, reservation or uncertain
external effect is settled.

The optional `case_runtime_observation` is a redacted point-in-time native
read after worker join. It binds the original authority, run, job sequence
and submission digest and compares the execution record from scoring with
the record read after quiescence. JobMissing, QueryUnavailable and
IdentityMismatch remain explicit; a score's string status never fabricates
a native job status. Waiting and Failed are recoverable queue states;
Closed is distinct from Cancelled and administrative Abandoned. The
observed root/attached tool recovery flags are advisory, not reconciliation:
empty paginated views with a continuation and query errors are Unknown.
A bounded native budget page retains per-root-ledger reservations and active
operations/child counts without retaining raw operation payloads. Page
exhaustion is explicit. Overlapping governance scopes must not be added as
if they were independent consumption, and this read cannot certify external
BudgetStore settlement.

A standalone score receipt is separately frozen in the parent-owned private
case admission directory, before the independent authority guard is released.
A per-authority parent lock also fences concurrent score lookup and child
worker admission.
The receipt binds the admission identity, effective release, workspace,
scored root evidence and result digest. It is bounded, written durably with
no replacement, checked on reopen, and returned as historical evidence with
an explicit replay marker in the SDK's
`evaluate_locked_case_with_receipt`. Replaying an already scored trial
does not open a case worker, repeat model requests or dispatch a verifier.
Changing the case/profile/release/trial means a different authority.
A corrupted receipt fails closed rather than replaying or resubmitting.
Paired Eval and Gate results continue to use the normal Eval persistence
contract; the standalone receipt does not create a parent Eval or active
release. A new live disposition query, not an archived receipt, is needed
before any future operator-directed lifecycle mutation.

Standalone helper shutdown uses an idle-only request, not the historical
administrative shutdown operation that may cancel non-surviving sessions.
The daemon serializes accepted socket admission with the idle-stop
decision, checks for other accepted connections, active one-shots,
nonterminal sessions and remaining Linux process-journal entries, and
does not spawn a helper for cleanup. A Busy/unknown result never falls
back to cancellation. Acceptance is not a physical-exit receipt.
Only a fresh scored Closed job with a matching execution record, no observed
tool recovery and a fully enumerated native budget page without active
reservations is eligible for the standalone idle request. A verifier
failure alone is not a reason to retain a physically idle helper, and a
passing score alone does not authorize stopping a retained job. The score
is delivered before helper housekeeping. Waiting/Failed/unknown or archived
trials remain retained without implicit resume, cancellation or abandonment.
Explicit operator finalization, with a separately durable lifecycle receipt,
is a different operation and is not implemented by this scoring boundary.

## Explicit retained-case disposition (operator-only)

The default remains preserve. A frozen standalone case with an exact bound
Waiting or Failed native job may be sealed only by an operator who has the
original profile and exact score artifact and explicitly acknowledges unresolved
effects. The ordinary runtime's recoverable Waiting/Failed semantics are not
changed. The model, SDK authoring tools and promotion gate cannot initiate this
administrative operation.

For a disposable evaluation authority, save the original JSON output from
`nofyd case-host-evaluate` as the score file. The retained score is not an
enriched campaign row or a summary. A deliberate operator action is:

```sh
nofyd case-host-finalize \
  --profile-file profile.json --score-file frozen-score.json \
  --state-dir /absolute/retained-scoring-host \
  --reason "operator closes this disposable trial; retain unresolved evidence" \
  --acknowledge-unresolved
```

Finalization verifies the full score digest and its immutable admission, job
submission and execution record binding. Missing or inconclusive evidence,
a progressed native record, Closed/Cancelled/non-Waiting/non-Failed state,
changed reason, or missing original authority metadata is refused, not repaired
by starting a Host. The parent retains the original score lock and persists a
no-replace finalization intent before invoking the original provider's native
administrative authority. The stable command ID binds the score and requested
reason. A crash or lost response after native command commit reuses that exact
ID and checks the stored native Abandonment, submission, root/thread and reason.
A separate immutable finalization receipt follows; repeating the same request
returns the prior receipt. The score, metrics, verifier result, model usage and
workspace history remain unchanged. The receipt is proof of explicit native
thread sealing, **not** proof of payment reconciliation, child reservation
settlement, external effect rollback, process exit or safe deletion. Nothing
automatically advances to the next paid trial.

### Retained administrative access

The local independent provider currently binds its original placed SQLite
runtime. It verifies the original private case-lock, manifest, seed identity,
effective release receipt, workspace identity and retained Host path before
opening the narrow Host administrative rail. No normal KernelHost or Loader
startup, catalog import, credentials, source registry, model factory, tool
execution, verifier, worker or process-session recovery is permitted. Other
providers must implement the explicit retained administration port or fail
closed; a native network-runtime binding is never silently reopened as SQLite.

Existing placement metadata and protected-root registry are required, and the
original exclusive native execution guard is held during the exact operation.
The writable SQLite open checks the pre-existing admission and placement markers,
logical/physical authority, native schema and placement guards, and initializes
only the connection's temporary retention bookkeeping. It does not create
a missing durable schema or marker or run normal schema backfill. The reference
admission policy uses the same commit fence and artifact/image stores as normal
Host execution without constructing the process-session manager. The original
supervisor executes only the acknowledged native Abandon command under its
lease; the administrative route bypasses registry restoration. Native
abandonment and the finalization receipt are rechecked independently.

The acceptance cases deliberately seal synthetic, disposable retained
authorities only: a Waiting local-cap model/readonly-child case and a paused
approval case. Verify the lost-native-response retry and exact immutable score,
zero new model/tool calls, unchanged reserved native budget and no reading of
an unrelated process-session record. A missing placement marker or missing
retained Host must fail without reinitializing it. Cross-platform HTTP tests
exercise the native operator rail without requiring Linux execution isolation;
real leaf and CLI cases use local scripted providers, not paid models.

### One immutable score boundary for each independent Eval arm

Standalone, paired baseline, paired candidate and guard use the same private,
per-authority scoring lock and no-replace receipt. The authority digest already
binds the exact evaluation key, arm, case, program, timeout, release, fixture
and provider profile. The child worker is joined and scored, then the frozen
receipt is persisted before its authority guard is released. Only afterward
is the score projected into the parent Eval persistence. If a crash or a
database error drops that projection, replay loads the exact frozen
CaseExecutionResult without reopening a child Host or running the verifier.
A paired campaign refuses stale scoring versions instead of re-running an
already retained authority. Historical standalone replay remains historical.

The independent case SQL projection is immutable in SQLite, PostgreSQL and
MySQL: an exact result and classification replay is a no-op; a different
result, classification, or independent/shared replacement is a conflict.
The compare and first insert share the same native short write transaction.
Shared legacy Eval rows retain their previous replacement behavior. Existing
historical independent rows without a frozen sidecar may be observed if
their original authority and scoring version match, but no new score is
fabricated for missing evidence. A present frozen receipt must agree exactly
with its SQL projection.

Acceptance deliberately refuses the parent SQLite candidate projection
after the child score has frozen, then retries the missing projection while
a synthetic invalid session record prevents a normal child reopen. The
parent must recover exactly the archived result, not re-run the child. Native
DB coverage also checks conflicting independent score projections in all
three backends and shared store contract races. Campaign continuation remains
a separate policy question: an accurately scored intentional approval pause
or local step-cap outcome can still leave a recoverable native job. A frozen
score alone is neither a settlement proof nor authorization to continue
another paid trial.


### Campaign continuation is not case quality

A trusted independent Eval request or operator-owned RSI EvolutionProfile can
set the following field:

    "case_continuation": "require_observed_closure"

The policy belongs to the immutable request/profile identity, not to an
Agent-editable case, prompt, threshold, or candidate. The live campaign
generators now explicitly select it; old profiles without the field retain
their existing identity and observe-only semantics. A shared Host cannot
select this policy.

A frozen case score remains the quality fact, including when an explicitly
expected pause passes its assertion. Before dispatching another case in any
baseline, candidate, or guard arm, the Eval engine requires bound native
job closure at the same scored execution record, observed absence of root
and attached recovery targets, an exhausted native budget page without
observed reservations, and confirmed model usage evidence (or a complete
trace observing zero model starts and zero usage events). Omitted or unknown
model failure receipts also stop the campaign. Missing or ambiguous observations stop
continuation. These are native evidence bounds, not a proof of external
settlement, physical process exit, or safe deletion.

The engine archives the immutable score before recording the terminal Eval
Error with a typed case_continuation_block (arm, case, authority, reason,
and original quality result). A restart reads all archived rows for the arm
before new dispatch. Strict campaigns require the exact immutable parent
score receipt for every archived row; old observe-only archives retain
legacy read compatibility. A failed parent disposition write cannot cause a held
case to be silently skipped. A blocked pre-activation guard rejects the gate;
a blocked post-activation guard uses the existing rollback rail. Neither
changes that case's quality score. No automatic resume, abandonment, or
cleanup follows. Operator-only retained finalization remains separate and
does not turn a historical blocked trial into a passed evaluation.

Strict RSI profiles require sequential completed quality trials; a running,
aborted, errored or missing prior round cannot be bypassed by choosing a
later round number, and a retained guard or incomplete trial blocks a new
selection. Same-Host submission and selection admission is serialized;
durable Eval/Guard receipts are rechecked after restart. The scoped model
cannot override the policy. A scoped guard status exposes only a boolean
case_continuation_blocked, not the withheld case or verifier diagnostics.
An operator can explicitly authorize a fresh
campaign after reviewing retained evidence; cross-Host distributed
admission fencing is a separate deployment concern.

Operator live drivers also retain their private parent authority when a
strict campaign boundary is blocked or unclassified. They distinguish
incomplete/retained cases from measured quality rejection, request only a
graceful parent stop, and preserve state and child evidence. They do not
invoke generic force-cleanup or erase the workspace based on a missing
receipt or a builder completion claim.


### Retained operator receipts

For any frozen independent score (standalone or paired baseline, candidate,
guard), the operator can inspect the private parent state without loading a
profile, registry, model credential, work tree, or child Host:

    nofyd case-host-inspect --state-dir STATE --authority AUTHORITY --case-id CASE
    nofyd case-host-inspect --state-dir STATE --authority AUTHORITY --case-id CASE --view score

The default status is a point-in-time observation of immutable parent
receipts. Native_at_score is historical; finalization_observation is
no_intent_observed, intent_observed (native action may or may not have committed),
or receipt_observed. An immutable receipt is not an effect-settlement proof.
The score view emits the exact original score JSON, suitable for the existing
case-host-finalize --score-file command. Both reads verify admission/score
bindings and reject missing, malformed or changed evidence without creating
state. Finalization still requires the exact configured provider, explicit
reason and acknowledge-unresolved, and does not change historical scores.


### Static bounded evaluation campaign

An operator can optionally bind a native per-case ceiling to an independent
case Host blueprint:

    "native_budget_ceiling": {"max_model_calls": 12, "max_total_tokens": 100000}

At locked-release preflight, case admission, and effective program admission,
both limits must be present on a required connected native governance.budget
with a resource.budget ledger; an unused pinned module or a different resource
does not qualify. Native request-bound reservation already includes driver
retry bounds; missing request bounds prevent a model dispatch under a hard
token cap. The actual configuration can be tighter than the ceiling. Such a
case provider may not mount child authoring profiles or Kernel SDK authoring
tools, which could launch separately metered evaluations. The optional field
is part of the provider identity; absence preserves old identities.

A scoped explicit formation or optimization profile can additionally include:

    "campaign_budget": {
      "case_ceiling": {"max_model_calls": 12, "max_total_tokens": 100000},
      "max_case_authorities": 5,
      "max_model_calls": 60,
      "max_total_tokens": 500000
    }

Profile admission checks the installed provider's case ceiling and checked
integer arithmetic for *all* authorized slots: formation one training arm per
round; optimization two; and at most one held-out guard if promotion is
allowed. Strict observed closure and pre-activation guards are required. The
locked baseline and candidate are preflighted before Eval admission, and
the exact profile baseline is immutable; a formation submission never
implicitly picks up a concurrently activated comparator. The generation CAS
still governs promotion. Each slot has its durable unique evaluation or gate
identity; retry reuses its score or command receipt. This static envelope
does not use aggregate confirmed usage to admit new rounds or recycle unused
capacity, so no cross-ledger sum or refund is inferred from an unknown case.
Dynamic shared-credit pool admission, if later required, belongs in a
transactional EvalPersistence domain operation, not Runtime's Agent loop.

The structural driver declares the bound before deriving the case profile ID
and records it separately from measured quality, confirmed tokens, elapsed
time, and human development effort. It excludes the optimizer's own separately
governed root, post-selection fresh deployment verification, other campaigns,
external non-model effects, and provider billing. It describes native model
request-bound admissions under trusted model factory/request contracts,
not a claim that an external provider cannot over-report or overbill.
An unknown receipt remains unknown and strict continuation stops.


The frozen score also records the declared native case ceiling and separately
observed per-scope effective limits, charged usage (which can include
conservative accounting), outstanding reservations, amendments and blocked
status. Strict continuation requires a compatible observed bounded root
ledger for a capped case and refuses absent, amended, blocked, or individually
over-ceiling evidence. Overlapping root scopes are never summed; the required
floor at admission is the enforcement mechanism, not a guessed aggregate
from the read-only ledger projection. Native charges are not provider-confirmed
tokens, physical dispatch receipts, or bills. Historical scores without the
optional evidence retain their original digest.

The read-only status view includes strict_boundary_at_score: null means the
strict historical classifier found no block (not current or external settlement);
a typed reason means no further bounded trial can be admitted from that evidence.
The standalone topology controller additionally checks exact frozen-score
identity through this existing native classifier before its next trial.
It records the static total case and native-call/token reservation bounds
and stops on incomplete usage or uncertain classification even after a
quality-passing case.


### Proposed next controlled topology experiment (not authorized to execute)

Do not retry, resume, seal, or clean up the old retained pilot. The next study
would use a new private authority and a previously undispatched matched pair:
independent-telemetry (disjoint) and coupled-billing (coupled). Reserve
independent-shipping and coupled-expiry as held-out cases for at most one
selected arm. The two training cases provide a matched diagnostic contrast,
not a general performance benchmark.

Freeze three releases: A single writer, B two readonly specialists then the
same writer with serial scheduling, C the byte-identical B graph except
parallel scheduling of the two specialists. Pin the same model and tool
contracts, exact writer definition and global budget in all three. Proposed
readonly local step cap is four rather than three; the previous three-step
boundary stopped one real case, and that case remains untouched. Proposed
native root ceiling for each new case is 16 model requests and 100000 token
reservations, including internal retry bounds. The native ledger may stop
earlier; a ceiling is not an entitlement to consume every request. There are
six training executions and at most two held-out executions, thus an upper
bound of eight case authorities, 128 native model requests, and 800000
native token reservations. No model authoring or release activation is part
of this controlled comparison. This bound is not a provider invoice.

Pre-register exact deployment digests, provider profile identity, case
fixture digests, rotated arm order, the shared floor and writer pin, and the
bound before the first model dispatch. Among completed training arms require
no regression, all candidate cases passing, and either quality gain or at
least 5 percent confirmed-token improvement over A. B must show serial
completed-span evidence, C must show actual overlapping completed spans and
an exact fan-in proof. Record wall time separately; speed alone does not
qualify the candidate. Only the selected qualifying arm gets the two held-out
cases; both must pass and have complete accounting. Stop immediately on a
retained/unknown boundary, incomplete accounting or missing exact score; do
not retry the same external operation or infer costs from an absent receipt.

This is a proposal for a new plan, not the default existing topology driver
(which retains its original all-fixture plan and 12-call/3-local-step floor).
It needs an explicitly prepared new bounded configuration, successful native
CI, and the operator's approval before any actual API invocation. Dry-run
preparation may only use an isolated synthetic or no-dispatch configuration.

#### Offline numeric-v2 preparation

The named preparation path is deliberately not an execution switch:

```sh
python3 scripts/run-topology-live.py --study numeric-v2 --dry-run \
  --base-url http://127.0.0.1:9/v1 --model nofy-plan-synthetic \
  --allow-private --out-dir /tmp/nofy-topology-numeric-plan
```

Use a fresh operator-private directory and a local synthetic provider. A
non-dry numeric-v2 invocation rejects before creating any state. The
existing full-v1 default is unchanged. Preparation registers the three
releases without activation or model requests, locks the 16-call/100000
token native governance floor and four-step readonly analysts, and persists
each case fixture, the independent Host profile, deployment artifacts, and
the exact rotation in topology-plan.json. The plan explicitly records its
non-executable disposition, selection rule and aggregate ceiling. Its
canonical digest is in topology-report.json. The manifest contains fixed
relative artifact names and byte hashes; verification rejects changed or
missing files, symlinks, wrong cohort, changed writer/scheduler relationships,
and divergent root budget. The preparation manifest does not itself grant
authority to consume paid API resources or activate any release. A future
execution adapter must bind an approved plan digest, verify the actual native
profile and release identities before dispatch, and use a fresh case
authority for every preallocated slot; it must not regenerate the plan,
relax an exhausted ceiling, or consume a held-out case before qualification.

The synthetic integration test independently observes zero requests at a
local HTTP provider, rejects non-dry numeric-v2, and challenges every frozen
artifact with byte tampering and a symlink substitution. This verifies
preparation and integrity wiring, not live-model quality or cost.

#### Exact execution rehearsal (synthetic lane)

The separate synthetic operator command consumes an already prepared numeric-v2 or numeric-v3-mirrored plan,
not a regenerated graph:

```sh
python3 scripts/run-topology-prepared.py --synthetic-local \
  --plan-dir /private/prepared --plan-digest EXPECTED_CANONICAL_DIGEST \
  --out-dir /private/fresh-execution
```

This entry point is intentionally limited to a credential-free literal
loopback HTTP provider and the fixed leaf coding registry. The isolated
scripted HTTP fixture is the intended caller. External providers, credential
references, seeded projects, evolution profiles and externally acquired
runtime sources are rejected; subprocess environments do not inherit API
keys or proxy settings. It is not a permission to use a paid provider, and
it is not a general-purpose security sandbox for arbitrary user programs.

The controller snapshots the exact approved artifact bytes in a fresh private
directory, rechecks the canonical digest and artifact hashes, and uses
`nofyd case-host-preflight --profile-file ... --deployment ... --program main
--case-file ...` for **all three releases and all four fixture inputs before
dispatch**. Native preflight parses and verifies the locked bundle, confirms
the same trusted structure, pinned modules and connected budget floor, and
returns the native profile identity, release identity, program, case IDs and
case ceiling. It constructs no Host, case directory, registry, model or
worker. Preflight is structural validation, not a guarantee of subsequent
resource availability or successful execution; execution revalidates its
own admission boundary.

A no-replace, fsynced campaign intent in the original prepared directory
fences a second invocation from that directory; the distinct execution
directory and its frozen snapshot preserve the same intent, so the snapshot
is not a second runnable plan. This is a local operator one-shot marker, not a distributed lease or a guarantee against copying the
manifest to another directory. Every preallocated slot has its own durable
intent before dispatch and a receipt binding the actual independent
authority, run, original frozen score digest (when observed), enriched
result bytes and disposition. The case CLI receives the copied exact
fixture/release/profile bytes and a fresh trial ID; it cannot substitute a
newly authored release. The Rust frozen classifier must establish strict
closure before another slot is admitted. A timeout leaves the spawned case
CLI alone and preserves the process/slot intent as unknown; no silent kill,
retry, resume or automatic finalization occurs. Unknown or retained slots
stop the study, including any held-out dispatch. A completed quality
failure is different from an unresolved execution boundary.

The synthetic acceptance fixture covers the full 6-training + 2-held-out
path with all independent verifiers passing and a deliberately scripted
usage difference to exercise selection. It proves the registration,
execution, bounded selection, held-out isolation and no-activation
mechanics, **not** a genuine model-quality or token-efficiency difference.
A second independently prepared synthetic plan forces a readonly analyst
to its step limit; execution stops after the first completed single-writer
slot and the retained serial slot, with no third slot, second case or guard.
A third independent synthetic plan emits a tool-call choice without the
required provider usage. The bounded native model protocol rejects it as
usage_unavailable without retry, records zero confirmed usage separately
from a conservative nonzero native charge, and retains the failed slot.
No second slot is admitted. Prepared sources and inspection snapshots refuse
replay. No existing retained live pilot is accessed.

The Linux Eval-storage CI job explicitly runs the native scripted topology
acceptance after building the actual daemon, helper and CLI; the generic
Python unit suite alone does not count as native execution coverage.


#### Explicitly approved live campaign (operator lane)

The live lane uses the new numeric-v3-mirrored preregistration (single,
serial, parallel on the first case; parallel, serial, single on the second).
This reverses every pairwise order once without increasing the number of
slots. It does not eliminate provider queue/cache carryover, balance every
ordinal position, or establish generality from two training cases. The old
numeric-v2 plan and digest remain valid as synthetic inspection material.

Prepare the locked releases with `run-topology-live.py --study
numeric-v3-mirrored --dry-run`, the intended HTTPS endpoint, model and a
credential reference. For preparation only, use a non-secret placeholder
environment value; the actual credential is not required for publication.
Do not give the authoring daemon the real secret. The frozen release binds
the provider URL, model, credential reference and strict native request
limits, not a credential value.

After explicit operator approval of the bounded experiment, create a
separate owner-private authorization directory with an owner-private
`authorization.json` containing the following exact fields:

- `schema`: `nofy.live-topology-authorization/v1`
- `approval_reference`: an operator-specific decision reference
- `plan_digest`: the canonical digest of the newly prepared mirrored plan
- `budget`: the exact preregistered budget object (6 training, at most 2
  held-out executions, max 16 physical calls/100000 native total-token
  reservations per case, 128 calls/800000 reservations for the campaign,
  zero authoring calls)
- `activation`: false

Use the approved private environment variables
`NOFY_RSI_LIVE_BASE_URL`, `NOFY_RSI_LIVE_MODEL`,
`NOFY_RSI_LIVE_API_KEY`. Never place the key in an artifact or command-line
argument. The live CLI requires an affirmative entry point and the exact
matching authorization:

```sh
python3 scripts/run-topology-approved-live.py --approved-live \
  --plan-dir /private/prepared --plan-digest EXPECTED_CANONICAL_DIGEST \
  --approval-dir /private/authorization --preflight-only
python3 scripts/run-topology-approved-live.py --approved-live \
  --plan-dir /private/prepared --plan-digest EXPECTED_CANONICAL_DIGEST \
  --approval-dir /private/authorization --out-dir /private/fresh-execution
```

The static preflight does not dispatch or consume the authorization. The
live path rejects the old rotation, any mismatch with the approved HTTPS
provider/model, extra credentials, private-network allowance, remotely
acquired runtime modules, and seeded/evolving agents. It snapshots and
revalidates exact artifacts and performs native structural admission with a
credential-free environment before writing the irreversible local execution
intent into the separate authorization, source, execution and snapshot
directories. An already consumed authorization refuses another execution
even if the plan directory was copied; this is a local operator record,
not a distributed one-shot service. Only the scoped Native Case Host
credential variable is added to the dispatch environment. Raw diagnostics
and fixtures remain in private directories; report output is scrubbed.
The same strict native case classification, per-slot evidence, holdout
gate, and no-activation rule apply. Native reservation caps constrain
admission, not a third-party monetary invoice or proof of provider billing.
A provider may expose cache usage separately; absent counters are unknown,
not zero. Latency is reported, not independently sufficient for promotion.

The opt-in offline integration verifies real locked-release preflight
against a non-dispatched HTTPS listener, tests endpoint/model/key rejection,
simulates an unknown first slot and proves the same authorization cannot
execute a copied plan. The mirrored synthetic full campaign verifies
native selection, exact case order, holdout and withholding paths without
charging the real provider. Neither is real-model quality evidence.


#### Budget-stop origin evidence

The shared ledger governs admitted physical operations, whereas an Agent's
configured step ceiling and a recipe limit are separate local execution
constraints. A nested Agent can stop at its own step ceiling while the
root ledger is below its model-call or token ceiling. In particular, a
parent workflow can observe budget_exceeded with a Waiting job and an open
child reservation even though no provider request is still active.

Native Agent invocations now attach an optional structured budget_stop
reason to their existing Terminated/budget_exceeded event. The recorder
is scoped to the exact invocation identity, observes the first concrete
cause, and is not inherited as authority by a child. It distinguishes
the locally observed step counter/limit, recipe stop, shared deadline,
and an observed ledger denial (phase, bounded dimension/reason and native
scope digest). Custom/unrecognized denial text is not propagated into
the score. An enclosing propagated stop for which no direct cause was
observed remains unclassified. It must not pretend to be the original
leaf. Absence of evidence in a historical event is likewise unknown.

Independent case scoring projects bounded receipts containing the
committed event cursor, run/parent/node identity and structured cause,
bound to the full root evidence digest. At most 32 receipts are retained;
additional events are counted separately. This is diagnostic metadata
only: the original status, score, immutable frozen result, native ledger,
and strict continuation classifier remain authoritative. Old frozen
scores omit the new optional field and do not acquire synthetic evidence.

A budget-exceeded or paused Agent is not automatically abandoned. The
native ChildGroupReceipt policy settles it only under the existing
authorized cancellation condition; otherwise the child/parent and held
reservation remain recoverable. Do not translate a local step stop into
a global budget amendment, release the reservation based on process exit,
or automatically continue a paid campaign. The separately authorized
operator can decide recovery versus abandonment using the exact native
authority. The next stage must specify local-ceiling exhaustion recovery
semantics before changing native lifecycle behavior.
