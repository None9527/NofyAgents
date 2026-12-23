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

This is independent **in-process Host/store authority**, not a general OS sandbox for arbitrary native code or unrestricted external effects. Workspace/verifier cases, unpinned capabilities, direct workspace/process/dynamic assembly resources, and nested independent case Hosts are explicitly refused for now. Resource-bearing releases must not be considered portable yet. Next: an atomically persisted fixture workspace and readonly evidence manifest; rebind before effectful admission to child-only resources, preserve verifier/deadline/cancellation evidence across restart, and evaluate dedicated code-repair tasks with a mixed held-out suite. A separate process boundary and least-privilege external resource contracts must be validated before broadening the capability set.

## Entry-point and evidence validation

The ordinary child program admission hook rechecks the pinned module grant for all admitted child programs, rather than only the original optimizer bundle. The initial effect boundary rejects direct workspace, process, dynamic assembly, HTTP tool/MCP and executable-hook capabilities even when their module digest is pinned. Inline, pinned source artifacts remain available for the model protocol; external artifact acquisition is not silently inherited.

A real daemon smoke test is reproducible with `python3 scripts/run-case-host-smoke.py --nofyd-bin PATH --nofy-bin PATH --out REPORT.json` (default local SSE fixture; it requires exactly one child-credential-authenticated call while the parent credential reference is empty). The local mock returned the expected label with measured confirmed usage 42/1 input/output tokens. The explicit real DeepSeek-V4.1-Flash-1214 mode returned the same required label on one independently hosted call, 49 input + 15 output tokens, with a retained-authority evidence digest and a passed Eval. The first shorter-idle-timeout live attempt failed without confirmed usage, so no improvement claim or repeated large paid trial follows from this smoke. This establishes real model transport and fixture-local credentials in the actual daemon entry point. It does **not** establish autonomous real-model self-evolution or portable code/workspace deployment.

The integration test exercises an authoring optimizer with independently configured child registries, paired training arms and a guard. It performs actual four-round child candidate authoring, rejection, promotion and rollback, asserts the child accepted gate/active release, and rejects a case with matching text but a nonexistent gate. It pre-completes a child run before parent evaluation starts and reopens that exact durable case authority; the parent reuses its run ID, output and content digest rather than re-executing it. An overlapping attempt cannot acquire the case lease. The same-named parent project remains unchanged. Parent SQLite/PostgreSQL/MySQL contracts run against independently provisioned databases. A real kill/restart at intermediate execution checkpoints is a remaining stronger fault-injection gate, distinct from the tested completed-child replay.
