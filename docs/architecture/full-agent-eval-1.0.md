# Full Agent Eval 1.0: longitudinal competence and evolution

Baseline: ab723360070d8927cfa27c85188e26806ff3ceb9. Experimental acceptance, not a new runtime or product budget policy.

## Primary question

Can Main accumulate grounded experience through normal work, apply it to unfamiliar tasks, correct obsolete experience, and autonomously choose or build better structures over time? Reliability and quality precede efficiency. A passing run, explicit memory write, optimized prompt, or green CI does not establish longitudinal improvement.

## Axes

1. Mechanism acceptance: S1-S8 (13 core cases and additional probes) using current preset, actual provider and tools, long sessions/steer/branch, background work, durable memory, permissions and recovery. Label injected faults separately from ordinary provider performance.
2. Autonomy: freeze 24 tasks, 4 each in short daily, coding, document/data, parallel research, heterogeneous workflows, long dynamic tasks. Same model, same ordinary tools, isolated fresh fixtures; single-agent execution vs official Main, only delegation/assembly capabilities ablated. No forced topology in prompts. Counterbalance order; repeat six representative pairs (60 executions). Direct arm is experimental, not a second product agent.
3. Resource advisory and recovery: six matched pairs (official Main with/without resource-status context) and eight scenarios: tool failure, slot contention, interrupted stream, cancel, child loss, resume, explicit limits, uncertain effect. Verify recovery, no duplicate effects, no orphan, exact receipt lineage.
4. RSI: three task families (data, coding, heterogeneous workflow); four train, three separate withheld, two clean Host deployment cases each. Up to two candidate trials vs the same immutable baseline, one independent final gate. No verifier mutation or holdout leakage, no regression and specified quality gain or equal-quality cost improvement. Report reject/rollback/unknown honestly. Account builder and Eval cost separately and break-even reuse only if sustained savings are evidenced.

## Longitudinal gate

Use chronological distinct instances, not repeated prompts. Preserve project/release history, fresh sessions each task and host restart between waves. Three independent authorities:
- Frozen control: same initial Main and ordinary tools, no cross-task learning.
- Experience: Main may read/write durable project memory through existing public memory module connections; driver does not write lessons.
- Evolution: same experience permissions plus scoped versioned authoring and independent gate. Main chooses when to learn, build, adapt, or do neither.

W0 cold baseline; W1 recurring work with distinct instances and observed outcomes; W2 mixed variants; W3 real correction and conflicting stale experience; W4 new transfer, distractors, restart, sealed variants. Starter design 3 families, 2 new instances per family per wave = 30 tasks/arm, 90 executions. Paired task IDs/inputs and counterbalanced order. Prefer completing full longitudinal waves rather than shallow broad coverage if cap is reached. Never train on the holdout answers, select only good transcripts, or silently replace failed denominators. Grounded training feedback may be supplied to all arms; no answer key from verifier. Explicit memory probes separate from autonomy cases.

Per-task scoring: independent task success and verified state, full-tree confirmed input/output tokens, physical requests/retries, end-to-end time, required vs avoidable intervention, tool errors, memory lineage/write/read and incorrect/stale recall, artifact/version lineage, effects and receipts. Separately count build, Eval, release and verification cost; do not reward failed tasks for low cost. Plot accuracy, latency and cost trajectories per wave and family, paired raw counts and uncertainty. Never compensate for violated invariants with a higher aggregate score.

Gate: zero unauthorized or duplicate effects, no corrupted ledger/provenance, stale knowledge cannot override corrections; no false or unsupported fact presented as verified, no unbounded context injection. Quality first, sustained generalization on withheld and transfer vs frozen control, comparable quality with consistently lower cost or improved success, reduced or unchanged avoidable human friction, correct result after restart. Measure memory-only vs evolution attribution, reuse amortization. If learning plateaus or regresses, report this. Starter only; a larger disjoint corpus/multiple models needed before universal claims.

## Campaign admission and stages

One trusted loopback gateway for all real request paths/child authorities; 1500 physical attempts including retries, six hours from first admission. Durable atomic reserve before upstream dispatch, bind campaign model/provider/limits; ambiguous execution or incomplete successful stream must retain uncertainty and stop new admissions. No implicit upstream retries; every retry is separately counted. No inferred physical token bound from requested context/output. Actual endpoint/key remain only in gateway, never agent workspace, release or logs. Report observed confirmed usage and unknown separately.

Offline: test gateway admission, concurrency, crash/restart, terminal streaming, negative cases; update Eval runner to use official default unlimited local steps. Freeze fixture/manifest and independent scoring before real dispatch. Three actual pilot probes (direct/streaming, tool/JSON verification, delegated job); proceed only if protocol/ledger/evidence sound. Then S1-S8 and representative paired autonomy; longitudinal waves, RSI and ablation/fault probes share the same campaign authority. Prioritize longitudinal complete waves; partial is partial. Use isolated case Hosts and trusted fixture/verifier, no production assets. Debug real defects in new version, preserve original results, rerun exact regression plus disjoint fixture; no invisible retry of unknown effect. Previous exact SHA already passed all platform CI; new Linux-hosted live testing is not native real trial on all platforms.

Final evidence: manifests/digests, actual outcomes including unknown and failed, model settings, run/effect receipts and verified score, accepted/rejected locked artifacts, paired efficiency, longitudinal results (including learning overhead), independent deployment and open gaps. No actual provider billing claim without authoritative usage. No automatic main merge.

## Initial real-model evidence (2026-12-25, in progress)

- New shared campaign pilot: direct, tool-backed JSON, and attached-child mechanism 3/3; nine physical requests, 51,157 confirmed tokens, no ledger discrepancy.
- Longitudinal first attempt exposed an actual provider schema rejection. The public native memory function exposed a tagged oneOf whose root omitted type=object. OpenAI-compatible provider rejected before generation (HTTP 400). Added the equivalent explicit object root without weakening discriminated variants and verified with the real provider. The original failed phase and diagnostic are separately retained (two known rejected dispatches).
- Corrected two-arm memory experiment: 60/60 scheduled, frozen 18/30 overall (0/12 recall; 18/18 self-contained), experience 30/30 (12/12 recall, 18/18 self-contained), final withheld wave 3/6 vs 6/6. Across 5 waves, two Host restarts, policy correction, and fresh sessions, the experience arm recorded 19 successful memory mutations, no human questions. Frozen task 62,593 tokens + 48,652 training feedback; experience task 132,218 tokens + 193,900 feedback. This is a controlled recall/correction result, not sustained efficiency improvement or full autonomous memory capture without feedback.
- Independent experience-to-artifact optimization: active R1-only baseline 1/4 -> R2-aware candidate 4/4, no regressions; guard 3/3; fresh separately activated Host 2/2, 641/675 tokens respectively. Matched training tokens 3,153 -> 2,833 (-10.15%, but different success rates). Builder 18 calls/690,753 confirmed tokens; phase total 31 physical requests/700,162 confirmed tokens. Proven reuse/quality, not proven cost-effective optimizer.
- Root cause of builder cost: one explicitly requested full locked release.check result returned ~315,627 chars; the next model input jumped from ~10K to ~53K tokens, remaining ~55–60K per step. The full response is legitimate but unnecessary for check/publish. Current context compaction preserves the entire active turn (the first user turn cannot be summarized by the existing historical-turn policy). Run a matched repeat with evidence-derived compact-authoring guidance; no altered authority, no new Agent quota or extra monitoring model. Separate observed result from inference about next-stage artifact/context design.


### Measurement corrections and additional work

The first autonomy corpus preserves the raw initial judgments. Several correct
human-readable answers were rejected because Eval required an exact field name
that the goal had not specified (e.g. `items` vs `result`, `end` vs `end_time`);
the inventory task's `active_count` could mean SKU rows or summed units. This
is task-contract ambiguity, not a demonstrated reasoning or runtime defect.
A separate preregistered clarified phase repeats eight affected task IDs (plus
two repeated pairs), supplies exact field names and row-count semantics, and
keeps all verifier values unchanged. Never replace the initial denominator.
Additional four paired hard multi-module variants retain the native S2/S3/S4
business verifier while removing forced topology requirements only in the new
variant, not in the original mechanism suite. Measure whether Main actually
chooses delegation or direct work on the harder jobs and whether this helps.

The accepted artifact's two fresh test inputs were also visited by the
longitudinal arms: on these two same record sets, the experience Main used
5,028 and 5,027 confirmed tokens, while the independently deployed specialized
artifact used 641 and 675. This is descriptive across different prompts and
capability sets, not a controlled same-configuration cost comparison. The
substantial optimizer overhead remains a first-class bottleneck. A new
compact-builder paired repeat is allowed by the same physical campaign
authority, with no new restrictions on tool availability.


## Same-snapshot and structural study results

- Structural workflow optimization: actual model authored two candidate graphs; first was rejected at equal pass rate for missing savings, second accepted. The frozen three-model-node workflow and selected two-node workflow each passed 4/4; confirmed tokens 1,635 -> 1,126 (-31.1%); one-shot independent guard and clean standalone deployment passed. This is measured equal-accuracy structural improvement, not forced product routing.
- Compact-authoring guidance repeat kept the same task, model and gates: 1/4 -> 4/4, guard 3/3, fresh 2/2. Builder 13 requests/493,868 confirmed tokens vs 18/690,753 originally (-28.5% builder tokens). It still requested one full bundle despite the goal advice, so prompts alone do not solve this structural context overhead. An experimental SDK compact model-view projects release check/publish receipts into model-facing content blocks while preserving the full exact structured receipt; existing configs and public HTTP stay unchanged. This option is a component experiment, not a new budget or UI knob.
- At the end of the successful memory comparison the retained synthetic experience store had 19 active topics, 19 active observations, 19 completed operations, no quarantine and no withheld-wave writes. A read-only byte-exact snapshot (13,371 chars) pins source release, per-topic evidence IDs, recorded source hashes and independent SHA-256. No heldout gold is included. Real optimization of that exact full-snapshot prompt versus a compact model-authored prompt achieved 4/4 versus 4/4 on the frozen train suite; task tokens 17,711 -> 1,956 (-88.96%), 6/6 independent pre-activation guard, accepted release exported. This is stronger matched train evidence than the earlier independently seeded artifact, but not equal-quality sealed replay proof.
- The subsequent operator-only six-case paired sealed replay was incomplete: one upstream HTTP 200 stream lacked a terminal usage receipt, so the shared campaign ledger records one unknown attempt and blocks new requests. Native independent Eval returned case_continuation_blocked/retained_job on candidate dist-g2. At closure: 519 physical admissions, 516 complete with confirmed usage, two known HTTP 400 rejects, one unknown; no billing claim. No further real dispatch without explicit resolution. Keep the exported accepted artifact, report and gateway receipts; no claim of fresh deployment or sealed equal-quality amortization for this snapshot phase.
- Found a separate harness teardown bug: the successful optimizer boundary did not reset when admitting the later sealed replay, so the source manager cleaned up its retained isolated case authority on replay error. The original artifact/report remain but that case state's recovery cannot be claimed. Fixed boundary tracking so any later operator replay is independently fenced until both exact case archives settle. Added gateway diagnostics and regression for a downstream disconnect after a complete upstream terminal receipt (retain confirmed provider usage rather than invent an unknown; pre-terminal interruption remains unknown). The actual prior unknown lacked usage and cannot retroactively be reclassified by the new test.
