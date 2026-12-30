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
