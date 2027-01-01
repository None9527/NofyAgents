# Interaction Friction 1.0 — authority, context and sustained work

## Evidence before redesign

The C7 real paid campaign completed one project through twelve evolving
goals, 145/145 cumulative independent native checks, three hard Host
restarts, 65/65 settled physical calls, and zero human gates.
This is a correctness baseline, not an efficiency optimum.

Read-only replay of the archived run events and physical gateway ledger:

| Observation | Actual |
|---|---:|
| Automatic approval pauses | 116 |
| Approvals for native run_command | 102 |
| Approvals for edit_file / write_file | 11 / 3 |
| Command interpreter | 102/102 Python 3 |
| Python invocation forms | 53 project CLI, 48 inline, 1 module |
| Approval requests with scope_offer | 0 |
| Sum of observed pause-to-resume intervals | 105.670 s |
| Main Agent wall time | 753.074 s |
| Model requests (first / median / peak confirmed input) | 6,663 / 98,261 / 177,751 tokens |
| Total confirmed input / output | 6,028,453 / 122,463 |
| Compaction events | 0 |

Pause-to-resume includes the Eval observer polling and durable resume
mechanism; it is not exclusively kernel overhead and is not a measurement
of human delay. The typed approval request, not the preceding tool name,
is authoritative: ordinary reads did not request approval. Every command
was a Python interpreter invocation; these are not provably read-only just
because most were used for inspection/tests. Repeated result bytes alone
do not explain all context growth; across this campaign we observed
86,101 bytes of encoded read-file result values and 49,295 bytes of
encoded command result values (11,875 identical across receipts).
Do not interpret the provider's 177,751 input tokens as 177,751 new facts.

C7 used the official preset's required effect-approval floor, not a
permissionless executor. Its namespace workspace mode was explicitly
configured for the campaign's isolated workspace. The floor always asked
for write_file/edit_file/make_directory/run_command. The newer per-turn
approval mode is additive to declared policy floors, not a way to remove
them. Scope offers are generated only for actual compiled rule evidence.

## Contract and division of responsibility

1. Separate user task authorization (what authority the task may exercise)
   from one invocation's effect, and both from resource isolation (what
   the executor can actually access). An approved user intent is not an
   arbitrary command prefix grant. A policy allow is not execution proof.
2. Existing versioned policy rules, root/thread/session grants, durable
   approval receipts and revocation remain the authority layer. Use them;
   do not add a second permission database.
3. The execution boundary MUST enforce the exact admitted workspace,
   writable roots, effective network and credential exclusions, process
   lifetime and tool identity. A task-local entitlement is meaningful only
   if validated against this effective capability, not declared tool names
   or strings like "python3". No implicit privilege for an official agent.
4. A bounded local project is a suitable explicit task capability when its
   path, resource profile and effects are admitted. The Agent may choose
   arbitrary safe program semantics inside that boundary without approval
   of each implementation detail. Any tool/channel crossing it must
   preserve existing approval/denial, even following fork, restart, or
   provider/agent switch. Escalation, host data, credential use, external
   side effects and changes to durable policy are never inferred from
   containment alone. A protected user-owned file is not equivalent to
   disposable isolated Eval data.
5. "Guarded" is a separate user-selected admission mode; native argv and
   shell command inputs must be classified consistently. Do not equate a
   string heuristic with actual safety or use it as the runtime isolation
   mechanism. Keep the floor additive and prove the new authority profile
   before reducing any default approval.
6. Keep context derivations referenceable and original evidence retrievable.
   A provider's hard physical context capacity is a correctness constraint;
   arbitrary low limits are not. The preset's 75% threshold on the
   262,144-token nominal window (196,608) is consistent with C7 growing
   to 177,751 provider-reported tokens without compaction; the actual
   trigger uses local estimates, not necessarily identical token counts.
   This is not evidence that all large histories should be compacted earlier.
7. Separate deterministic transport reduction (incremental checkpoint,
   content identity, repeated literal data, provider-side cache where
   supported) from semantic working-context curation (model-mediated
   selection, evidence review, contradiction, uncertainty). Preserve
   exact active constraints, tool-call/receipt pairs, artifacts and
   original user requirements, with model-led recall when needed.
   Do not silently remove raw media from active understanding or let
   heuristics narrow the model's reasoning.

## Acceptance, staged

- A: Exactly replay the prior C7 telemetry; verify typed admission
  reason, authorizing policy, executor scope, durable approval/renewal
  and physical request ledger. Fix representation/observability defects
  first.
- B: Demonstrate one explicitly authorized bounded-workspace task
  capability under the existing authority system. Use independent
  positive/negative controls: same scope edits/tests, different root,
  symlink/reparse escape, external network, credentials, unsupported
  execution/isolation, sibling child scope, revocation and restart.
  Do not implement a blanket Python or shell allow rule. Compare
  requests, pauses and observed overhead in the isolated fixture before
  selecting a production default. The exact same release under a different
  profile must expose its actual effective proof.
- C: Compare ordinary context building with evidence-backed context
  projection on held-out real multi-file engineering and data tasks.
  Use matched model/settings/goal/artifact verifiers, preserve actual
  failed attempts. Measure success, all prior regression checks, recovered
  evidence, human gates, model requests/tokens, wall time, recurrence and
  tool failures. Do not set a low fixed context window or reward shorter
  output independent of correctness.
- D: Add real cross-domain, long-running maintenance scenarios with
  hard restart and changed requirements, no statically prescribed
  subagent/workflow pattern. Test long-term experience on unseen related
  tasks against a no-experience baseline under the same conditions.
  Only publish improvements supported by independent holdouts.

Exit condition: identical or higher quality at independently verified
authority boundaries, less duplicated work and unnecessary pause latency,
no increase in wrong side effects, no loss of source or recoverable context;
not just lower costs or lower approval counts.

## Stage B: compiled scoped approval pilot

The existing policy and authority are retained. A native dispatcher may
provide a call-local ConfinedWorkspace proof (identity plus workspace)
to a private selected-dispatch policy context. It is not a grant.
The policy.tool_rules factory has an opt-in confined_workspace Ask
predicate; without actual proof it does not match, so the ordinary
rules still apply. Allow predicates cannot use this shortcut. Both the
policy identity (the existing exact approval request key) and the
reusable rule identity bind the effective executor identity. Thus a
different workspace, artifact, process profile, or native resource
binding cannot match a previous decision even for identical arguments.

The native process pilot qualifies a namespace workspace-write profile
with one explicit writable workspace, no network proxy, and credential-
free standard read-only runtime dependencies (or a pinned image without
additional environment authority). Other profiles remain available under
their original approval policies. Only after the actual scoped Ask rule
admits a call does Runtime attach a call-local authorization identity.
The native process adapter matches that identity before launch and
revalidates eligible local runtime dependency paths. This does not replace
normal confinement enforcement, process lifecycle, accounting, or other
required policy floors. A tool cannot establish proof by sending a
confined_workspace field in its JSON.

The public run control protocol exposes the existing root grant scope,
and recovery returns the original validated scope offer (without
disclosing anchor identities). SQLite and network adapters use the same
projection. The existing workspace scope retains thread-scope meaning
for backward compatibility.

Real WSL acceptance so far:
- Native namespace tool: workspace write succeeds, separate fixture
  directory cannot be read, host loopback listener cannot be contacted,
  wrong executor authorization causes no write, additional configured
  environment authority does not qualify. Native dispatch test passed.
- Native-rule tests: missing/model-supplied proof cannot match, same
  boundary with different arguments gets the same compiled scope,
  changed identity gets both a new rule and policy key.
- Actual Host/daemon/SQLite/CLI offline scripted model control: same
  three distinct commands and one file write with identical output files.
  Baseline four approvals; scoped candidate two (one root command grant,
  one file write once). Each used five model exchanges; hard Host restart
  during the file-write pause preserved command authorization; one new
  root in the same session required a new grant. All three rows passed
  independently, 12 loopback model exchanges, no paid calls or residual
  orphan processes. Earlier observer run had a stale paused projection
  after a successful decision; it is retained as a failed observer
  attempt, not silently relabeled or counted as success.

The official preset remains unchanged. A controlled Eval deployment
retains its required effect-approval selection and configures the new
Ask delegate only for this isolated task. The next matched paid experiment
extends complexity to weather/flight/historical price series analysis and
vehicle/CI comparison with frozen public data, 16 and 11 native behavioral
checks respectively, two matched arms for each. Native known-bad and
known-good controls run before paid admissions. The only intentional
difference between arms is the explicitly offered root scoped approval;
the actual model, tool profile, goal, inputs and independent evaluator
are otherwise held constant. No inference about production default,
context quality or RSI follows from the offline proof alone.

### Paid matched controlled deployment — closure, 2026-12-28

All 84 physical calls settled (4,534,458 input and 333,749 output
tokens, 4,868,207 total). All four run, source and native-verifier
observability contracts completed; no human gate in any arm.

| Task / arm | Independent checks | Approval pauses | Physical model calls | Tokens | Wall seconds | Tool errors |
|---|---:|---:|---:|---:|---:|---:|
| Weather/flight/stock once | 16/16 | 49 | 16 | 977,470 | 417.008 | 4 |
| Weather/flight/stock root | 16/16 | 15 | 23 | 1,603,639 | 495.176 | 9 |
| Vehicle/CI once | 10/11 | 45 | 20 | 822,145 | 286.898 | 2 |
| Vehicle/CI root | 10/11 | 14 | 25 | 1,464,953 | 397.746 | 2 |

Both vehicle/CI arms missed exactly the same valid-bundle check
(index 9). The archived independent native receipts contain identical
actual digest ea3c4c93e5267ae64d3ba37f9032551b5b5b162129c950adf723a1d418965f39,
which exactly matches the canonical digest of the expected **bare list
of ordered results**, not the expected wrapping JSON object (digest
8661daf1adcd4f1e7e75270082ef248652951beadc38db01f6b71585).
Read-only inspection of both isolated candidates' bundle implementation
confirms they return that raw results list. The original vehicle/CI
prompt said "output results in order" without specifying the wrapping
object. The weather/flight/stock prompt did specify the object and both
arms passed it. This is an artifact-contract ambiguity, not a divergence
between approval modes or evidence of a native executor defect. Preserve
all original scores and receipts: strict checks remain 26/27 in each
arm, one of two tasks fully accepted in each arm. Clarify the output
object in future prompt contract revision 2; do not retry these cases
or retrospectively relabel the results.

Aggregate once/root approvals 94/29 (-69.1%), physical model calls
36/48, 1,799,615/3,068,592 tokens, wall 703.906/892.922 seconds.
Task-level authorization has a verified reduction in operator approval
events and native bounded scope behavior, but these paired examples
do **not** show a total task efficiency gain. More commands, model
rounds and tool errors in the scoped arm are observed, not established
as caused by the grant. Keep it explicit opt-in with the original
default preserved. No additional speculative permissions or RSI stage.
The remaining work is the core-consolidation-2.0 performance and
lifecycle plan.

Final-source local regression: Runtime SQLite lib 182 passed/1 ignored,
Host lib 99 passed, Protocol lib 7 passed, Python 217 tests with zero
failures and six skipped, format and architecture/platform/lint ratchets
passed. Earlier native confined workspace and scripted Host proof
controls remain independently recorded; the platform-only eligibility
helper relocation and compatibility with null legacy offers were covered
by the final-source native regression. Candidate CI remains a separate
gate.
