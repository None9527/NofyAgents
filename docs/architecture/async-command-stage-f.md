# Stage F: asynchronous command execution and module convergence

Status: implementation and local acceptance in progress, based on Stage E
1ebd6f21. One combined CI push follows local acceptance; main is unchanged.

## Boundary and design

The main model must be able to continue when a command is still running. A
Tokio future waiting without blocking its host thread is not itself this
capability: a single Agent foreground loop still awaits that tool before it
advances. Expose independently owned work through the existing TaskScope and
the same kernel run.start / run.inspect / run.wait / run.control contracts.
An ordinary quick command may still use its direct tool. An independent long
command should not require another model or the creation of another Agent
architecture. Dependency order, parallelism and when to wait are semantic
decisions of the Main Agent, not predetermined round or task quotas.

The task controller can adapt an explicitly admitted static tool into a
model-free ToolRuntime. It must not claim that a non-idempotent physical
dispatcher is resumable. The resumable object is the enclosing program,
with its own exact tool admission/checkpoint, an inherited root policy floor,
actual per-tool policy, shared resource scope, cancellation and persisted
outcome. A physical request without a committed outcome remains uncertain
after restart: recover by receipt or reconcile, never issue the command
again merely to obtain a result. Exit code and command output are observed
facts, not synonyms for an Agent or task reaching a terminal state.
An attached command is owned by its parent work; no detached orphan is
implicitly authorized by choosing background execution.

Separate three time boundaries: the amount of time an observer chooses to
wait, the physical command deadline when explicitly supplied, and the
lifetime of the containing task. A wait expiring is not command failure or
cancellation. Keep existing physical resource safeguards and document old
frozen module time limits; removing an arbitrary API waiting threshold does
not authorize unbounded resources or require stopping reasoning. A task
handle, its exact result and the evidence references need only be transmitted
when useful, rather than prompting the model to repeatedly poll.

## Platform reality

The current official workspace command package uses an explicitly declared
process-tree sandbox and a Python argv runner. Its 0.1.0 physical command
deadline is at most 300 seconds (outer ToolContract 330 seconds), and it
does not itself return a live session. Existing terminal resource and tool
already provide stable start/input IDs, output cursors, poll/write/resize/
close and optional Host-restart survival; the resident process daemon owns
the physical sessions, the Host owns records. This is not a second task
scheduler. The current terminal factory requires the namespace-backed
sandbox, and current process-tree isolation is Linux-specific.

All three platforms must use the same runtime task identity, approval,
budget, cancellation, status and recovery contracts. A portable runtime
test is not a native shell test on every platform. The existing
nofy-tty-utils::OwnedChild is a useful OS ownership primitive (Unix process
group, Windows Job Object), not proof of filesystem/network isolation or
survival across an abrupt Host crash. Current macOS Seatbelt is a
single-process backend; Windows isolation fails closed. No implicit
unconfined fallback may be called equivalent to the Linux sandbox.
Do not create another main loop or introduce Linux-only policy into Runtime.

If native process/PTY parity requires another platform adapter, converge
behind the existing process-session/command contracts: separate actual
process lifecycle from optional confinement capabilities. Explicitly chosen,
operator-authorized host-native execution must advertise that it is not
a confined tree; unsupported containment must be reported rather than
silently weakened. Preserve output cursors, exact incarnation identity,
cancellation and uncertain effects. Verify actual process start, stdout/
stderr, parser behavior, grandchild exit, timeout/cancel, owner death and
recovery on each platform; neither compile success nor permission to
execute proves those guarantees. Do not add a second process-session
authority just to achieve a green platform label.

## Acceptance

1. Direct command schema and result semantics remain compatible for frozen
   packages. Attached primitive admission is opt-in and cannot acquire
   permissions the caller lacks; disabling command exposure cannot leave
   its attached target accessible. The same exact tool and configuration
   drive both execution paths.
2. Start returns while the command is running; Main can proceed on independent
   work. Multiple commands overlap, the faster prerequisite releases
   its dependent step without waiting for unrelated slow work. The serial
   dependency control must never overlap its prerequisite.
3. Wait expiry preserves the command/task; status and final exact stdout/
   stderr, nonzero exit, cancellation and effect uncertainty are preserved.
   Recovery after dispatch/cut and a replay of the same task ID cannot
   cause a second physical effect. Check the authority and actual effect,
   not just a successful tool return.
4. Native whole-run budget receipts, root policy/approval, explicit driver
   identity and final task/child cleanup remain truthful. No extra child
   model request is required to do shell work. Exercise the portable
   runtime contract independently of the Linux sandbox and test the actual
   official command backend in WSL.
5. Real DeepSeek evaluation via scripts/run-async-shell-eval.py uses two
   physically timed worker pipelines, one with independent branches and
   partial dependency, the other necessarily serial. A separate verifier
   checks exact once-created command receipts, unchanged source/seed, result
   digests and dependency order, and records overlap seconds and early
   downstream progress. Do not treat model inference latency or a ceiling
   on this small sample as universal scheduling superiority. Preserve all
   first outcomes, including intelligent-scheduling misses.
6. Whole-workspace local regression and strict lint, exact release gate,
   independent package catalog check and real model gates precede the
   single combined CI push.

## Module inventory

18 published/indexed module coordinates; 15 are imported by the official
Main. The remaining agent-task, plan and execution-escalation are
independently reusable SDK modules with source manifests unchanged from
the earlier public source release, not proof of dead/development-only
modules. Current native protocol and context-compaction bundles exclude
five historical Rhai sources still explicitly referenced by compatibility
tests and examples; the embedding example is not a registered package but
has actual integration-test references. Preserve these versions. A removal
from discovery requires a deliberate compatibility migration, not a line
count objective. Close the package inventory with its existing verification
gate so unexplained files cannot silently enter the distributed source
tree; no duplicate registry or release authority.

## First real-model counterexample (retained, not an acceptance pass)

A fresh Main 0.3.22 initial candidate was built at 10:47 CST before the
child approval and physical admission corrections. With the ordinary ask
mode and then-current evaluator (which only approved when the root paused),
the model correctly started fast and slow as attached tasks. Both child
commands reached their exact independent approvals while the root was
running. The model observed paused task results and tried operator-only
approval and child cancellation operations; it later submitted the same
argv using different attached IDs. The operator observer finally processed
the pending approvals after a root pause, exposing the process-tree
client's two-owner try-acquire behavior (excess supervised owner admission
failed instead of awaiting capacity).

The experiment was explicitly canceled after sustained no-progress
behavior; original durable artifacts and receipts were retained. 35
gateway attempts all settled, 872,723 input and 36,050 output tokens,
410,251 ms task wall, 60 observed tool starts, 12 tool errors, four
attached children, no child model calls; budget reconciliation zero
errors. Only fast and dependent had exact completed artifacts; slow had
a start but no terminal artifact. There were six extra command starts.
The independent test failed, not an accepted model result. Cleanup found
zero residual orphans and zombies. The serial control was not admitted.
Do not retry those task identities or claim that the cancellation explains
away the underlying approval/capacity friction.

Two independent causal corrections must be verified before the stage can
close. First, operator approval must be observable while the root is
running, and continue the same attached primitive using its exact receipt
rather than requiring model approval or duplicate submission. The isolated
observer now optionally checks running-root recovery, reuses the existing
idempotent approval path, and never auto-approves a human answer. Guarded
auto mode is an explicit operator choice for a separate fresh evaluation,
not a way for the model to change authority. Second, keep the existing
physical owner capacity and turn temporary unavailability into a
cancellation-aware asynchronous wait. Queue waiters hold no actual owner
slot; maintenance signals queued arrivals before acquiring all permits,
then rechecks the admission gate to prevent physical work during quiesce.
The three platform-neutral owner queue tests passed locally, including
recycling, pre-admission cancellation/shutdown, and maintenance rejection.
These are not permission to remove or exceed physical capacity.

The independent oracle was separately calibrated on actual local worker
processes before the paid fixture: fast/slow overlap 10.000 seconds and
the dependent step began before slow ended; the real serial control had
exactly zero overlap. This is only calibration of the verifier, not proof
of Main performance.

### Deterministic correction evidence

A second ask-mode candidate was stopped as soon as independent source review
caught a continuation-identity mismatch (the persisted continuation is the
root run identity, not the child request identity). Five paid provider
attempts all settled (47,333 input / 1,256 output), no orphans or zombies.
This deliberately canceled run is not model/domain acceptance. The corrected
wait uses the trusted RunLineage root and sees only its own exact approval
request/argv/recorded decision. It does not reinterpret an unrelated approval
as authority to launch.

The actual SDK Host/SQLite test of the official Main-equivalent scoped
command policy then passed: Main remained active during the child approval,
an unexposed target was rejected, a forbidden argv had zero physical effects,
and model self-approval was operator-only rejected. A record-only decision
did not cause the primitive to execute even after 1.25 seconds; explicit
continue using the same original approval ID allowed exactly one execution
and the wait returned its exact result. The original global ask-mode fixture
had additionally requested approval for the outer scheduling call; that is
different from Main's default scoped effect policy and must not be hidden
by granting the model operator authority.

The actual namespace saturation regression passed in 8.29 seconds: two
physical command intervals overlapped, a third remained pending instead of
returning a busy error, then began after one previous physical owner exited.
All three exited zero, the manager drained, and its isolated daemon was
shut down. These direct physical owner tests complement the three portable
admission/maintenance/cancellation tests; neither alone proves Main's
autonomous scheduling.

### Combined approval and operation-capacity validation

The same real SDK test with a deliberately single physical operation slot
failed after 21.77 seconds: the root's passive run.wait owned the operation
capacity that its attached primitive needed. The corrected dispatcher
distinguishes physical operation occupancy from logical tool accounting
and durable resumability. New opt-in task scopes classify safe wait as
passive; the SDK call remains non-resumable and is charged as a tool call.
The same test completed after 2.61 seconds.

A second exact real SDK test combined a global ask-mode outer gate with
one physical slot: the first outer approval may pause an otherwise idle
root, while a later foreground approval with a live attached owner keeps
that owner intact. A waits at its exact approval with zero physical slot
occupancy; B obtains the only operation slot. Approving A authorizes its
original invocation without bypassing B's capacity. After B settles, A
executes once. Both effects occur exactly once and the native active and
reserved counts return to zero. Both combined SDK tests passed in 2.65
seconds; the isolated global path accounted six logical tool calls and
the Main-equivalent path nine.

The v3 default-policy real model (before the single-slot classification
change) correctly chose attached run_command for the independent branch
and progressed the partial dependency. Exact physical receipt counts
fast=1, slow=1, dependent=1; overlap 8.983 seconds. It completed in 69.861s
with 9 physical model requests and 92,809 total confirmed tokens, compared
with the first failed 35-call trajectory. In the separate serial control
it used only valid dependency order with observed overlap 0, all three
physical effects once, 6 physical requests, 52,336 total confirmed tokens,
23.796s. Both exact model answers, artifacts and native ledger checks
passed, no extra command starts or child model calls. These are two
independent samples, not a universal speedup claim.

The concurrently scheduled v3 explicit guarded-mode control used an older
candidate without the root-live-approval and passive-slot completion, and
the observer had disabled running-root approval observation in guarded
mode. It entered a stalled recovery trajectory; we canceled only that
isolated fixture. It recorded 41 completed provider attempts (779,513 input
and 29,733 output tokens), one still admitted whose final receipt is
unknown, fast/dependent complete, slow lacks terminal artifact, eight
extra command starts. State was retained instead of retrying or inventing
a completion receipt. The serial guarded control was not admitted. The
final candidate has a new independent guarded fixture with active-root
operator approval observation enabled and a separate explicit one-slot
ask-mode fixture; neither reuses the old effect identity or seed.

The v4 model-equivalence control after the root live-approval and passive
wait corrections passed both new, independently seeded cases: guarded auto
7 physical requests (70,698 input / 1,610 output), 62.006s, overlap 10.000s,
dependent step advanced while slow was still alive; explicit ask with one
global physical operation slot 8 requests (91,559 input / 6,482 output),
106.554s, observed overlap zero as required by the declared capacity. Each
of the six actual command results appeared once, with no extra command
starts, no child model calls, no tool errors, and exact final answers.
Both independent ledgers settled every physical provider attempt and both
isolated hosts cleaned up with zero remaining orphans/zombies.

Final red-team extension: even fast SDK queries and cancellation must not
contend for the single physical slot of the work being observed. The actual
SDK test with an already planned batch, active B, one global physical slot
and no natural release timed out in 6.58 seconds with the prior code.
The final opt-in task scope treats list/inspect/wait and a typed cancel
request as non-physical coordination (authority checks remain in the
existing handlers; resume/retry/authoring and ordinary primitive dispatch
are not exempted; all logical calls are still charged). Three actual
Host/SQLite SDK tests passed together in 2.78 seconds. An exact cancellation
of the owned active B ended that invocation once; foreign-session queries
and model-initiated operator approval were denied; native used.tool_calls=9
and all reserved/active quantities returned to zero. Tests preserve the
distinction between a cancellation request and a confirmed terminal
receipt; the fixture must cooperate with cancel rather than assert away
an unknown physical effect. A final real-model cancellation case checks
the latest exact server binary rather than re-running successful older
cases: real slow start, exact cancellation and terminal observation,
no natural completion even after its original duration, then an independent
verified fast command, no duplicate command starts.

The exact final server binary passed that additional live cancel control.
The model started the slow command, observed the start marker and running
status, invoked exact cancel against its logical handle, observed the
immediate response still running, then waited for cancelled and executed
fast. The independent verifier waited beyond the original slow command's
natural deadline, confirmed no slow completion artifact and verified
the original fast digest and exact two command starts. All eight provider
attempts settled (83,223 input / 1,740 output); 27.406s model/task wall
before the independent observer's remaining wait. One tool error is the
expected canceled primitive, not a failed model task. No duplicate command
or additional child model, zero budget accounting errors, zero residual
orphans/zombies.

Accepted real controls across the convergent candidates: default two,
guarded one, explicit ask/one-slot one, exact final-binary cancel one
(5/5 independent goals, 38 physical model attempts, 388,020 input and
12,437 output tokens, 13 exact command successes and one exact started
then canceled command). These numbers exclude the separately preserved
earlier failed/canceled trajectories and their unconfirmed provider
receipt. The final exact binary test complements the final deterministic
SDK three-case suite; the earlier default and guarded model outcomes are
not silently re-labelled as runs of the later binary. Final production
gate remains separate from model acceptance.

The initial full-workspace invocation found a stale real cgroup lifecycle
assertion that explicitly expected the third command to fail with
"two supervised owners". This was the old capacity contract, contradicted
by the already verified cancellable queue and real three-command namespace
test. It was replaced, not weakened: after two real cgroup owners enter,
the third must remain pending, leave active and durable owner counts at two,
create no ready marker, and retain its prepared scratch. Cancel the
queued third while the first two are still active, require a pre-acquisition
cancellation receipt within five seconds, verify no launch/marker and
scratch release, then preserve the existing owner cancellation, descendant
reaping, acquisition-journal and recovery checks. The exact entire real
namespace lifecycle regression passed after this test-only correction in
5.35 seconds. The initial full-workspace result is retained; the corrected
formal release gate exercises the resulting test and final server source.

The release suite also caught a real compatibility regression in the
original paused-attached-accounting HTTP fixture. A model-only child tree
was accidentally pulled into the new root live approval path. Reconciliation
after continued approval stalled for fifteen seconds; cancellation retained
the wrong outstanding weight (548870 rather than 548874). Neither assertion
was changed. The root may now retain its live approval gate only when its
existing owner contains an actual wrapped primitive; the marker derives
from the native attached driver construction, not arbitrary tool names or
model-provided arguments, and lives together with the existing cancellation
token. Ordinary model-only children retain their established durable
pause/reconciliation contract. The unchanged real nofyd fixture passed both
the continue and cancel subcases in 12.34 seconds after the correction.

A fresh V6 explicit-approval single-slot control passed with the corrected
binary: three exact command receipts, one start each, no extra command
starts, no child model calls, correct answer and dependency, zero accounting
or schema errors, all ten physical requests settled (104607 input / 2211
output), 96.588s wall. No physical overlap is expected at deliberately
limited concurrency one. Cleanup left no orphan or zombie. This V6 control
is additional to the earlier five accepted controls (six accepted controls
in all; 48 physical requests, 492627 input / 14648 output). The earlier
failed trajectories remain recorded separately.

For the distribution gate, private dynamic-assembly documents are boxed
at their deserialize-only enum boundary to prevent new stack-size disparity;
the request schema and content identity are unchanged. Three test guards
already explicitly released before awaits now use lexical scopes; assertions
are unchanged. The independent Shell oracle test is independently discoverable
by the repository standard Python unittest runner.

Final local release acceptance: strict workspace all-feature/all-target
Clippy passed. The bare Runtime build also compiled (non-gated unused-code
warnings remain in that feature combination). The complete corrected
release gate passed with 1,269 Rust test invocations, zero failures and
53 explicit ignores; this includes the 15/15 actual delegated process-tree
tests (155.99 seconds). Python ran 231 tests, 227 passed and four skipped.
The deterministic L1-L4 replay passed 7/7 with zero baseline regression;
framework-boundary, lint-ratchet and platform-weld checks passed. The
earlier full-workspace all-features attempt had 1,949 passes, one actual
outer failure (the superseded physical-capacity assertion, also printed
by the nested process) and 126 ignored; this is not represented as a green
run. Its exact corrected physical test and the final release gate passed.
The real V6 command control ran the final production source before the
release script rebuilt the Rust feature matrix; binary digests differ
between those two builds, and no byte-identical executable claim is made.
