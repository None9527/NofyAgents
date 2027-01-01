# Error execution contract convergence 1.0

Baseline: 436231210529a3fb72c3cf722889421b2e119036 (post-HL attribution convergence).
Scope: audit-driven kernel, adapter, and read-projection correction; not a redesign of the Main Agent, storage authority, or UI. No extra automatic CI pushes between sub-stages.

## Design invariants

1. The same execution has distinct observations: admission and actual dispatch; transport completion and admissible protocol terminal; physical usage receipt and valid semantic answer; tool business result and external effect certainty; durable commit and advisory notification; task lifecycle and outcome. An error is not evidence of no external side effect.
2. Preserve the original operation/request/run/command identity and the origin/native error code. Never assume a failed wait or malformed acknowledgement proves that the operation did not happen. A retry with a new ID is a new operation, not recovery.
3. Runtime decides evidence safety (original receipt query, resume, reconcile, permission, effect boundary). Model decides semantic correction, next steps and exploration. No fixed user presets, short context or new mandatory retry count. Deterministic recovery does not spend an additional model call just to translate a code.
4. Provider protocol, tool payload and business failure schema remain heterogeneous. Existing receipts and frozen module coordinates must remain readable; add minimal typed projections rather than altering historical meaning. Existing stable public code vocabulary gains a single storage_fault if required, with non-retryable 500; commit unknown remains result_unconfirmed. New typed categories must not claim a provider charge that has not been observed.
5. Physical and semantic validity are independent; recognized terminal usages are accounted before returning a failed semantic result, missing or untrustworthy usage remains unknown. The same receipt must not be charged twice.
6. No error-specific arbitrary limits on images, context, children, or legitimate progress. Semantic stagnation must not be presented as true resource exhaustion. Explicit whole-node rerun is distinct from automatic recovery and stays supported.

## Work packages and exit criteria

| Package | Boundary | Required fault regression / control |
|---|---|---|
| A | Provider native Chat/Responses/Messages terminal, SDK model validity, physical usage | Valid normal tool dispatch works; missing/unknown/refusal/nonterminal tool batch does not run; empty/malformed/length with valid usage settles exact counts; unknown usage retained; duplicate/invalid receipt not replayed as valid |
| B | HTTP/MCP tool and Runtime exact effect | Mutating remote commits fixture marker then drops response / timeout / bad output, retains exact original unknown receipt; zero duplicate; read-only and explicit preflight failure still low friction; custom dispatcher EOF / cancellation tested |
| C | PTY / daemon / Host terminal | Prepared input is never claimed committed before actual completed write; same seq/digest replays observation only; partial/unconfirmed or start ACK lost requires exact reconciliation; known not started and normal process exit preserve structured feedback |
| D | Durable authority / worker | Distinguish true CAS, busy, unavailable, fault, commit unknown; observe after failed commit ACK by original ID; post-commit notifications cannot reverse durable success; temporary DB/heartbeat fault not proof of lease loss; proven fence loss fail closed; policy execution unavailable not fabricated Deny; original release identity for replay |
| E | Child / policy / Main Agent | Child typed failure survives recovery and result projection; outer panic not endless Running; changed policy cannot erase old attempts; real repeated progress remains allowed, stagnation has independent reason; typed error carries native cause and bounded evidence link, compact proof-safe fallback only |
| F | SDK/CLI/MCP/Host/Web | 2xx wrong shape cannot count as valid receipt; proxy/write connection errors retained as unknown; key generated before dispatch, persists through cancellation; typed SSE failure and correct cursor advancement; Web does not create a new write on unresolved previous command, clear draft on rejection, or treat absent recovery as zero when query failed |
| G | Eval and attribution | Baseline technical errors never cached as evidence of weakness. Fault cases remain archived, separate usage/control/quality. Actual business negative outcomes with valid lifecycle remain eligible. Existing independent-case Host no-cache policy intact. |

## Execution and regression procedure

Six boundary owners implement in the single authorized WSL checkout; no new main-directory clones, no commits or pushes by individual workers. Maintain conflict-free filenames; one integration owner validates diffs and shared contract. Tests first where feasible, reproduce with harmless local fixtures/no real API cost. Preserve failed evidence, report all blocked cases. Use one shared Cargo target and bounded compilation jobs; no ad hoc broad cleanup.

Acceptance:
- Red/green negative fault cases with exact known disposition, original identity and side effects separately observed; positive controls for normal model/tool work, business failure, policy denial, valid replay, long thinking, async waiting, cross-model context and media.
- SQLite native and real PostgreSQL/MySQL where available; Linux WSL local; Windows/macOS via final unified CI. Rust package tests, fmt, Clippy per relevant crates with appropriate features, SDK/client/CLI, Python eval and TS tests. No pass claims for unrun platform jobs or old binaries.
- No unexpected source drift, no credential disclosure, no extra nonsemantic model calls, no regression in safety and verified behavior. Measure normal-path added friction as well as faults; don't optimize cost by limiting intelligence.
- Check installed Main modules remain singular and ordinary task path unchanged. Stage commit only after integrated passing evidence, then one explicit CI push when authorized. No automatic merge. Record actual revision, commands, counts, failure evidence, simplifications and pending verification below.

## Evidence log

Implementation in progress. Record each scope's red/green results and exact coverage during integration.

### Verified interim (local WSL, same worktree during integration)

- Protocol contract: canonical error vocabulary 22 entries, storage_fault HTTP 500/non-retryable independent of conflict and commit unknown. Error table unit test 1/1 passed.
- Provider: native JSON/SSE invalid terminal/usage tests red→green; first targeted native group 13 pass, 1 intentional ignored. SDK invalid call identity replay control 4 scenarios green (empty/duplicate × metered/unmetered durable). Final native full suite and exact physical proof tests pending at time of entry.
- Executor: HTTP/MCP/http-source suites 23/23; fault injection after actual remote effect red→green. PTY pending duplicate input false ACK red→green. Exact per-input and session start lost ACK integration pending latest rebuild. Known limitation: start_unconfirmed with no independent proof of absence remains retained, not fabricated failed/closed; no arbitrary timeout replay. Legacy daemon missing exact proof cannot claim committed.
- Runtime: focused 5/5, including unknown EOF and outer panic red→green; dynamic denial integration ToolRuntime 7/7. Explicit whole-node rerun effect count preserved. Broader child/workflow/typed storage assertion suite pending final re-run.
- Host: native SQLite/SQLx error/observer/lease and old injected transaction tests targeted 8/8. Host storage public mapping and canonical protocol 2/2. Network feature compile passed an earlier implementation revision; actual PG/MySQL unavailable locally. Policy executor crash before writing durable unknown-attempt evidence remains a conditional boundary for custom non-pure executors; do not claim universal external exactly-once.
- CLI/client/Web: real original CLI probes 6/6; Rust client 18, CLI/MCP 33, Host lib 104 (+1 ignored), HTTP 99 (+13 ignored), credentials 5, platform 2 passed, plus process sessions 2 passed/3 failed with old helper binary. The three failures remain OPEN until all product binaries are rebuilt and matching process tests rerun. Web typecheck and 27/27 tests pass, no browser visual claim.
- Main: recipe before final live wait change 11/11; real SQLite optional-context3/3, including non-length upstream failure controls. Final live-wait, native compact tests running. Typed recipe stall cause is a policy stop, not a proven root cause of model weakness; preserve prior tool/native failure evidence if any. Legitimate explicit >=1s active waits opted in at trusted SDK/adapter, not arbitrary business field.
- New HL and native Eval changes: bounded physical failure projection links exact runtime ModelUsage + operation/attempt, generic proof from closed journal only; duplicate parent projection of same child proof not another physical request. Ordinary Eval baseline cache requires completed execution with observed usage or zero proven model activity; proven upstream request failure becomes incomparable, no A/B improvement/delta; new scoring v7 invalidates stale cache v2 without rewriting historical scores. Explicit negative evaluation assertions remain available. New typed semantic stall separate from real budget denial. Python attribution unit passed earlier; final integrated Rust/Python verification pending.
- No paid API, no source push. Older re-runs against stale companion executables do not establish target correctness. The host build/feature groups are serialized by Cargo lock.

### Integrated verification snapshot

- First all-feature WSL product build `cargo build --locked -p nofy-sandbox -p nofy-server -p nofy-cli --all-features`: success (6m07 including workspace lock wait). Exact real nofyd Chat terminal regression: all five conditions passed in 18.6s. Valid tool call executed once; null/unknown/refusal+tool executed zero; empty response failed semantically with all 15 tokens and original physical attempt accounted. Prior audit had demonstrated erroneous writes in three invalid cases and zero recorded tokens on empty; both root causes reproduced locally, fixed, controlled.
- First all-feature paired run: `cargo test --locked -p nofy-agent-host -p nofy-agent-eval -p nofy-server --all-features --lib --test process_sessions --test eval_gate_integration --test kernel_sdk --no-fail-fast -- --test-threads=2`: 218 passed, 0 failed, 13 ignored (Eval lib45, Eval SQLite integration16/2 ignored, Host lib105/3 ignored, actual process sessions5, Server SDK lib27, kernel SDK20/8 ignored). This includes exact generic failure receipt matching, upstream-fault incomparable, baseline caching, root typed stop, recovery and SDK wait.
- Updated sibling daemon resolves all three earlier stale-helper test failures; 5/5 actual Host process sessions passed including real PTY/Host restart with exact tests.
- Full Python suite on first rebuilt product: 246 passed, 0 failed, 4 skipped, 215.3s. Existing Python 3.14 SQLite ResourceWarning remains, not a test failure. No external API.
- Native model profiles strict differential and historical/default both 47 passed/0 failed/4 ignored; model recovery 6/6, including metered/unmetered exact invalid SDK replay. Durable verified generic failure projection 4 positive/forged combinations passed. Runtime all-feature targeted snapshot lib236/0/45; child_retry19, tool_program7, workflow_graph21 all zero failures. Recipe11, optional compact3, foundation1, SDK live wait1 all green. Many tests overlap the integrated run; do not sum overlapping counts.
- New live daemon integration intentionally exercised exact receipt query after lost ACK. It found a real newly introduced JSON enum/map-key mismatch (numeric Rust key serialized as string). Changed wire response to explicit `Vec<(u64, receipt)>`, reject zero or duplicate seq; internal map unchanged; legacy missing proof cannot become committed. New regression fixture and real PTY repeat queued. As this postdates first product build, final rebuild/retest is required.
- Last cross-review also corrected `policy_evaluation_unconfirmed` receipts: even phase rejected does not make the evaluator effect known. CLI return result_unconfirmed with native cause/refs, browser preserves pending original key on both write rejection and inspection. TypeScript 28/28 and typecheck passed; final Rust protocol test queued.
- Latest module registry check: 18 packages / 15 Main imports, 9 Main source files and 8 embedded model examples verified. Rust format and diff checks green. No new Rust crate, no second scheduler/authority, no project branch or generated artifacts outside original checkout.

### Residual scope intentionally not conflated with closure

- Actual PG/MySQL failure/lease fault injection and native cross-platform Windows/macOS process/PTY behavior must be verified in appropriate environments/CI; locally compiled all features and SQLite/SQLx synthetic fault classification only. Offline mock provider invalid terminal tests are not a live provider compatibility survey.
- A policy evaluator known to have uncertain effect is retained and no new admission is dispatched when its durable fault receipt commits. A custom non-pure evaluator process crashing *before* that evidence can be persisted can still require a durable pre-dispatch marker and explicit purity declaration; do not advertise universal exactly-once for that case. Likewise start_unconfirmed without a provable absence remains retained by original ID rather than emitting a false failure or auto-replaying.
- Legacy domain `Checkpoint(String)` and existing diagnostic paths not driven by typed storage driver errors remain historical compatibility, not blanket migration. A changed authorization on pending primitive uses exact operator reconciliation or pause, not hidden IO. Some workflow business-failure displays and old receipts still have textual summaries, with source evidence retained.
- Provider upstream HTTP detailed diagnostics/in-stream retry signal consistency, business-disposition projection for arbitrary ToolRuntime (lifecycle Completed != business success), process-tree native code granularity, MCP terminal error raw-media materialization/redaction, effective tool bound declaration, older error text pathways remain scoped hardening. Avoid blindly treating all business `ok:false` as unknown side effects; preserve direct native outcome and genuine long waits. Do not reinstate arbitrary media/context limits.

### Final product / core regression confirmations

- After fixing the new PTY wire numeric map-key regression, Sandbox lib **43/43**, actual daemon PTY restart/IPC ACK loss **4/4**, zero failures. Exact receipt rejects duplicate/zero sequences; no synthetic committed on legacy missing proof. Host process-session new targeted unit tests **4/4**, real process sessions **5/5** using latest sibling daemon (test dependencies compiled after the Vec wire fix).
- Final all-feature product build after policy uncertain-client fix and Vec receipt fix: success, dev binaries nofyd/nofy/nofy-proc-daemon timestamps after relevant source edits. Real nofyd API fault + terminal fault fixtures **2 tests / 8 conditions total**, both passed (HTTP 429/503, two length attempts, valid terminal, missing/unknown/refusal, empty output) in 27.9s. Correct terminal kind, exact usage and no accidental tool effect checked independently. Local fake API, no paid inference.
- Latest Runtime all-feature lib gate **246 passed / 0 failed / 45 ignored**. Includes expanded 12-case uncertain effect test and final bounded error cause projection, exact physical failure proof, panic, native SQL, receipt and policy controls. Distinct integration test suites child_retry19 + tool_program7 + workflow_graph21 **47/47**; no loosening of fault-injection side effect assertions.
- Final Main targeted set **16/16** (recipe 11, SQLite optional context 3, actual native compact 1, SDK native wait 1). Valid changing observations and real active wait do not trigger premature stop; same static observation and genuine repeated effect remain governed.
- First paired integration **218 passed / 0 failed / 13 ignored**, then final updated daemon exact recovery rerun 4+5 above. Full Python **246/0/4** on first rebuilt products, both real nofyd fault fixtures rerun after final build, zero paid requests. Final Web **28/28**, TS typecheck passed. Earlier CLI original six probes red→green and client18/CLI33; final small client policy uncertainty fixture separately checked before closure.
- All tests with PG/MySQL explicit ignore are not counted as passes. Windows/macOS remote CI not run. No Git push in this stage.
- Final Session integration **22/22** (including temporary missing registry -> prepared original command -> one applied result, and persisted unknown-policy evaluation fault -> no Agent dispatch, exact retained evidence across reopen). Agent Client protocol **8/8** after final uncertain-policy receipt mapping. Frontend 28/28. All scope owners are frozen; no background source changes expected.
- First strict workspace Clippy run found one collapsible-if lint in validation of SessionAdmissionIntent.evaluation_error. Consolidated equivalent boolean conditions without weakening validation; re-run in progress. Format and module-inventory gate passed before this lint-only change.
- Final strict project CI lint command `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings` **PASS** (final rerun 33.25s). Four prior lint-only boolean/if-expression suggestions were applied as equivalent rewrites (session evidence, MCP code preservation, Host admission guard, SDK live wait). Product behavior tests above precede these mechanical no-semantics changes; final source is compiled/checked by Clippy. Final format and diff checks pass. This completes the local error-execution convergence candidate, not remote CI or the residual scope listed above.


## CI failure attribution and official protocol retirement (follow-up to 1244e0ab)

The first remote candidate failed. Do not describe the prior local targeted
regressions as full platform acceptance. [CI](https://github.com/None9527/NofyAgents/actions/runs/53112747136)
and [storage CI](https://github.com/None9527/NofyAgents/actions/runs/53112747135)
report actual failure, rather than an upstream model outage.

| Observed failure | Boundary and correction |
|---|---|
| Native SDK whole-envelope comparison | Old official Rhai lane did not project independently observed physical usage; retire the old official execution paths rather than weaken receipt validation. See [official provider retirement](official-provider-retirement.md). |
| PostgreSQL/MySQL session contract, expected 4 / actual 3 | Only admitted session execution members belong in turns. Rejected and evaluator-faulted unstarted jobs have independent binding evidence and original identity, are not executions. Test exact members, digests, pagination, evidence, subsequent valid turn, and SQLite reopen. |
| Windows worker shutdown, 16 SDK failures | Non-Unix platforms cannot own this Unix daemon's sessions. Its explicit empty lifecycle cleanup is a no-op; unsupported execution stays unsupported and Unix cleanup errors remain real errors. |
| Six Runtime crash/fault assertions on Linux and macOS | The injected SQLite trigger error is now typed Storage/Fault/Operation/native 1811. Assert exact native category and retain earlier recovery, process-exit, no-replay and accounting tests. |
| Workflow escalation 403 | A fully received 401/403 is an observed authorization rejection, not proof of no partial effects. Explicit consent for a separately declared wider action still required; truncated/oversized response, 5xx, timeout remain unconfirmed, no speculative replay or escalation. |
| Prepared SQLite migration HTTP 500 vs 409 | Only a held authority read-only placement permit plus actual plain SQLITE_READONLY 8 is intentional placement conflict; a writable permit or extended read-only native storage fault remains storage_fault. Existing exact replay/read remains permitted. |
| Reserved runtime environment forgery exact output | Assert the full structured projection including code, kind, phase, sanitized native message; no forged file and no supplied path or value disclosure. |

The official three native provider package manifests and their source digests
are unchanged; no new crate, scheduler, dual protocol runtime or fixed model
budget. Historical evidence is inspectable; no silent source/codec migration
or stale grant upgrade.

Local acceptance: independently recomputed all 36 direct official historical
script identities from Git; the expanded 48-fingerprint retirement registry
covers them. Actual nofyd release/check rejects old no-codec script and old
explicit codec (both HTTP 422) and accepts current native (HTTP 200), without
provider calls. Module gate 18 packages/15 imports/8 native examples,
package tests 18/18, external SDK Python 6/6; native three-protocol/transport
118 pass/5 ignored, Host protocol 13/13, media 16 pass/28 explicit ignores,
MCP 5/5. Runtime recovery suites 53/53, actual HTTP tool 10/10, actual
escalation positive/refusal 2/2; Session SQLite22/22 and Host admission 1/1;
actual migration/placement and directory-forgery regression passed.
Native Windows, PostgreSQL, and MySQL remain remote-CI acceptance, not local
passes.

Additional local gate evidence: both truly independent downstream SDK consumers
compiled and passed; dependency graph remains native-only/no Rhai, fs2 or
database drivers for the model SDK, and no Rhai/fs2/SQLite for network SDK
(explicit database tests ignored locally). The 48 archived official source
forms were each checked in original, trailing-LF and CRLF variants against
both direct validation and evaluation: 144 forms rejected; temporary old source
files removed. No history rewriting.

The previously unrun ratchet found seven production panic/indexing proof
obligations introduced by the earlier error work; all seven were removed by
structured checks/safe object insertion rather than raising the baseline.
Both lint ratchet and platform weld checks report none added. The fake daemon
lost-ACK test uses the available Unix socket implementation on Linux/macOS,
not a Linux-only gate; a portable actual SDK worker-drain regression covers
the absence of this daemon on Windows. Strict workspace all-targets,
all-features Clippy passed after the production and test cleanup. Actual
Main CLI/Host project-deploy/session-send/SIGKILL-reopen smoke passed.

The Windows whole-workspace log later showed the same Unix-daemon shutdown
failure across Host/CLI/Server (including downstream structural timeout),
as well as the already addressed SDK receipt, SQLite trigger, migration and
403 semantic failures. It does not demonstrate the revised Windows candidate
passes; that requires the next unified CI.

The full Python acceptance also exposed one real offline HL observer failure:
terminal=false while the ledger, known usage, physical dispatch and gateway
settlement checks all passed. A persistent same-shape replay showed an
accepted exact approval, then a paused view at event cursor 39 followed by
finished(40), run_started(41), tool_started(42), tool_completed(43),
model_started(44), and cancellation from test cleanup. This proves the
reproduced failure is an observation/resume race, not failed model service
or failed kernel execution. The original temporary failure was not retained,
so it is not retroactively claimed as independently proven.

The Python client now tracks the exact accepted approval request and receipt
through the pre-existing bounded resume observation window. It never renews
a window for a stale snapshot, reissues an approval, or hides an unrelated
new approval, human gate or other pause. A deterministic red-to-green test
covers root/nested cases, optional policy identity, unrelated prompts,
human/new denied gates, and expiry. Failure summaries retain bounded typed
terminal/receipt identity without arguments or raw provider payload.

### Final local unified acceptance

- All-feature Linux/WSL full workspace (the two CI-style groups): **2,006 passed, 0 failed, 128 explicitly ignored** (core 1,520/0/80; Host/Eval/Server 486/0/48). Actual Server HTTP 108/108, Kernel SDK 21/0/8 ignored, real process tree 15/15; exact readonly_permit_does_not_hide_extended_native_storage_fault and Unix lost-start ACK regression included. Both commands exited zero.
- Python full suite first reproduced the observer failure, then final suite **250 passed, 0 failed, 4 skipped (254 total)**. The real repaired HL closed-loop separately completed 4 turns and 34 local scripted HTTP 200 attempts with all ledger/terminal gates, independent final blind retention 4/4, no paid inference/orphans/zombies. Exact prior failing unittest passed in isolation and again in the final full Python suite.
- Strict all-targets/all-features Clippy, Rust formatting, diff check, lint ratchet (zero new panic/unsafe/indexing), platform gate, module sync, public contract (43 SDK / 41 MCP / 22 error codes), native and network downstream dependency gates, and real Host/CLI hard restart smoke passed.
- Latest failed remote candidate 1244e0ab remains an immutable failed result. This local convergence candidate must still run the unified Windows/macOS/Linux and actual SQLite/PostgreSQL/MySQL CI before main activation. No remote push or main merge was performed as part of this local closure.
