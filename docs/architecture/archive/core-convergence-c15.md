# C15: shared physical and execution-port implementations

Baseline: C14 main d7bb73a0. This stage removes duplicate implementations,
not authority boundaries, module contracts or model capabilities.

## Physical metadata transactions

Host loader, managed Memory and Sandbox previously independently implemented
the same bounded metadata read, directory initialization, immutable publication
and short cache-lease wait. They now call the existing nofy-fs platform crate.
The caller still owns the path, the bound, the domain diagnosis and admission.

- Exact immutable-content replay, no-follow open, metadata/read limits,
  data flush, atomic replacement, and directory flush retain their order.
  Failure after publication remains distinct from failure before publication.
- The Host and managed Memory retain their original CommitUncertain variants;
  the Sandbox retains its original Unavailable diagnostic. No new limits.
- Catalog lock ownership, the 2s catalog wait and ~180ms cache-use wait are
  the existing distinct behaviors, not a new task timeout.
- Commit, history, memory and network binding retain their domain lease types.
  Their physical owner-process unlock logic is shared. Lock acquired in a
  forked child's inherited descriptor cannot release the parent's lock.
  Cache and execution handoffs that intentionally use an inherited file
  description remain raw file handles; those are not process-local guards.
- The Host retains commit exclusion around catalog transactions; SQL and
  managed admission/retention/placement protocols are unchanged.

Project-store and Eval receipt paths are intentionally not forced through
these wrappers: they differ in ownership checks, commit classification and
strict one-shot publication versus idempotent identical-byte replay.

## Script compile cache and authority boundary

- The optional Rhai tool, scope, and legacy model-protocol executors share
  a bounded compile-cache implementation. Each still owns its own thread-local
  instance, original cache key, engine configuration, and error semantics.
  No cross-engine AST reuse; no compile while a cache borrow is held; compile
  failures do not insert entries. Official native model control stays native.
- RuntimeHandle and its lease-bound FencedRuntimeState share their common
  checkpoint/budget delegation. Only the fenced state forwards its native
  delta checkpoint and capacity-liveness capabilities; the ordinary authority
  retains the former defaults. No additional authority or transaction layer.

## Verification goals

Exact immutable write replay/rejection, no-follow, shared/exclusive leases,
foreign owner release refusal and retained fork ownership; AST identity, LRU,
failure and isolated executor caches; actual SQLite erased authority,
foreign lease rejection and stale write rejection. Keep all previous Host,
Memory, SDK, Runtime, Executor, Module and Sandbox acceptance, including
platform boundaries and native SDK without Rhai. Full cross-platform and
real PostgreSQL/MySQL acceptance remains a separate CI obligation.

The code reduction estimate counts changed source files including new shared
files, excludes integration tests and masks inline cfg(test), comments and
literals with the repository's existing scanner. It is not an AST measurement
of executable tokens. Whole-repository size is dominated by distinct product,
storage, backend, platform and evidence contracts; this does not justify
merging materially different semantics solely to hit a line-count target.

## Local acceptance (WSL, 2026-12-30)

- Updated real daemon, server and CLI binaries, then ran the seven affected
  crates with all features and no-fail-fast: 104 unit/integration/doc test
  suites, 1461 passed, 0 failed, 91 ignored, 0 filtered; exit status 0.
  This includes the new nine-case durable suite, existing fork ownership,
  real Host and Memory acceptance. Ignored external/live fixtures are not
  counted as passed.
- Strict all-workspace/all-target/all-feature Clippy, native SDK independent
  consumer (no Rhai; repository lock versions; three protocols and frozen
  boundary), format, module sync, framework and platform boundaries, and
  lint ratchets passed. The native-only build retains its existing ten
  feature-specific warnings; this is not a whole-product memory claim.
- Across all changed Rust files, raw lines 10015 -> 9931 (net -84, including
  new tests and helpers); scanned production nonblank lines 7430 -> 7199
  (net -231). No production modules or user-facing behavior are deleted.

## Subsequent independent audit

The acceptance above is the original C15 candidate before the independent
swarm audit; it must not be mistaken for the final amended-candidate test
count. See [audit convergence roadmap and witnessed acceptance](audit-convergence-roadmap.md)
for the failure reproduction, corrective authority/cache/FS/task changes,
the descendant control transaction, and the measured exit gates for the
remaining C16/C17/context work.
