> **Superseded compatibility boundary:** the original C13 measurements below describe a historical migration. Current official Rhai provider execution has been deliberately retired; see [official-provider-retirement.md](official-provider-retirement.md). The frozen release identity and prior evidence are unchanged. Third-party script capabilities remain available.

# C13 — Native official execution, replaceable script modules

## Decision and scope

Language interoperation is a Runtime registry/factory and effect contract,
not an interpreter. Rust, process tools (including Python/Go), HTTP and MCP
dispatch through their registered executors; a Rhai tool is one optional
consumer of the same contract. Validated script modules may themselves be
frozen and published; compilation to Rust is not a condition of maturity.

Do not add QuickJS, a new plugin framework, or a compulsory intermediate
script layer in this stage. Do not change the model's freedom, media
precision, context policy or governance. Do not silently modify existing
immutable releases.

## C13.0 audited baseline

- Direct process-tool dispatch is already native. The external-agent
  example uses the native process factory for its Python tool but still
  uses a scripted model protocol. It cannot prove a wholly native provider.
- The official Chat Completions 0.1.7 package uses `native_codec:
  chat_completions_v1` **and** versioned Rhai source. Both protocol validation
  and Compiled construction compile that source. `event`, `history`,
  `request_messages` and native wire projection use native code; `admit`,
  `request`, `http_error`, `finish` and `native_epoch` still evaluate
  Rhai. Responses/Messages have analogous paths.
- Official compaction `context.programmed` and plan `tool.rhai` are
  distinct modules. Removing the provider evaluator is not a claim that
  the Main preset is interpreter-free.

## Construction order and exit gates

1. C13.1 Chat Completions native control: explicit new versioned native
   protocol selection under the existing resource/model factory. Reuse
   `NativeCodec`, native request/history/stream reducers, json_resilience,
   schema validation, current transport and settlement. No separate
   public provider routing API. Native selection must have no executable
   script source; validated schema may remain a packaged artifact. Old
   source-backed V1 selection still validates its exact source, identity
   and compiles normally. Native construction and each phase must have
   an exhaustive no-AST path (unknown phase fails; no script fallback).
2. Port the existing control semantics, not a reduced protocol subset:
   provider settings, tool/schema admission and exact admission maxima,
   request shape and media projection, structured/strict-tool fallback,
   typed HTTP errors and Retry-After, terminal/refusal/truncation,
   malformed call handling and repair, actual token receipts and native
   epoch certification. Preserve provider-native opaque history and
   exact tool arguments. Do not add hard media/context caps.
3. Differential fixture: replay identical pinned local HTTP inputs to
   scripted V1 and native control. Compare request payloads (including
   JSON vs SSE), complete deltas/terminal records, classified errors,
   tool/effect and usage receipts, failure cases, and request count.
   Assert that native validation, admission, stream and finalization
   never compile/evaluate Rhai. Existing tests must remain; retain old
   frozen, source-backed deployment import and replay. Extend the
   external-agent fixture: unchanged Python tool via direct process
   dispatch, native model, cold restart and exactly one effect. This is
   separate from the Main preset.
4. C13.2 Responses and Messages: share the deterministic common
   admission/finish/fallback logic rather than making three new copies;
   preserve provider-specific fields, hosted-tool rounds and native item
   boundaries. Versioned official packages switch only after parity.
   Old scripted source retained only for legacy compatibility/fixtures,
   not the active official execution path.
5. C13.3 assess compaction and plan independently. Native deterministic
   history/projection traversal must retain the existing model decisions
   and on-demand original evidence. Plan validation/recording is a pure
   native capability. If a script is genuinely a customizable policy,
   keep it an optional module rather than moving model judgment into
   Rust. Do not falsely certify the full Main as script-independent
   until its actual selected modules are tested.
6. C13.4 isolate and evaluate: before/after cold start, RSS, large native
   message and media transfer, streaming and long histories; independent
   multi-domain goal/effect/ledger/cancellation/restart correctness.
   Three platforms and real SQLite/PostgreSQL/MySQL regression;
   no silent identity remapping, no weakening admission, no unmetered
   side effects. Measure active production code + removed redundant
   paths separately from legacy fixture bytes and new tests.

The first gate is demonstrable interpreter-free provider execution,
not replacing Rhai with a fashionable VM. No package activation or push
before the user's stage-level decision.

## C13.1 local evidence — c2af44c1

Chat Completions V2 is an explicit native source declaration. Source-backed
V1 retains its exact script digest; V2 rejects any executable source and
has no AST representation or fallback. Native V2 does not replace the
default package yet. Phase differential plus no-AST negative control
passed; executor lib 50/0 before the extra negative control, both profile
suite lanes 43/0/4 (the alternate fixture selects V2 for the ordinary
Chat model builder; specialized old-codec/other-provider cases remain).
Executor/Host/Server strict all-feature/all-target Clippy passed. Optimized
Host, CLI and process daemon built.

The existing external-agent deterministic loopback fixture passed all six
checks independently with the native provider and legacy provider. Both
loaded bare Host without presets, directly executed unchanged Python,
preserved the same approval across actual SIGKILL/restart with zero
effects before approval and exactly one stamp afterwards, had zero
accounting drift/residual reservations and 13,987 confirmed *fixture*
tokens, independently rejected the defective release and promoted the
corrected one, verified MCP session interoperability, and cleaned up
with zero orphans/zombies. Elapsed 3.240 vs 3.344 seconds respectively;
not a meaningful performance benchmark. No paid provider request occurred.
The source delta is +1,412/-71 lines (including tests/fixture), not a
production-size reduction claim while old compatibility still exists.
Next: factor shared control into the other native providers and activate
one current official package per protocol only after parity.

## C13.2 local evidence — 22981c6f

Responses V2 and Messages V3 share native admission, request control,
fallback and structured-output repair with Chat Completions V2. All three
retain their existing provider-native wire/history reducers and separate
effect authority. The versioned hybrids remain executable; the new source
declarations cannot carry executable Rhai.

- Full phase differential and no-AST checks: 3/3; executor lib 52/52.
- The existing HTTP profile suite: 43 passed, 4 ignored in each lane,
  legacy default and native-control opt-in. Strict Clippy on executor,
  Host and server passed.
- Real Host helper stream replay: nine combinations (three providers,
  original script, frozen hybrid and source-free native); exact unsigned
  tool result, signed/opaque history, streamed deltas and terminal usage
  preserved. The native lane carries only the settings schema.
- Bare physical Host + Python tool + deterministic loopback model:
  all six old/new provider combinations independently 6/6. Chat SSE;
  Responses and Messages JSON on this business fixture (SSE covered by
  the helper replay above). Hard Host kill and cold restart preserved the
  same approval; zero preapproval effects, exactly one final stamp,
  valid CAS, zero ledger vs event drift, no remaining orphans or zombies.
  The loopback token counts are synthetic receipts, not paid-provider
  usage; Responses 13,695 and Messages 14,175 each in both their old
  and native lanes. These are correctness experiments, not inference
  performance claims.
- New candidate provider package versions Chat 0.1.8, Responses 0.1.5,
  Messages 0.1.5, and canonical Main 0.3.18 pin exactly these digests.
  Each provider source manifest and artifact contains only its settings
  schema plus package declarations; scripts remain as compatibility
  fixtures, never the selected official provider. No public push, remote
  release or main merge. Candidate package validation and cross-platform
  regression remain separate gates.

## C13.3 scope: native mechanisms vs userland policy

The current official compaction already has native context sizing,
eligibility/indexing, source selection validation, media reference
projection, receipt authority, independent recovery and original evidence.
The userland indexed policy consumes only index facts for plan, a selected
source for prepare and a typed response for finish; the old unindexed
implementation is not on this default path.

Do not port the obsolete unindexed paths merely to remove an interpreter.
First measure policy invocation separately from Runtime projection, model
sampling, media transfer, checkpoint and evidence recall. If native
indexed policy is justified, implement just the versioned indexed contract
under the existing factory/trait and reuse the same validation, sampling,
and receipt path. Preserve KEEP_ORIGINAL, exact native text, original
source retrieval, manual selection, ordering, and model decisions rather
than turning compression into an inflexible truncation rule. Generic
context.programmed and tool.rhai remain legitimate optional extensions.

The simple update_plan policy is currently an 8-line pure script; it
validates a declarative plan with at most one active item and records a
result through existing Runtime semantics. It does not connect other
languages, and is not a large-payload hot path. Do not create a general
new tool language/VM to replace it; use a compact native implementation
only if this demonstrably removes friction without fragmenting the
factory surface. Rhai is also a compiled dependency (legacy protocol
support); absence of script execution in an active provider is not the
same claim as a script-free binary or fully script-free Main preset.

### C13.2 package regression evidence

The new Main template independently assembled all three providers with the
new codec and schema-only artifact; the full prior Python script suite
passed 213/217, four explicitly skipped. Actual Main fixture used the
new Chat package for 12 complete turns, a hard restart and a final
7,000-frame SSE turn: 13/13, final exactly one physical request, 7,004
model delta events, 0.932 s fixture wall, clean teardown. This is not
a matched throughput comparison or a paid-model inference result.

The initial broader Rust run found one deliberately version-specific
obsolete test expecting the official export to contain
chat_completions.rhai. Kept the export/digest/tamper/real Host prepare
checks and replaced that single old expectation with checks of the
native codec, native source, absent script entries and exact schema-only
artifact. Its entire main_agent suite then passed 8/8. All other tests
that ran were green. Remaining server lifecycle/process-tree suites and
final strict Clippy are tracked separately, as are cross-platform and
real network-store CI.

### C13.3 measured selection failure and fix

The official indexed Rhai selector was fed metadata, not the raw history.
Nevertheless, the nested candidate traversal itself was measurable:
64 complete ranges in Release, 1 MiB: median overall 114.517 ms,
111.065 ms inside the Host code evaluator, 9,671 input bytes. 10 MiB:
63.653 ms overall and 28.467 ms in that evaluator; the context-window
cap makes larger individual ranges result in fewer combinations.
With 256 closed ranges and 1 MiB original history, the exact same
existing Release policy failed at 1,003.916 ms (999.758 ms inside
the evaluator, 36,871 bytes of index input). The original one-second
deadline and negative log are preserved.

Implemented opt-in `native_policy: indexed_compaction_v1` under the
same context.programmed factory and Runtime receipt/validation path.
Native source selection is mutually exclusive with the script field;
the older factory config serializes identically when the new field is
absent. The indexed selector uses a linear sliding candidate window
instead of repeated traversal. It keeps old deterministic tie order,
manual selection, rejected scopes, opaque epoch identity, source
bounds and refusal behavior. Prepare uses canonical JSON evidence
rather than language-specific debug strings and keeps the same semantic
prompt instructions. The advisory size counter explicitly identifies
that new representation. It neither summarizes itself nor changes
model window configuration, original media or evidence recall.

Matched 256-range Release fixture (six repeats per input size):
1 MiB median 7.632 ms, 10 MiB median 54.806 ms; all twelve decisions
completed with zero Host script executions. This is measured context
planning latency, not complete Agent or inference latency. Frozen
script/native deterministic selection differential (16 mixed fixtures)
and original/retained/epoch/tool/refusal phase contracts pass 2/2;
existing foundation suite passed 11/11 with native indexed selection
and 11/11 with original source; factory positive/negative suite 4/4.
No package switch until these results, and end-to-end Main/real-model
evaluation is still a separate gate.

### C13.3 official candidate and C13.4 validation

The local candidate uses context-compaction 0.3.8 and Main 0.3.19,
with a unique canonical Main source template. The selected provider
and indexed compaction packages are source-free, while the tiny
optional update_plan script and custom/legacy script executors remain.
There is no claim that every official module or the executable binary
is script-free. Native compaction is not a second Agent.

All official package synchronization checks, package Python tests,
project source tests (18/18), kernel SDK (17 passed/8 skipped),
benchmark replay (2/2), Main (8/8), and model profiles (43
passed/4 explicitly ignored in native control + native index arm)
passed. The initial Main fixture rebinding failure referenced the
retired 0.3.7 package; it now rebinds the exact package/version pinned
by the current template (not latest). Source-export, original-history
recall, native-exchange retirement, Host reopen, child/task,
governance and approval assertions remain. Strict final Clippy passed.
The earlier full 3-crate pass's sole failing old-source assertion was
corrected and its eight-item suite recovered; the remaining lifecycle
and process-tree tests passed 3/3 and 15/15. Cross-platform and real
network-store CI have not run on the C12/C13 local candidate.

Same release binary, same independent loopback stream workload, three
alternating repeats per provider arm, separately created closed-leaf
Host deployments; B5's existing leaf fixture deliberately excludes
context policies in both arms. The exact final 169,314-byte provider
request digests match across all six runs. Each arm completed all 39
turns, hard restart on every repeat, 7000-frame final stream with
7004 model delta events and one physical request, exact usage and
output, and clean teardown. Stress median wall 628/636 ms
(old/native), Host CPU 790/810 ms, settled RSS 70.83/66.55 MiB.
These are only small local descriptive samples; no claim of an
end-to-end speedup. The independent indexed-policy benchmark is the
strong latency improvement. Initial A/B fixture attempted to patch a
compaction module absent from the deliberately pruned leaf, aborted
without executing work, and was corrected without hiding the failure.

Real inference on the owner's previously authorized DeepSeek
V4.1 Flash endpoint used a private measured gateway cap of 24,
with a synthetic known-answer text fixture (no user files, no external
tool effects). In each arm, two user turns establish prior and
superseding facts, then Host SIGKILL/restart and explicit /compact.
Both old and native full-Main variants completed 3/3 turns, observed
one real context-compaction model receipt, and independently returned
all four exact current/historical seal and amount fields. The old
arm used 4 physical requests / 10,481 confirmed tokens; native 7 /
23,474 confirmed tokens and used the available read-only evidence
tool. All 11 physical requests settled, no residual process.
No evidence of equal or improved model-level efficiency from this
single pair; additional original evidence queries are real work,
not fabricated failures. First fixture config attempt aborted before
any provider dispatch, independently confirmed zero calls, because an
empty child tool allow-list is invalid. Corrected and preserved logs.

Real visual model was attempted twice; both scoped local Qwen4
starts failed *before any inference* at the existing NInfer PLE host
RAM reserve (8 GiB, available 6.86/7.86 GB respectively). A temporary
loopback-only configuration was used, second attempt single
concurrency with the original 262K window/model/precision unchanged;
no original config changes or other user process terminated.
Therefore real visual recall specifically is **not verified** for
this new release. Deterministic native original-media wire and
compaction/restart/recall/length-discard acceptance passed; visual
quality requires real model follow-up when capacity is available.

### Real visual follow-up (completed, supersedes the earlier blocked status)

The exact NInfer local source confirmed the previous failure was the PLE
Host execution budget, distinct from the optional pinned Host context
cache. The third scoped run used the existing Qwen4-35B-A3B NVFP4 artifact
and unchanged 262,144-token window, vision settings and precision;
temporary loopback-only config, one concurrent lane, PLE Disk placement
(10.9 GiB same table), Host context backing disabled (0B). No system/user
configuration was changed. Both old/new lanes used exactly this
configuration, so this is a correctness check, not a normal-resident
performance comparison.

All four actual local visual tests passed. Two-color original-media
fixture: first answer Red, later Blue after compact, old 4 vs native 4
physical model requests; one original image recall in each. Frozen
Seattle public-data chart: first answer 2012-11, later exact source-derived
2126 after compact, old 11 vs native 9 physical model requests; one
original image recall in each. Thus 28 actual local model requests
completed, old and native both preserved correct visual evidence,
without conflating a summary with original media. The model service
stopped at test exit and the original config remains untouched. This
closes the previous real visual acceptance blocker; CI and real
network-store checks remain pending, with no remote publication.
