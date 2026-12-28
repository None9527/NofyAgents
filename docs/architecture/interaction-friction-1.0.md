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
