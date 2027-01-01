# C14: dependency and shared-decision convergence

Baseline: C12+C13 main, 91a8f3c0. No product feature expansion.

## Native SDK boundary

- Existing default SDK and Host retain Rhai for frozen scripted protocol and
  code modules. Consumers using nofy-agent-executors with
  default-features=false link the native protocol execution path without Rhai.
  A scripted or hybrid protocol must fail explicitly at load in that build;
  it is never silently reinterpreted as a new native protocol.
- One bounded Serde visitor serves both paths. The optional allocation guard
  retains cumulative invocation accounting, including across concatenated
  objects, and the prior public Rhai parser functions forward to it.
  No new message, media, token or execution budget is introduced.
- verify-native-sdk.py builds a real transient downstream consumer using the
  repository lockfile dependency versions rather than the workspace dev
  dependency graph. Chat Completions, Responses and Messages exercise
  admit/request, SSE state reduction and finish without script source.
  The full build additionally compares exact frozen legacy responses.
- The native-only claim is about the model SDK. The resident Host deliberately
  retains its script and local metadata capabilities; it is not claimed to
  be interpreter-free or SQLite-free.

## Source and storage convergence

- Two byte-identical 413-line legacy common.rhai copies are removed.
  Artifact entry names and concatenation order remain unchanged. The
  self-contained published packages and eight embedded examples retain
  their original bytes. The shared official provider settings and connection
  schemas have a canonical editing source with explicit synchronization;
  their emitted package-local copies must remain self-contained.
- Branch media view/prefix and fork-turn sequence decisions, historical
  media grant dispatch, reclamation hold/offer predicates, and history
  range collection and statistics converge on existing Runtime contracts.
  SQLite and network SQL, transaction/lease authority, immutable ancestor
  lock scope, physical holds and catalog query order remain local.
- Coverage targets: source identity, numeric boundaries, cumulative parser
  allocation, malformed script load, fork before/at/after cut, media read
  and retention, lazy range coverage and exact history. The real PG/MySQL
  backend contract remains mandatory in CI.

Do not count generated self-contained schema copies as removable production
code. This stage removes duplicate maintenance and decision paths, not the
necessity for platform and backend-specific I/O. Follow-up extraction must
demonstrate net simplification without introducing parallel storage authority.

## Local verification

On WSL, the distinct normal dependency graph entries are 183 (full build)
versus 173 (native-only); the latter has no Rhai. The transient consumer
ran all three source-free streaming protocols, while the full build ran the
same responses for the unchanged frozen scripts. The old default remains
compatible. Runtime 214 tests, Executor 56, provider/foundation/context 58,
Host media 16, durable storage 8, protocol Host 14, Main Agent 8 and Python 213 tests
passed locally, with the existing external/live and backend fixtures
reported separately as ignored. Full strict Clippy and lint ratchets passed.

Native-only Runtime already emits feature-specific unused-code warnings:
this is not a new claim that the entire resident Host is interpreter-free
or that the generic Runtime layer is fully independent of SQLite.
