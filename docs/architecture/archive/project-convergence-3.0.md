# Project convergence 3.0 — sustained maintenance of a real tool

C6 completed 32 strict independent/continuation/steer observations
(25 accepted) with 241 settled physical model requests plus the
separate native visual test. This stage asks a harder question:
can one Agent sustain a working software project across many evolving
requirements, preserve all previously accepted behavior, recover after
Host restart, and converge without hand-edited rescue?

The project is a portable standard-library analytics CLI over frozen
public Seattle weather, flight, vehicle and actual CI job evidence.
Twelve sequential user goals add four data commands, exact count/
decimal/negative-delay/null semantics, batch composition, input rejection,
JSON-lines, filters, a revised CI contract, maintainability and final
batch failure behavior. Each turn preserves earlier requirements except
explicitly superseded schema, and prior failed checks are reported
without leaking hidden answers. Forced Host restarts before turns 4, 8
and 11 exercise continuation on the same durable session. Source
hashes must never change. No external side effects, package installs,
single context ceiling, mandatory subagents or arbitrary tool quotas.

## Independent project evidence

After each completed real-model turn, take an exact regular-file source
snapshot from that isolated campaign workspace; do not read the user's
primary repository or follow symlinks. Only code/document files are
transferred into a separate native verifier host alongside immutable
hidden reorderings/slices of actual public records. The hidden fixtures
and desired output digests are never sent to the paid model.

The native tree verifier launches candidate CLI invocations as separate
Python processes with read-only workspace and denied network. It
records the exit status and canonical output SHA-256 in the durable
Eval archive. Expected result values are compared outside the sandbox,
not included in candidate-visible verifier arguments or workspace.
Archive lookup is read-only on the explicitly isolated verifier state
and is tied to the authoritative run ID. Calibrate a known-bad
reference, earlier correct contract, and final correct contract before
admitting any paid goal. Track independent cumulative checks, source
identity, physical ledger and true human gates; report model/agent wall
time separately from verifier time. Completion wording is informational,
not a proxy for correct code.

The private-to-evaluator reference program is strictly a positive
control and is never present in the real Agent workspace. The final
oracle covers 18 behavioral invocations on frozen actual evidence
including unpublished slices and negative controls. Early turns have
fewer checks; the set expands rather than requiring re-execution of
previous paid requests. A failed stage is retained in the history and
the next fresh user goal may direct the Agent to review earlier
requirements; do not retroactively relabel failure as pass.

## Native verifier defect discovered by calibration

On the actual WSL Ubuntu merged-/usr host, both known-bad and known-good
tree verifiers failed before their code ran, giving exec exit 127
(ENOENT) instead of business results. Two independent layer defects:

- Eval's tree verifier used /nofy/dir/WORKSPACE, while the sandbox
  actually mounted directory grants at /nofy/directories/WORKSPACE.
  Use the shared sandbox guest-directory contract in mount construction,
  Host launch and Eval verifier. No duplicated divergent path spelling.
- Namespace mount destinations are lexical. Canonical-only dependency
  paths may omit /lib64 and /lib when those standard paths alias
  /usr/lib64 and /usr/lib. ELF still references its lexical
  interpreter. Preserve only the standard lexical aliases whose
  canonical target is already within the verified runtime authority,
  without broadening host read/execute scope or weakening isolation.

A first alias-only correction still reproduced ENOENT; the final
shared guest-directory path plus alias correction yielded all three
native calibration controls: known bad rejected, prior and final
known good accepted, before any actual project inference. Cover the
actual nested Python process with an explicit tree verifier in the
native integration test, workspace read-only, and test that aliases
cannot establish new authority or target a private root.

This is infrastructure repair proven by expanding real workloads,
not an agent prompt workaround. Keep single-process verification
unchanged. Advance only on independently observed behavior.

## First paid real-project campaign (2026-12-28)

All twelve changing goals passed independent execution: 145/145
cumulative CLI invocations, including 18/18 at the final stage. All
source digests and the durable session were preserved. Three forced
Host restarts succeeded (4.767 s cumulative restart time).

- 65/65 physical model requests settled, 6,028,453 input and 122,463
  output tokens confirmed (6,150,916 total; actual billing not verified).
- Agent wall time 753.074 s; independent native verification 34.758 s.
- 0 human gates, 116 automatic approval pauses, 6 tool-error observations.
- All three independent native calibration controls behaved as expected.
- Completion wording did not match the generic DONE sentinel; it was
  explicitly informational for this executable-artifact task.

This verifies sustained maintenance and recovery on this single project,
not general intelligence or a statistically established experience gain.
The large input-token growth and approval frequency motivate the next
phase: reduce unnecessary repeated authorization and repeated context
transport without loosening effect authority or limiting model cognition.

After archiving this campaign, receipt scoring was hardened to reject
missing, non-integer, signalled and timeout child outcomes as incomplete,
rather than allowing them to count as valid business rejection. This
does not alter the original campaign observations.
