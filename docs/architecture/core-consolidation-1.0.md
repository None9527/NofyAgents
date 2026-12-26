# Nofy Core Consolidation 1.0

2026-12-26. Scope: Runtime/Host, model executors, storage, official Main Agent. Preserve heterogeneous extensibility, native evidence, immutable releases and independent receipts. No UI expansion, second Main Agent, or mandatory cognitive policy.

## C0. Freeze and verification

Preserve current worktree separately from primary checkout. Separate atomic implementation/package changes, independent research/eval tooling, and documentation. Runtime changes share ABI, state invariants and immutable module/preset digests; do not create non-buildable historical intermediate commits just for cosmetic separation. Smaller independently testable changes going forward. Remove private endpoint constants from replay tools; require explicit authorized target matching credential environment. CI candidate only; exact revision Linux/macOS/Windows and SQLite/PostgreSQL/MySQL acceptance before main promotion. Preserve failures and no unknown-effect replay.

## C1. Inventory, boundaries and profile

Count production vs test/fixture, per-crate dependency edges, public contracts, active/compatibility implementations, hot-path allocations/copies and checkpoint commit/read/verify spans. Distinguish provider latency, adapter, storage, and model reasoning. Reproduce with small and large exact-wire fixtures for Chat Completions, Responses, Messages: 32K/128K/262K and future 512K/1M-equivalent synthetic inputs, rich native blocks, bursts of SSE, retry, cancellation. Measure wall time, RSS, throughput, serialized bytes. Synthetic window does not imply provider capability. Exit: dominant costs and ownership/invariants evidenced; no speculative new cache.

## C2. Protocol data plane

One model executor and authoritative dispatch/settlement. Minimal protocol codec contract for request projection, incremental event reduction, native response state; native ownership, typed bounded output, explicit state ownership. Official codecs at executor boundary, not provider-specific logic in Runtime/Host. Rhai remains an explicit extension implementation; package selects codec, frozen releases keep identities. Share native pure JSON/stream primitives; no duplicate dispatch, logical ledger, hidden routing, or semantic filtering. Retire superseded mechanisms only after parity and compatibility. Resource protection accounts real bytes/objects/resident pressure, not arbitrary context ceilings. Exit: exact wire/digest and response/event/opaque-reasoning parity across all three protocols, retries, usage/unknown/cancel; custom extension, old release import, no extra calls on simple work, measured significant local overhead improvement.

## C3. Durable state plane

Log and original evidence authoritative. Working context, historical evidence and learned experience remain distinct projections. Measure before storage design. Use content-addressed immutable segments only where eliminating proven repeated full copies/revalidation. Incremental manifest order/source lineage; unified current+archive discovery with accurate coverage, stable cursors and raw recovery. No forced relevance model. Transactional append/CAS, exact recovery, release isolation and GC ownership. Exit: parity SQLite/PostgreSQL/MySQL, fault injection at commit/restart and migration, missing/corrupt source fails closed, measurable bounded storage/validation growth under matched tasks. Do not promise constant provider latency.

## C4. Real-task intelligence and productive RSI

Freeze further automatic executable generation investment absent repeated-use benefit and independent truth/effect oracle. Keep registration, verified publication and rollback. Strategy text/Skill, workflow and executable module are alternative representations; choose adequate form based on goals and evidence, not a hard-coded benchmark router. Frozen real codebase revisions (disjoint training/holdouts), complex multisource research/data, operations and vertical workflows; isolated credentials and workspaces. Include multi-file edits, compile/test failure, changed requirements, real Host kill/restart and cross-model continuation. Same model/tools/conditions for paired baseline/candidate; independent oracle plus original trace. Measure correctness, latency, repeated work, calls, interventions, recovery and amortized experience separately. Synthetic seal remains a regression, not broad intelligence proof. Exit: simpler core, no hard invariant regression and meaningful total task friction improvement. No automatic main promotion.

### C2 measured native codec candidate (2026-12-26)

Candidate `main-agent@0.3.10` explicitly selects versioned native Chat Completions, Responses, and Messages adapters. The old frozen resources without a native codec still use their original script. The public execution/dispatch, credential authority and receipt/settlement path are shared. Native request history projection preserves the exact body: independent batches for Chat and Responses; role grouping, system collection and cache markers only after the full Messages projection. The control script retains admission, finish, retries and hosted continuation with a small append-only request shell. Exact source binding prevents mismatched codec/source activation.

Offline loopback comparison (same 24 filler inputs, 7,000 reasoning events at the first and final turn, same provider bodies and exact usage; no paid inference):

| Input | C1 script baseline wall | C2 native wall |
|---|---:|---:|
| 569 B, first (14k fixture) | 7.231 s | 2.128 s |
| 387,178 B, final | 7.261 s | 2.223 s |
| 569 B, first (28k fixture) | 7.244 s | 2.126 s |
| 723,202 B, final | 7.510 s | 2.352 s |

52/52 turns completed, each stress turn had one physical request, exact usage, 7,000 ordered reasoning events plus exact text, no residual processes. Maximum RSS of the **whole profiled command** was 506,732 / 526,600 KiB, versus 513,272 / 528,172 KiB baseline; this is not an isolated codec memory claim. An in-process 7,003-frame fixture measured ~5.46 s to 101 ms for reducer + finish only, not end-to-end. All 10 native contract tests (including provider failure/cancellation), 13 Host model program tests, executor/project regression suites and 185/191 runnable Python tests passed locally (6 skipped); fmt, boundaries/lint ratchets, generated preset and public SDK contract passed. Three-platform candidate CI remains a separate gate. This is a deterministic transport and runtime test, not a claim of model intelligence or generalized paid model speedup.
