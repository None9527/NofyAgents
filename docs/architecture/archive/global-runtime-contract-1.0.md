# Global Runtime Contract 1.0 — design review (draft)

Status: 2026-12-27, proposed after M3 integration evidence. Do not change frozen Release identities or begin broad refactoring until the scope and acceptance matrix are agreed. M3 compatibility repair is separate.

## What has been observed

M3 adds window-based transport recovery while preserving the old finite-attempt implementations. The official modules moved from `governance.budget` + `resource.budget` to `governance.budget_window` + `resource.budget_window`. Both factories produce the typed Runtime `GovernanceProfile` with `InstalledBudget`. The old independent CaseHost/Toplevel topology verification inspected factory string and raw JSON config, not the actual connected/compiled authority. Consequently published valid new packages were rejected at independent validation. The first compatibility patch recognized the new governor but missed the new ledger, proving the replacement boundary is distributed. Separate generator drift reintroduced default retry=3 in generated schema, though the active declaration uses null. These are evidence of coupling, not evidence that metered execution itself was incorrect.

The M3 real longitudinal run closed accounting for 95/95 physical requests (2,087,918 tokens); ten CLI analysis/continuity cases passed, four code repair failures remained, and no experience improvement was established. One output cap truncated tool arguments. Distinguish reliable execution from semantic quality.

## Design principle

Unify the trusted execution contract, not the business schema and not all module implementations. Implementations are replaceable; effective constraints must be machine-verifiable. Version compatibility is not a grant to switch an in-flight task's resource identity.

### Layer 1 — Declared implementation

- Existing `ModuleDefinition / ModuleDescriptor / ModuleRef`, factory revisions and exact dependency graph remain the release identity.
- Configuration/schema is factory-specific. Build-time validation is pure and does not perform remote work.
- Keep the V1/V2 pairings exact; old snapshots and Release lock bytes are never rewritten by a compatibility map.
- Required policies, governors and resource dependencies must be present in the relevant reachable program closure, not just declared somewhere in the package.

### Layer 2 — Effective native contract (first pilot: budget)

Do not create a general-purpose claim registry first. Start with a read-only native budget contract derived from actual `ModuleInstance::Governance(Arc<GovernanceProfile>)` and its installed resource. `GovernanceProfile::limits()` already exposes effective limits intersected at construction; the Runtime can expose the required additional identity and actual durability through a typed introspection port. Admission must know the required module reference, actual resolved implementation/revision, resource binding, effective finite bounds, authority/ledger scope and hard-vs-advisory semantics. The factory-specific retry policy/recovery window is separate from physical budget semantics.

Use two independent checks:
1. Preflight over a pinned declaration: verify the exact required module/connected, trusted versioned factory family, explicit requested policy, and closure without any effect. Keep the smallest compatible table for frozen V1/V2; centralize this in the authority, not independent client-side interpretations. Early preflight is not proof of effective execution.
2. On actual Host assembly/admission, verify the typed native profile and effective limits of the installed budget resource; bind to the original authority/root. For independently evaluated tasks, the independent execution authority installs and enforces required ceiling regardless of candidate claims. Verify the exact native receipt/ledger after execution. A self-reported JSON property or descriptor tag never grants authority.

A normalized evidence projection may identify the versioned contract and the bound implementation, effective scope, limits, enforcement/authority and provenance. Do not place new fields into old serialized releases/snapshots. A future generalized contract mechanism should be justified only after at least a second real native use case; no new distributed service or universal schema layer.

### Layer 3 — Physical runtime evidence

Actual dispatch state and task goal state are different. A transport failure may be definite unsent/rejected, possibly sent with unknown usage, or physically settled with invalid semantic output. Unknown does not become zero, and no uncertain external effect is blindly replayed. Long model reasoning and transport activity are different; recovery window starts after real recoverable failure, with retry-after and exact original receipt preserved. The semantic agent may correct a truncated/invalid tool call given precise evidence and original goal; it cannot pretend the incomplete call executed. Model-switch continuity reuses the canonical context/evidence, not unverified provider-native handles.

Task-tree governance carries original effective caps/ledger authority across child/workflow/resume; capacity slots are separate from cumulative spend. An omitted limit is not an arbitrary default; explicit independent Eval ceilings are intentionally fixed and are not ordinary product defaults. A new release satisfying the same native contract cannot implicitly change original ledger identity, authorization, or accounting at an active continuation. Existing `ExecutionSnapshot::verify_continuation_governance` conservatively retains exact old dependency closure; only explicit validated handoff can change it.

## Acceptance matrix

- V1 old frozen Release exact digest/restore, V2 new exact digest/restore, both satisfy native independent budget contract under equal explicit ceilings.
- Wrong governor→ledger cross-pair, unused/unrequired floor, missing dependency, wrong authority/store, untrusted same-name factory, missing/exceeding one hard cap: reject before physical dispatch.
- Same candidate uses explicit legacy test caps; ordinary new default null/installed recovery window has no fixed small attempt limit; schema generated from canonical declaration must match.
- Scope: direct run, multi-child, DAG, hosted workflow, child adoption and restart with exact parent ledger. New task may compose new compatible implementation; continuing task cannot mint a new budget or merge unrelated ledgers even with same contract.
- Admission/recovery faults: delayed first token, stream disconnect, known rejection, unknown external send, lost acknowledgement, repeated reconciliation, invalid/truncated tool JSON; verify independent physical request count and correct semantic terminal result separately.
- All Runtime storage adapters, Linux/macOS/Windows, actual independent CaseHost and real scripted provider, old and new native protocols; no baseline weakening to get green.
- Normal text path no added model calls or per-turn semantic contract selection; resolved receipt produced at compile/admission, not per token/round. Model freedom unchanged.

## Execution order

1. M3 repair exact legacy/window pairs and schema-generator drift; real topology native tests and three-platform/PG/MySQL CI; merge only exact verified frozen candidate.
2. Native budget contract pilot: consolidate early static extraction and trusted compiled proof, check effective budget/authority via native ports, no candidate privilege; replace duplicate CaseHost/Eval parsing with one authoritative validation result. Add cross-version failures first. No broad factory renaming.
3. Apply the minimal contract boundary to execution recovery/model materialization and scoped evidence where there is an observed need. Context 2.1 uses original reference identity, authorization, read hold and view identity separately from route wire adapters. Keep business/media format semantics heterogeneous.
4. Independent real long-horizon software tasks, not synthetic-only results; verify accuracy, retries, duplicate effects, unknown accounting, user interventions and total latency independently. Do not claim RSI advantage without held-out improvement.



## Additional M3 evidence: accounting semantics are also a contract

After correcting exact governor/ledger pair matching, three of four native topology suites passed; the remaining assertion expected unknown physically dispatched usage to be charged immediately. A separate retained loopback trial provided direct evidence: one physical model request, one `usage_unavailable` protocol failure, zero provider usage events, no external tool write, and no repeat. Native root ledger kept a reservation of exactly 1 model call / 16,384 input / 2,048 output, zero confirmed model spend, zero live operations and children. The original operation row was dispatched, receipt absent, deferred digest present, liveness absent; one `model_accounting_deferred` event held the exact original reserve. Therefore the old assertion conflated a conservative held upper bound with charged usage. Current M3 gate should assert the actual deferred state, not fake charges, plus storage contract denying projected spend beyond explicit cumulative call/token ceilings even when active worker slots are free. The Runtime never reports an unknown external invoice as zero.

This is an additional reason the effective native contract must distinguish **confirmed/charged cost, outstanding reserved exposure, and live execution capacity**. Normalize these states in trusted observation and preserve the original receipt; avoid deriving unknown accounting solely from an aggregate charged field. Independent Eval's terminal/retention proof must fail closed while unresolved obligations remain, irrespective of semantic run completion.

### Minimal accounting observation extension (after M3)

The present `BudgetSummary` already preserves `used`, `reserved`, `active_operations`, and `active_children`; the durable operation has `dispatched`, `receipt`, `deferred_digest`, and liveness. The existing bounded `budget_operation_page` is the right place to expose a versioned, native-derived operation classification (reserved/unsent, dispatched unresolved, deferred unknown, settled; orthogonal receipt certainty and live-worker status) and the original exact reservation/confirmed settlement. The aggregate is not sufficient to prove one operation's physical state. Do not scan all operations on every model turn or compute a separate accounting policy in Eval. A bounded read with explicit completeness/unknown is acceptable for independent verification or on-demand observation. Keep the existing strict terminal gate: unresolved reserves or uncertain effects retain the authority, even when semantic job status is closed. This does not change retry or pricing rules, add default caps, or grant permission to settle original receipts by inference.

### Assembly versus case enforcement

The existing Host registers BudgetResourceFactory and WindowBudgetResourceFactory with the host store and a revision derived from installed resource ceilings. Do not enforce independent Eval by mutating that factory revision or by silently rebuilding a frozen release. Retain the existing static required-floor gate; add a read-only resolved native profile contract to CompiledProgram/Agent and validate at the existing CaseAuthorityAdmission boundary after assembly. The independent execution ceiling is an out-of-band task admission constraint enforced by the trusted runtime ledger, not a change to the candidate's module identity. Verify the effective constraint again after attaching the actual supervised root/floor; an amended or inherited ledger is authoritative, not the original declaration alone. Reuse existing runtime authority and governance ports. For a workflow, check reachable required floors and descendant scope inheritance. Removal of duplicate static checks is admissible only after equivalent typed preflight/admission and independent budget coverage tests prove no bypass.

M3 closure status: exact old/new governor-ledger pairs and negative cross-pair tests passed; all four native topology tests passed (including real retained unknown case); in-memory and SQLite deferral tests passed, including new projections beyond either cap while the old worker slot is free. Python 201 tests ran, 195 passed and six environment-gated skips. Exact frozen candidate 8744950e sent to three-platform/real-database CI; no main merge yet. No external paid model call was involved in these tests.

## Product direction guardrail (2026-12-27)

The user's interaction-principles draft in the primary checkout sets the north star: the person can think freely, keep attention on the current question, and correct or redirect the Agent at any time while authorized work continues in the background. It distinguishes a thought from a task or authorization, attention from work ownership, completion from a need to interrupt, and correction from erasing earlier valid commitments. This informs kernel and Main Agent decisions; **it does not authorize a new interaction runtime, unrelated user interface, or a second Main Agent.** The current work remains core Runtime/Main Agent quality. Reuse existing session-scoped Work identity, committed change cursor, safe-point mailbox, approvals and memory provenance. Context and model intelligence decide relevance and how to coordinate; the kernel enforces exact scopes, receipts, cancellations and continuation without turning every thought into a job or a UI mode.

## First native proof pilot

During normal compilation, record only ephemeral provenance for required resolved governance profiles alongside the actual installed profile association. Derive a read-only proof of finite effective limits, durable case-ledger authority and pinned implementation identity from the assembled program, and validate it in independent CaseAuthorityAdmission against the Host-supplied runtime identity. Do not modify serialized Release/CompilationSnapshot bytes or recreate resources/ledgers; do not treat a factory name, candidate claim or optional profile as proof. Keep exact declaration/pin/factory-family preflight while this proof is verified, and preserve original runtime fence and ledger checks at execution. V1 and V2 can satisfy the same proof, but an unrequired profile, mismatched store, cap relaxation or tampered snapshot is refused. This is admission evidence, not a standalone execution lease, original-effect receipt, or proof that an entire workflow completed.

### Native ledger observation (additive v1)

Keep the existing bounded operation-page query. Its shared native projection
adds ledger_state: reserved_unclaimed, claimed_unsettled,
deferred_unsettled or settled. These are durable ledger transitions, not
provider status predictions. A claim fences dispatch and is not itself a
physical request receipt; a settled ledger may still reflect previously
conservative accounting rather than confirmed provider usage. Keep the
existing transport/usage/accounting fields independently observable.

A deferral digest remains observable after late settlement; pending deferral
still reserves the original cost and has no used receipt. A local heartbeat
deadline is optional evidence from the original tracked worker. Its absence,
expiry, or presence does not prove remote completion, cancellation, or
provider usage. No lease credential or underlying raw proof is exposed.
The legacy split reserve/claim API has no tracked heartbeat; atomic fenced
admission does. This projection does not mutate or reopen the ledger.

### Confirmed discard and Agent-level semantic recovery

A physically completed response that cannot supply an admissible answer
is not a transient transport failure. Native, fully observed local-only
length discards can become an Agent observation after the original ledger
is settled. The original receipt stays failed and immutable; no generated
partial tool call is executed or represented as a tool result. The next
model operation is a new authorized decision, with synthetic feedback
and an atomic checkpoint transition retiring the previous model identity.

The original route/output-limit signature records lack of progress without
a general turn budget. If the same observed limit recurs without a valid
intervening response or changed control, the Agent pauses; an explicit
continuation or changed route can proceed. A healthy response clears this
task-local evidence. Unknown usage, hosted/provider effects, non-durable
authority and unproven custom adapters never qualify. Native capability
is distinct from accounting deferral and independent of provider errors'
arbitrary metadata. Old declarations opt out by default; the official
Main Agent enables this policy without additional user settings.

### Real-model semantic recovery regression, 2026-12-27

The 0.3.13 native release enabled semantic recovery. A distinct paid
regression reused two frozen historical coding tasks and one operations
control; the baseline native release differed only by the disabled Agent
setting. Both arms used DeepSeek-V4.1-Flash-1214, the same original source,
independent verifier and tool/policy configuration, a 262144-token context
setting and 12288 output setting. Read-only memory prevented training
contamination. The exact native documents were compared before admission.

| Arm | Independent business pass | Physical requests | Confirmed tokens | Summed task latency |
| --- | ---: | ---: | ---: | ---: |
| Disabled | 1/3 | 31 | 821967 | 199198 ms |
| Enabled | 1/3 | 28 | 765438 | 186295 ms |

All 59 physical requests settled: 1521429 input and 65976 output tokens.
Every case had exact native/gateway accounting and a conclusive independent
scoring decision. No unresolved usage or remaining process orphans.
Both coding arms failed the same two business contracts (meta startup
role mapping and missing _is_gemini_model); both operations controls passed.
There were zero naturally triggered confirmed output-length discards in
these six runs. The lower request/token counts cannot be causally attributed
to recovery.

This is a historical-task regression, not a new holdout or a demonstrated
general intelligence gain. Deterministic native loopback separately verified
the actual length-discard/recovery mechanism on all three wire protocols,
including lost checkpoint acknowledgments and exact effect accounting.

Private campaign manifest SHA256:
a8a5a454867123220f7db7b69ca50c78226b68e1b76105b4a5e8ada1f3628cce.
Summary SHA256:
f510453b5e5be1b41fefaea8346275550d5a6af70fb94e6e0f249a50bd5dd7c2.
