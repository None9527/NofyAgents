# C11 — Real work and measured friction

Status: execution started, not a new architecture or a result claim.
Baseline: C10 main ab42ced4; local test-only 8cbe769a has Windows/Linux
full-suite and database verification, with three cancelled Mac jobs
outstanding. Keep the latter as a separate verification obligation.
No changes to Main Agent topology, production cognition, authorization,
reclamation policy, or context capacity for this stage.

## Decision and acceptance order

The goal is lower total human/system friction at the same or better
independently verified goal quality. Token spend alone is not the goal.
A model with long healthy reasoning is not a stalled transport.
A paid model failure or unverified receipt is not an intelligence score.

| Milestone | Work | Exit evidence |
|---|---|---|
| C11.0 | Freeze existing binaries and profile repeatable transport/workflow controls | Separate model-free delay/CPU/RSS/IO, cold history materialization, hot append, and client polling; preserve all original receipts and outputs |
| C11.1 | Fresh realistic longitudinal workload across independent domains | Source-pinned, known-good/known-bad independent oracle controls; actual code/data/document/ops/image work, evolving goal and verifiable artifacts; one or more hard Host restarts |
| C11.2 | Diagnose observed failures and optimize only demonstrated hotspots | Matched control and candidate under same model/tools/permissions/task evidence; independent acceptance no worse; measure p50/p95 and scope-specific cost, not just average token count |
| C11.3 | Convergence | Repeat fresh holdout chains, fault injection and native three-platform/three-database CI; report exclusions, negative results and limitations |

### C11.0 controlled diagnostic

Reuse the real CLI/Host and native Chat Completions path from
run-b5-stream-profile.py. A local deterministic simulated provider emits
0 or 7,000 reasoning frames with a fixed terminal answer and declared
usage; compare empty vs 12-turn seeded history with 14 KB per turn,
three independent repeat blocks. Run additional same long-history arms
with a hard restart before the measured turn. All numbers are test
dimensions, not limits on real model context or source media.

- Exact wire byte counts and content digests are retained. Fake provider
  usage is labeled as synthetic, never billed/real-model token metrics.
- Measure client send/admission, provider ingress/read/decode/send,
  observed settled state, and subsequent event collection separately.
- Host and client /proc observations are separately recorded; cumulative
  high-water RSS is not per-turn peak, unavailable counters are null.
  Event timestamps are not storage fsync or subscriber arrival times.
- Verify exactly one observed request for measured turns, ordered
  reasoning, terminal answer, usage, zero leaks; a failed fixture remains
  a failed observation instead of being removed from the aggregate.
- For archive scaling use actual native incremental history and public
  full-read profiles independently at 1/10/100 MiB (fixed 1 KiB tail);
  these sizes need not fit a provider window. Do not equate on-wire
  context bytes with archived evidence bytes.
- If measurements implicate event persistence or materialization,
  instrument only the evidence-supported boundary before optimizing.
  Do not infer a bottleneck from whole-process RSS or client polling.

### C11.1 actual work

Use existing real_long_horizon / project_convergence independent native
verifier primitives; do not re-label previously seen exercises as holdouts.
Design four distinct goal chains with frozen inputs, sources and oracles:
public document/data evidence with superseding corrections, multi-file
software repair with independent behavior tests, operations diagnosis
with real CI evidence and exact status classification, and multimodal
analysis using original images plus source-linked artifacts. Hold an
unknown or conflicting source as unknown and allow the Agent to request
original evidence rather than forcing an answer. An in-flight steer,
same-session continuation, hard restart at a verified durable boundary,
and model-route crossover are explicit conditions; record which each
chain covers. Verifier cannot see candidate rationale and candidate
cannot see hidden checks or reference outputs. Keep experiment
observation time and authorized costs separate from runtime limits.

Compare quality and wall time including tool waits, repeated calls,
execution rounds, errors/recovery, actual human gates and context
traffic; report inference and host time independently where measured.
Collect real authoritative usage and unknown-effect states. Use
controlled replay for engineering comparison and fresh live tasks for
intelligence assessment; stochastic repeated real trials are not exact
matched latency. Do not learn from unverified solutions. Only consider
RSI if a recurring work pattern demonstrates transfer opportunities.


## First execution (2026-12-29, WSL release baseline)

The replay matrix used the release binaries built from 8cbe769a and the
native leaf project; it measures the Host/protocol data path, not the
official Main Agent's semantic intelligence. All 18 measured arms
(three observations per cell), including six hard restarts, passed
ordered output/usage and cleanup checks; paired request digests were
identical within each history size including restart.

| History | Reasoning frames | Restart | Median send→observed settle | Max of 3 (descriptive p95) | Event collection after settle |
|---|---:|---|---:|---:|---:|
| empty | 0 | no | 79 ms | 80 ms | 1.99 ms |
| empty | 7000 | no | 661 ms | 680 ms | 326.79 ms |
| 12 turns | 0 | no | 72 ms | 72 ms | 1.96 ms |
| 12 turns | 7000 | no | 653 ms | 682 ms | 326.01 ms |
| 12 turns | 0 | yes | 89 ms | 92 ms | 1.99 ms |
| 12 turns | 7000 | yes | 664 ms | 701 ms | 325.77 ms |

The 12-turn wire request was 169,314 bytes versus 568 bytes. Native
Host CPU median for 7,000 frames was 840–860 ms across the worker
threads; provider-send completion to observed settlement ~578–582 ms.
Do not equate this latter measurement with disk flush time. The post-
settlement collector is primarily an observer cost; it is not part of
the original turn's settlement latency. /proc IO counters were not
available in these runs. Fake provider usage is not a billing estimate.

With schema v6 reclamation enabled in the isolated native fixture,
three runs at each archive size (fixed 1 KiB tail) independently
verified complete history after load/reopen. Median of each run's
hot write p95 was 137 / 224 / 236 microseconds for 1 / 10 / 100 MiB;
warm full logical load 2.579 / 15.468 / 160.617 ms; reopened full load
2.019 / 15.385 / 145.444 ms. Root size was 1579 bytes in all cases.
Explicit full materialization remains proportional to bytes. Reopen
does not evict OS page cache. There is no evidence here to rewrite the
native hot persistence path. Measure real materialization frequency
before introducing another abstraction.

Host resident memory is already high *before* a large event stream:
the full authoring fixture at initial listen was about 377 MiB RSS,
including ~344 MiB anonymous pages; without authoring registries it
was ~287 MiB RSS and ~255 MiB anonymous (three pairs). After project
creation and release publish it was ~422 MiB RSS; the short settled
baseline was ~435 MiB. This isolates ~90 MiB to enabling authoring
registries, but does not yet distinguish live allocation from allocator
retention. Do not reduce thread stacks, trim model context, or implement
global allocator changes based on this observation.

### First actual Main Agent chain: CI operations evidence

Fresh evidence from C10 candidate, the main failure and the test-only
repair candidate was frozen from six actual GitHub workflow job lists
and three exact Windows log excerpts (51 jobs). Source snapshot SHA256:
eb968663cf19067385a87daaa43970e1804d354a6fbd0199c3f28a0f1cbcfb84.
Each phase exposed only its current sources. The same Agent session
produced two separate release-triage JSON artifacts, hard restarting
Host before phase 2 (334 ms). Both matched independent exact oracles,
source and prior artifact hashes stayed unchanged. Nine physical model
requests all settled, 107,892 input + 6,042 output tokens; total model-
task wall 65.661 s, no accounting error, no remaining owned processes
or zombies (one isolated resident helper shut down during cleanup).
The generic DONE prose sentinel did not match; artifact acceptance is
decisive for this goal type, not completion wording. No billing
verification or RSI gain is claimed. This single real operations chain
does not establish broader domain generalization.

### Second actual Main Agent chain: historical public data

Frozen vega-datasets stocks.csv (SHA256 f9953ac6693e587476b4ebf2f0b00d9bb95371ca8c39da4cc6155077b3e417cd,
revision d6242eb1a61366ad9a1ff8ad6b7a50680bf3d171) was used for new
annual coverage/return and common-date window/ranking requirements.
The 20 annual rows include actual incomplete series; the second artifact
contains five symbols with identical common start/end dates. Exact cents,
basis-point rounding, missing months, ordering and no-source-mutation
checks passed independently in both phases. A hard Host restart before
phase 2 took 334 ms, the same session and previous artifact were preserved.

| Chain | Accepted | Physical requests settled | Confirmed tokens | Task wall | Human gates | Automatic approval pauses | Tool errors |
|---|---:|---:|---:|---:|---:|---:|---:|
| CI operations | 2/2 | 9/9 | 113,934 | 65.661 s | 0 | 5 | 0 |
| historical data | 2/2 | 16/16 | 391,502 | 70.171 s | 0 | 9 | 0 |

Both used the same official Main Agent and authorized paid model, with
no manual rescue, fake model replies, duplicate physical receipts or
budget-accounting errors. Earlier inputs are preserved. Each campaign
reported zero remaining orphans and zombies after isolated helper
cleanup; neither proves autonomous process-termination behavior outside
the exercised cases. These are two independent goal chains; neither
is a large statistical sample, a cross-model test, or RSI evidence.

### Startup attribution: isolate the resource before changing policy

Three native release diagnostic runs per ServerBuilder configuration,
holding the Host and its router alive, reproduced the full/empty
difference. Median allocated bytes reported by glibc after router build
(excludes other possible mappings):

- fresh runtime 0.14 MiB, native registry ready 155.51 MiB;
- bare Host or preset-only Host 252.38 MiB;
- modules-only or full Host 341.26 MiB.
- diagnostic malloc_trim(0) changed full RSS only ~0.39 MiB while
  the objects remained alive. Module source tree on disk is ~592 KiB,
  therefore raw module size cannot explain ~89 MiB additional heap.

The 32-validator control contradicts a simple "32 cached validators
each costs many MiB" theory: 32 minimal compiled validators reported
~11.60 MiB allocated total, dropping them freed only ~0.05 MiB after
initial global initialization. Compiling and holding 32 original native
descriptor schemas after native registry initialization added ~0.64
MiB of allocator-reported live bytes; dropping them returned it near
baseline. Do not shrink the existing cache or apply global trim based
on this data. Next attribution must isolate actual native factory
initialization/registration categories and module repository validation,
including any shared per-process initialization, before selecting a fix.

Current stage is measurement/real workload expansion only. Software
repair and multimodal chains, in-flight steer, and model crossover
remain outstanding. No production optimization has been claimed.

## C11.1 continuation: real route switch and software calibration

The same pinned real CI snapshot was reused for **different evidence
comparison contracts**, not claimed as a fresh unseen corpus. A
three-goal official Main Agent chain explicitly pinned paid cloud
release A, local Qwen4-35B-A3B release B, then A again; two actual
SIGKILL Host restarts before B and the final A took 334 / 385 ms.
During B the independently observed gateway ledger recorded an admitted
physical request; only then was a correction sent to compare the
candidate baseline rather than main. Its HTTP receipt succeeded and
one steer event was observed in the run. The superseded output was
absent, all three independent artifacts matched exactly, source and
prior artifacts remained byte-identical and the session ID was stable.

16/16 physical requests settled and all matched native confirmed usage:
11 cloud (232,971 input / 6,782 output), five local (118,753 input /
3,115 output). No human gate, tool error or accounting mismatch; total
task wall 58.535 s (overlapped with an independent real software run
and the start of test compilation, not a controlled latency benchmark).
This is real provider crossover and live goal correction, not merely a
synthetic stream. There is no evidence here for an automatic switching
policy or an RSI improvement.

The new AFlow software task was frozen on historical parent
5085e385d4c754022415f3d890b6f7ee4f8527e7 and reference
1877460379024daeb5964848887f9ad1d84ef0c0. It requires repairing the
Programmer pool protocol (reuse, timeout response, broken pool recovery)
and adding the original project sanitizer module with AST dependency
reachability behavior. First native tree preflight rejected both
parent and reference: allowed process-tree execution correctly denied
Python asyncio socketpair under network-denied sandbox. No model was
called and no isolation exception was introduced. That negative result
is retained. A revised deterministic executor-protocol double executes
the actual candidate's class methods without network/socketpair, and
executes actual sanitizer behavior. Native isolated parent rejected
specifically with POOL_NOT_REUSED; reference passed. This calibrates
the scoped historical software behavior, **not** OS process
termination or unrestricted asyncio. Paid repair was admitted once
after this calibration, with no hidden source/reference/verifier
placed in the candidate workspace.

### Independent acceptance and software postmortem

The software run settled all 41 paid physical requests (2,815,823 input
and 109,080 output tokens), 719.661 seconds wall time, 57 tools and
12 tool errors. Forty-five automatic authorization pauses did not
require a human. The original independent verdict remains rejected:
the verifier extracted the candidate class without its newly added
standard-library threading import. Rather than replay the paid run,
the exact successful write receipts were reconstructed and their
before/after SHA-256 and lengths verified. The revised whole-module
oracle was independently calibrated on the original defective parent,
upstream fix and reconstructed candidate, with 4/4 expected outcomes.
This establishes scoped offline behavioral correctness for the
receipt-reconstructed source, not an assertion about a final archived
filesystem snapshot or actual child-process termination. The original
failed verdict and all negative preflights remain intact. There were
11 distinct tool-failure argument sets and no exact failed-argument
repeat. The run exposed expensive trial-and-error around native
environment capabilities and local verification, not evidence for a
fixed model-call or context cap.

### Real original-image continuity

The native SDK leaf route received an actual 555,317-byte AFlow
performance chart (source commit 3f457218fc716093fe53f6df8a5d5e6379d66346,
SHA-256 78c9ef3ffc8d93ae87941852425aa6d75f3ac74488728460b978a4fb96f5e4dc)
in each of two local Qwen4 calls, separated by graceful Host rebuild
and store reopen. Exact independent semantic artifacts passed 2/2;
the original reference remained present and the checkpoint contained
no Base64. The relay observed the entire original exactly once per
request, HTTP 200, 5,152 provider-reported tokens total, provider
566/705 ms and whole-turn 646/840 ms. This is the native SDK path,
not a claim about automatic Main Agent image selection or physical
ledger reconciliation.

### Startup allocated-memory attribution

Three independent native-factory diagnostics attributed approximately
155 MiB of allocator-reported live allocations to factory registration;
constructing the factories before registration was negligible. The
largest individual increments included session policy (~44 MiB),
HTTP-connected tools (~18 MiB), skills tools (~18 MiB), context skills
(~16 MiB) and model connection (~15 MiB). Dropping the registry and
registering 40 distinct lightweight schemas to rotate the existing
32-entry validator cache retained nearly all allocations
(162,498,768 -> 161,954,032 measured bytes after rotation, ~0.52 MiB).
This rules out cache entries alone as the dominant allocation source.

An isolated Linux release test with jemalloc sampled retained
allocations and symbolized executable stack frames. Of 1,196 sampled
allocation counts with executable frames, 1,187 include
jsonschema::validator_for/Nofy schema compilation, 1,189 include
build_validator, 1,193 include recursive compiler::compile and 1,173
include native registry registration. This is strong attribution to
the dependency's recursive metaschema construction path, not a
byte-exact allocation census or proof that every allocation is leaked.
A similar upstream recursive validator leak is documented by the
maintainer in [issue #1125](https://github.com/Stranger6667/jsonschema/issues/1125)
and [0.46.3 release](https://github.com/Stranger6667/jsonschema/releases/tag/rust-v0.46.3).
Compare candidate versions and their actual validation semantics before
changing the workspace dependency. Do not lower context budgets,
turn limits or cache capacity to mask retained allocator objects.

### Dependency version control

Reproduce the isolated Linux/glibc control with
`python3 scripts/run-c11-schema-probe.py --output .nofy-local/c11-schema-probe`.
It uses two pinned no-default-feature validators in independent fresh
processes compiled into the same release executable. Four actual module
parameter schemas and 80 synthetic recursive schemas are compiled and
dropped while eight original fixed positive/negative JSON values are
checked per schema. The reproducible script extends this to fourteen
values with valid/invalid embedding dimensions/purpose and model
parameters (stream, output tokens, temperature). This limited control compares the validation decision vector
(not every JSON Schema standard case or textual error string).

The three initial runs retained approximately 48.823 MiB for 0.30.0
versus 0.749 MiB for 0.58.6; times ~31–32 ms versus ~2.2–2.5 ms.
All decision vectors agreed in all three runs, and a second
independent reproduction agreed. The expanded fixture also agreed on
all 1,176 decisions per repeat in three further runs, including a
positive value for every real module schema. This is dependency-level evidence,
not the complete Host's RSS. The candidate upgrades the shared
workspace dependency and preserves the existing offline reference
policy, cache bounds, error location and redacted client error mapping.
The new Runtime regression explicitly exercises recursive local
references, malformed schemas, unresolved local refs and nested
error pointers. All-target/all-feature workspace check succeeded;
the targeted Runtime Schema contract suite passed 2/2. Full native
Host memory A/B and end-to-end regression are still required.

Actual native registry matched-control result: 3/3 old and 3/3 new
fresh release test processes ran the same factory registration/drop
and 40-distinct-schema cache rotation workload. Allocator live heap
at registry ready fell from 155.410 MiB to 1.636 MiB (~98.95%); after
dropping the registry and rotating cache, 154.451 MiB fell to
0.856 MiB (~99.45%). Factory construction before registration remained
0.075 MiB. This directly confirms the dependency attribution on the
actual native registry, not just the isolated synthetic probe.

### Software task latency attribution (no additional paid requests)

The 29,740-event native trace contained 41 model start/usage pairs,
57 matched tool start/completion pairs and one extra tool error
completion without a tool start. On its 717.574 s event span,
model-start-to-usage intervals occupied 706.906 s (98.51%),
tool-start-to-completion intervals only 4.328 s, and the remaining
unattributed portion 6.340 s after interval union. These are host
event intervals, not provider-only compute or exact approval latency.
The independent physical gateway ledger likewise recorded 41 HTTP
200 completed receipts with 705.602 s cumulative admitted-to-completed
time (98.05% of 719.661 s end-to-end run wall). The 45 automatic
authorization pauses are not equivalent to 45 human approvals or
the primary time cost in this case.

Input grew from 6,785 to 109,720 tokens (median 79,454), no compaction
occurred. Requests 14 and 15 alone accounted for roughly 306 s of
gateway time: the former recorded 32,768 output tokens and a settled
physical receipt but native stop reason failed / stream_interrupted;
the next actual model request proceeded. The data establish the
physical/semantic distinction, not the exact upstream cause of
interruption. A fixed turn or output limit would neither establish
better task quality nor address this interaction pattern. The
appropriate next intelligence/friction question is how to preserve
and retrieve relevant evidence while reducing unnecessary repeated
model reasoning and improving actionable environment/verification
feedback. This episode does not justify more execution-engine
optimization or weakening process isolation.

Complete native Host startup A/B now passed all 12 isolated fresh
release-process runs (three per version per configuration), same
fixtures and Runtime/ServerBuilder configuration. Router-ready
median (glibc live heap, process RSS, elapsed from runtime initialization):

| Host configuration | 0.30.0 → 0.58.6 allocated MiB | RSS MiB | elapsed ms |
| --- | ---: | ---: | ---: |
| Bare | 252.375 → 5.686 | 282.180 → 35.879 | 204.115 → 17.296 |
| Full (module directory + presets) | 341.261 → 5.744 | 372.328 → 38.602 | 273.507 → 24.709 |

Full Host router-ready RSS falls ~89.6%, reported live heap ~98.3%,
startup elapsed ~91.0%. No schema cache reduction, model policy,
resource budgets or feature removal is involved. These are
diagnostic startup measurements in native WSL release processes,
not full-load inference RSS or cross-platform CI results. Full
all-feature regression remains ongoing.

### Local convergence gate

The complete WSL release all-feature regression of Runtime, Client,
Project, Host and Server finished successfully in the original
invocation, exit 0: **84 reported suites, 1,126 passed, zero failed,
94 ignored** (including explicit live/environment-dependent tests).
The compiler finished in 17m 15s. The same compiled Host HTTP test
executable then ran the explicitly ignored local Qwen4 original-image
chart regression: one Rust test passed, two independent business
artifacts matched the frozen oracle, and both provider calls
returned HTTP 200. Each request transferred the byte-identical
original JPEG once, the same session preserved the original reference
after Host reopen, and neither checkpoint held Base64.
Provider-reported total tokens were 5,147 (4,460 input tokens cached);
turn latency 545/748 ms cannot be compared fairly to the cold
pre-upgrade runs because provider caching differed.

These results establish local production code-path compatibility
and a measured startup fix, not Windows/macOS CI approval or a
universal Agent intelligence gain. Cross-platform/full storage CI
remains the subsequent release gate. No arbitrary constraints were
added to media, model, context or tool execution, and no paid
software case was rerun. The original software rejection and later
receipt-reconstructed diagnostic remain separately recorded.

### Cross-platform release-gate correction

The first GitHub verification of ba7b295e exposed one genuine
release-gate issue: tests and L1–L4 replay passed, but
`verify-platform-welds.py` rejected Linux/GNU-only diagnostic
instrumentation and direct glibc calls in Host/Server. This was
a platform-boundary violation in the performance probes, not a
failure in the Schema upgrade or a reason to relax the architectural
gate. Two independent macOS jobs also had no steps or logs after
runner cancellation; that is not evidence of a code error.

The diagnostic process counters, resident memory readings and
explicit experimental allocator trim now live behind the existing
`nofy-tty-utils::diagnostics` platform layer, enabled via dev
dependencies. Host/Server tests request those capabilities rather
than compile away on non-Linux systems. Unavailable counters report
an explicit unsupported error and tests emit a visible skip. The
original measurement semantics and evidence are retained; no
production Host registration policy, limits, model behavior,
dependency whitelist or platform baseline was changed.

Local correction verification: all-target/all-feature workspace check,
strict workspace Clippy, framework dependency boundaries, lint ratchets
and platform weld ratchets passed. Four explicit diagnostic test
cases (platform capability, registry, isolated Host, isolated Schema)
passed, using the debug test profile to verify measurement availability
and semantics; these are not replacements for the original release A/B
performance figures. Cross-platform CI on the correction itself is
the next independent release gate.
