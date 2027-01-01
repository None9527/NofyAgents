# Context Media 4.0 — close the physical lifecycle, preserve intelligence

Status: design and staged verification; base 3ca5a4d1 (Media V3, Main
Agent 0.3.17). This is kernel/Host work, not a change to the Main Agent
loop, model context budgets, Compact behavior, or the product UI.

## Invariants

- Normal inference delivers complete supported originals. Compact
  projects metadata and observations; it never establishes that an
  original is unneeded. Published history remains recallable.
- A media object is an immutable catalog identity (authority, store,
  non-reused incarnation, reference id, verified digest, source). Equal
  bytes, names, digests, or visible descriptions do not transfer access.
- Publication/retention and physical liveness are distinct. An object
  that is not published can still have a live or uncertain physical
  writer. A completed run, expired lease, or removed prompt is not proof
  that history or physical activity has ended.
- The Runtime native catalog is the only authority that can authorize
  physical reclamation. A BlobStore executes an already-authorized
  operation on its own exact incarnation, never on a workspace path.
- No automatic deletion or TTL of published evidence in this phase.

## Source audit and ownership

The existing catalog is intentionally conservative:

| Native source | What establishes the durable pin |
| --- | --- |
| Prospective job attachment | Reservation starts before any byte I/O; exact job admission publishes in its transaction. |
| Asynchronous mailbox attachment | Publication at native admission; pending/unknown/accepted input and historical acceptance remain pinned. |
| Tool-produced original | Reserved/verified while producing; exact terminal checkpoint publication, including retained source reuse. |
| Derived media | Verified descriptor binds parent reference, descriptor digest, source range/digest and transform. Parent is required evidence even when only derived view is currently visible. |
| Peer transfer | Exact native offer retains original; ACK grants recipient access; pending or unconfirmed offer is not access, but still pins. |
| Current/archived history, branches | Committed checkpoint segments, capture, evidence and exact retained branch prefix preserve source and reader proof. Compact and branch navigation do not retire them. |
| Physical read | Native MediaReadRecord records one exact holder. Only positive original reader completion releases it; a lost/aborted read stays pinned. |
| Physical write | Reserve precedes backend ingest; Verify is a content receipt, Abandon only forbids publication/late Verify. Neither Abandon nor a future being dropped proves the I/O stopped. |
| Export/migration | Database history alone is not self-contained; preserve catalog and physical bytes together, with identity, stable manifest and verified completion before activation. |

Sources: media/stage.rs, media/read.rs, media/handoff.rs, media/local.rs;
durable and network_storage media_stage/read/handoff; supervisor/media.rs;
Host media_ingress.rs; existing retention inventory and authority transport.
The existing retention inventory folds module declarations, NOT a media
liveness certificate. The private local directory guard verifies location,
not all physical writer/reader quiescence. Local ingest uses an async stream
and a blocking durable publish, so aborting its future can leave publication
in flight. Other store adapters may have different completion semantics.

## Milestones and gates

### V4.1 — exactly-once physical ingress admission

Current Reserve is intentionally replayable. It returns Reserved for
an existing ticket; stage_original_bytes currently uses that as a fresh
writer grant. Two calls with the exact same ticket can reach backend
ingest (the local create-new destination prevents overwriting a winner,
but cannot prevent duplicate physical reads/writes). A lost admission
ACK must not authorize a second physical upload.

Separate a fresh, single-use reservation for starting physical work
from the existing idempotent reservation/inspection primitive. Native
SQLite and network SQL must distinguish the winning insert from an
existing row, including racing first inserts; a duplicate cannot poll
the source. No retry based on a time limit. Keep the existing low-level
Reserve/Verify/Abandon replay contract for trusted SDK clients and
frozen data; it is not a physical grant. No new schema or hot-path scan
is needed for this step.

Tests on the shared catalog contract: concurrently submit one ticket
with independent streams, assert exactly one stream/backend action,
exact one original and Verified state; simulate admission ACK loss
by leaving Reserved and retrying the helper, assert zero source reads
and unchanged state; preserve existing verified and abandoned replay
and cross-authority rejection. All native storage and platform gates
remain required. This alone does not grant reclamation.

### V4.2 — explicit writer closure and conservative reconciliation

Define positive closure separately from verification: backend capability
must attest no more physical publication/write can occur for the exact
admitted writer. On an actual completed stream, a verified local
receipt plus closure may be recorded atomically in catalog; error or
drop without positive closure remains unknown. An aborted worker or
remote upload cannot be retired just because a Runtime lease expired.
Local platform lock/incarnation, backend close acknowledgement, or
independent process quiescence may be evidence only after proving the
actual writer lifetime; custom stores without a closure proof retain
the data. Do not convert legacy Reserved/Verified/Abandoned rows to
closed writers by migration.

Implementation boundary for V4.2:

- The single-use fresh admission persists a writer lifecycle marker. Legacy
  rows have no marker (unknown); their payload/digest remains unchanged.
- A trusted data-plane adapter can optionally return a physical completion
  acknowledgement bound to the exact ticket (authority, store, writer,
  incarnation, origin) and verified blob manifest. The default adapter
  method returns verified content only, so third-party stores do not gain
  a false closure promise.
- The local adapter attests only after flush, file sync, closing the writer
  descriptor and awaiting durable create/directory sync. A source error,
  failed write or dropped future does not synthesize a receipt. This is a
  trusted adapter contract, not a cryptographic proof that an arbitrary
  external store actually stopped writing.
- The existing native stage transaction records VerifyClosed atomically.
  An Abandon racing with backend completion may keep the verified physical
  manifest and closure receipt, but remains Abandoned; no reference revives.
  Missing or mismatched admission, writer, source or bytes cannot be upgraded.
- Closure is only one prerequisite for any later reconciliation. There is
  no GC permit, automatic expiry, or physical reclamation here. Legacy and
  uncertain writers stay retained. Older binaries rejecting the new receipt
  field fail closed; this is not a claim of downgrade compatibility.

### V4.3 — bounded diagnostic inventory and native reconciliation

First support bounded, read-only classification of catalog state,
published/unknown pins, physical hold, and unsupported proof. Return
incomplete/unknown explicitly; a bounded scan is never deletion
authority. Do not invent a giant ref-count subsystem; all Reachable
objects (including derived parents) stay retained until an explicit
session/history retirement and export contract exists. An unsubmitted
Verified reference is still usable by its producer and cannot be
treated as garbage by age. Reconciliation covers only positively
abandoned never-published stage and exact completed physical writer
with no active/uncertain holds. Unknown sources or malformed records
fail closed.

The initial native diagnostic port is a keyset-paged catalog scan: at
most one bounded page plus a lookahead record, without loading original
bytes or mutating records. It validates record and authority identity and
reports source state, writer state, verified length, and indexed observations
of unreleased read holds and peer offers. Each query observes only its own
page; concurrent insertion or updates may change the results. No global
snapshot or absence of any root is implied. A false index observation never
authorizes deletion, and the response has no deletion-eligibility flag.
Unknown or unsupported stores remain explicit. The port is trusted SDK/
operator diagnostics, not a model tool.

A later explicit native GC permit, if needed, commits a non-revivable
tombstone and exact incarnation/storage identity in the same authority
transaction after verifying closure and absence of live roots. Recheck
all admission paths at this fence so publication/holds cannot race it.
A lost deletion ACK is retried only against that tombstone and exact
incarnation; no physical deletion of real user media or workspace files
is part of V4 verification. Use isolated temporary stores to validate
crash points and replay. Published media retention policy is a distinct
product decision, not an optimization.

### Acceptance matrix

- Race first write/replay, failed insert/unknown result, stream error,
  future abort during blocking publish, success before Verify ACK.
- Race stage abandonment/publication; read acquire/release and worker
  replacement; peer offer/ACK; retained history and branch cut.
- Derived parent, pending and accepted handoff, prepared exports,
  imports and corrupt/missing evidence remain positively pinned.
- Same bytes reingested under new incarnation; late retry never deletes
  newer content. Unknown storage/backend capabilities remain retained.
- Shared SQLite/PostgreSQL/MySQL contracts, Windows/macOS/Linux native
  checks; actual model normal original-wire and Compact tests must
  remain unchanged. No artificial prompt/media budget.

### V4.1 verification evidence (local)

The shared catalog test reproduced the defect against the previous
SQLite implementation: the first input stream was deliberately held
open, the duplicate consumed one block (expected zero), and the test
failed before any hypothetical GC. The single-use admission makes the
same test pass, including simultaneous first admissions (one success),
a lost admission receipt retry (zero source polls), and existing
legacy reservation/verification behavior. Four active native SQLite
media-stage regressions passed; the two ignored real PostgreSQL/MySQL
contracts use the same fixture and require their dedicated databases.
The ordinary Host media suite passed all 16 active tests, and strict
all-features/all-targets Clippy passed Runtime and Host. No physical
reclamation was performed.

### V4.2/V4.3 verification evidence (local)

The native shared catalog fixture exercises exact closure, legacy unknown
state, single admission, abandonment racing completion, dropped/failed
writes, pagination, indexed read and peer hints, and corrupted record
rejection. A deterministic detached backend actually publishes bytes
after its caller is cancelled: the catalog remains Abandoned with no
closure proof. The finalized Runtime all-features library suite passed
192 tests (23 ignored); the Host media suite passed all 16 active tests,
and strict all-targets/all-features Clippy, formatting and repository
boundary checks passed. The ignored network cases require dedicated
PostgreSQL/MySQL fixtures and are not claimed as local successes.

Using the real local Qwen4 route, two normal-wire trials retained both
original images (6,475,703 bytes of source media per request) and
identified the requested colors correctly. The separate Compact trial
passed with four physical model calls, one explicit original-image
recall, and correct first/historical color answers. No raw original
media was deleted, and diagnostic inventory grants no deletion authority.
