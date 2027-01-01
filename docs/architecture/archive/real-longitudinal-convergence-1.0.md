# Real longitudinal convergence and experience transfer (C5)

## Goal and frozen baseline

The single official Main Agent stays free to choose direct work, delegation,
parallelism and workflow execution. C5 tests whether evidence-backed, conditional
experience reduces repeated failures or intervention after task boundaries while
preserving independent task quality and exact physical receipts. It does not
impose another planning layer, fixed child budgets, context ceiling, or mandatory
learning call. Cost, time and model rounds are secondary to real goal quality.

Baseline is main `d080cc770eac773d9691e263082140522e3d2fe6`, with both main-triggered
CI workflows 51961321834 and 51961321828 (17/17 jobs) passing.

## Corpus and causal design

Nine independent goals, in three families, one learning task then two distinct
holdouts each:
- Actual AFlow shared Operator / workflow DatasetType regression, three pairs of
  distinct dataset templates and graphs, from immutable public parent/fix.
- Actual AgentFactory environment configuration and sequential meta/child model
  isolation plus AutoAgent provider-specific Gemini compatibility, pinned
  historical source and exact behavioral contracts. No real provider calls in
  reference oracles. Cross-provider/role changes require re-observation.
- Actual Linux/macOS/Windows CI before/after regression records. Only allowlisted
  Rust test names/outcomes, source line IDs and two explicit diagnostic
  signatures are projected; raw logs, paths, environment values and secrets are
  not sent to the model. Mixed subprocess outcomes and unattributed failures
  remain separate, not inferred.

Two additional continuous goals per arm: reconcile three platforms from twelve
actual projected files, then a true Host hard restart and changed acceptance
criteria for mixed cases and directly linked diagnostic intersections.
No baseline repeats from C4.

Both arms deploy the same official Main, provider, tools, current task source,
and isolated effect policy; both holdouts have read-only project memory. The
experience learning arm may retain grounded conditional proposals organically
when useful; cold cannot write. Independent failure of a learning task is kept
and its learned arm's holdouts are not admitted rather than exposing unverified
experience. New sessions, isolated family namespaces, alternating pair order,
and exact host restarts are recorded. No child-agent quota is imposed.

Before paid runs the candidate source oracle is executed in the actual native
read-only Eval sandbox, using the historical parent and the historical fixed
source limited to declared mutable paths. Six parent/reference pairs (12
controls) discriminate correctly. All three real CI data projections have
native wrong/correct JSON control pairs (6 controls); native memory smoke
verifies real proposal, retention, post-restart recall and cold absence (3
controls). Loopback fixture responses only test infrastructure; none measures
model intelligence. The preflight manifest binds file and oracle digests.
Raw paid results and receipts are immutable. No retest of an admitted unknown
physical request or repeated trial merely to improve a score.

## Acceptance and instrumentation

Prioritize independently accepted goals, no unauthorized side effects, no
uncertain physical admissions or accounting mismatches. Report task-tree
physical requests and confirmed tokens, actual task wall time including harness
wait, restart wall time separately, actual user intervention and model tool
failure categories. Distinguish repeated exact failing tool arguments from
repeated failed executable lookup with changed arguments, malformed tool calls
and successful recovery. Learning-inclusive costs and holdout-only gains are
reported separately. Inspect actual retained/read receipts instead of assuming
memory was useful. Compare each holdout's independent quality before comparing
latency/cost. Do not label a syntactically good remembered procedure as verified
business truth. Failure of the learning arm is itself evidence.

Only implement optimizations grounded in actual trace failures: a better
environment-aware working context, tool feedback or learned strategy, whichever
addresses the cause. Preserve raw evidence, model judgment and heterogeneity;
do not special-case the corpus. If no measurable cross-task benefit emerges,
report that result instead of spending more tokens to fabricate a win.

The runner extends the existing `run-full-agent-eval.py` entrypoint
(`--phase real-longitudinal`). It requires locally pinned public references,
operator-authorized CI log inputs and the native and memory preflight reports.
The operator's physical campaign limit is an experiment guard, not a runtime
turn or subagent quota. All report artifacts/sensitive runtime details remain
in the isolated campaign directory.

## First real campaign: provider interruption (2026-12-26)

Candidate d2a0c742 admitted one physical request for the first cold training
goal. The upstream returned HTTP 500 (server_error / internal_server_error)
approximately 120.24 seconds after admission, with no provider usage receipt.
The native run paused as budget-uncertain; it did not execute any tools.
The initial case snapshot preceded gateway settlement; the final durable
ledger classifies the single attempt as unknown, not rejected or zero-usage.
There are zero confirmed input/output tokens, not evidence of zero billing.
All subsequent goals were not admitted; both isolated hosts shut down with
zero residual orphans and zombies.

The native case verdict is not a model-intelligence or business-quality
measurement because inference never returned a usable response. The campaign
is stopped and must not replay this request or count its absence of usage as
free. The six source pairs, three independent operations pairs and three
memory-authority controls validated offline remain valid. A new independent
comparison on a healthy provider, if authorized, must retain the original
unknown result, clearly identify the new model/authority and not merge
incomparable observations into the same paired estimate.

## Same-provider continuation: transport deadline (2026-12-27 CST)

The operator confirmed the original route should be available again. Model
listing returned HTTP 200 and included the selected model. The continuation
verified the original immutable manifest and prior unknown request digest,
used a separate admission ledger, excluded both aflow-code arms and promoted
previously unadmitted aflow-math to the learning case, leaving 20 planned goals.
The combined ceiling remained 600 physical attempts (one prior admission plus
599 new). The fresh manifest binds the prior manifest and summary SHA256.

Five of six newly admitted requests settled with HTTP 200, 83,878 input and
2,751 output tokens. The sixth received HTTP 200 but ended at 119.97 seconds
with downstream BrokenPipeError; no provider terminal marker or usage receipt
was observed. The native run paused budget-uncertain after 22 tool calls and
two tool errors, including one unavailable executable. 197.496 seconds elapsed
for this case. No independent complete quality observation exists; no later
case was admitted. One residual process was reaped; both hosts had zero
remaining orphans and zombies. There are now two distinct unknown attempts
across the two authorities; neither is replayable or zero-billing evidence.

The evaluation helper hardcodes connection.timeout_ms=120000 and
idle_timeout_ms=60000 (scripts/live_eval/main_agent.py). The native driver
applies a total deadline; the gateway upstream socket timeout is 150 seconds.
The sixth request's duration and downstream broken pipe match the configured
client total deadline, not a second proven upstream HTTP status failure.
The result does not establish how much longer upstream generation would have
needed, whether it would have finished successfully, or the billing outcome.
The next fresh experiment should explicitly configure coherent request and idle
limits for both arms and gateway, retain the physical admission guard and
cancellation/reconciliation, and ensure the case deadline permits long inference.
Do not treat transport timeouts as a quality failure or replay either unknown
request. A long-running stream regression with scaled timing should precede
new real admission. No Runtime change is justified by these observations alone.
