# C9 P2: native history catalog and range access

Status: implementation design, December 28, 2026. P1 candidate
`e1e9bf0f` is independently under CI. No P1 gate is weakened by this
follow-on work. See [Core consolidation 2.0](core-consolidation-2.0.md)
for P0/P1 measurements and the system-level acceptance criteria.

## Goal and invariants

Eliminate repeated archive byte work **and** chain-length membership
checks from a fenced hot metadata commit, and read only the authorized
logical ranges that are actually needed. Preserve the full public
logical checkpoint, exact historical messages, media source authority,
projection/effect receipts, and existing model/task semantics.
A wider requested context is legitimate work; no fixed context size,
segment count, branch depth, or media size is introduced.

Use one native storage catalog in the existing Runtime authority.
Raw bytes are content; execution rights remain explicitly scoped.
The same content digest across owners or compositions grants neither
access nor execution/approval/effect authority.

## Minimal durable shape

Exact table names and native SQL types follow each backend's existing
naming, collision and schema rules. Use three domain relations, not
one catalog per execution mode:

1. **blob**: content digest, byte length, message count, codec/version,
   serialized logical messages. Content-addressed, immutable; decode
   verifies bytes and message count before exposing a slice. The
   serialized byte identity includes the codec/version discriminator,
   not owner, lease, or composition.
2. **node**: authenticated immutable node ID, lineage ID, absolute
   half-open message range, previous node ID and previous visible
   end, blob ID, source-range certificates. The node ID binds all
   immutable metadata. Native admission verifies byte count, exact
   continuation, predecessor authority and interval before insertion;
   node→blob and node→predecessor use positive foreign references.
   Indexed by (lineage, logical start), with unique start and end per
   lineage. Native writers never change a node or blob.
3. **root reference**: checkpoint owner, current revision, composition,
   lineage ID, manifest head ID and authorized visible end, in the same
   transaction as checkpoint root/CAS and lease fencing. A positive
   head reference prevents the authoritative head from being removed.
   Its identity must match the new-format root envelope. It is a
   referential integrity representation of that root, not a second
   independently writable source of execution truth.

An empty root may have no head; a nonempty prefix needs a valid head
and visible end. A schema foreign key prevents removal of any live
head or its predecessors/bytes; native immutability must also guard
ordinary revision/rewrite paths. External raw database administration
or corruption that bypasses constraints remains detected by verifying
the bytes when materialized; a metadata-only update must not claim
that it rehashed archive payloads.

## Lineages and range queries

Use append-only linear lineages and a relational range index rather
than a second custom tree. A lineage is an opaque identity derived
under a trusted root creation/branch/rewrite transaction; it is not
an authorization credential. A root can temporarily point directly
to a parent head with a clipped visible end before the first new
local chunk is sealed. Its new lineage then starts exactly at the
fork position. A first child node can reference the parent head
with a clipped previous visible end. An ordinary same-lineage append
requires the previous visible end to equal the predecessor end.
All writes are checked against the actual current head and expected
revision in the same transaction.

Range reads receive a checked root/owner/lease (or separately
admitted read authority) and explicit logical half-open intervals.
Use the head and visible bound, lineage index and first-node
predecessor to resolve intervals; when needed follow an ancestor
lineage only up to the immutable fork cutoff. Verify positive node
and blob identity, digest and exact coverage. A chunk straddling a
partial fork can be verified as a whole internally, but only the
authorized requested message slice is returned. Do not expose a
sibling, future suffix, or other owner via a raw blob digest or
a loose range query. Bulk full recovery walks all covered ranges
and independently reconstructs the original logical transcript.

This layout has constant root/head metadata checks on hot commits,
indexed range scans for intersecting nodes, and additional traversal
only when a request spans ancestor lineages. Measure branch-depth
cost before adding more index structures. No depth cap.

## Migration and actual repository boundaries

- The SQLite Runtime currently accepts storage schema versions 1–4
  in normal open, placement existing-only/read-only, durable transport
  inventory and retention scan; media catalog versions already have
  explicit install/probe gates. Any new storage schema must update
  **all** of those gates, not only normal startup. Do not mutate a
  retired placement. The existing placement fence enumerates tables
  and installs per-table write guards; ensure new tables are included
  in that same transaction and verify foreign-key enforcement on
  every native connection before reliance on it.
- Network Runtime's base checkpoint table is installed before
  schema PG/MYSQL statements. To use native FKs, create blobs before
  nodes, nodes before root references after checkpoint table, and
  add existing-only schema probes and guarded retirement semantics
  with the same native authority. Match PG digest key types and
  MySQL ASCII binary collations exactly. Audit native inventory and
  transport/retained scans; an unknown catalog table must not be
  silently ignored by a retention coverage claim.
- Keep physical v1 and v2 readable. A v3 root is admitted only after
  full legacy validation of the particular root's history, under its
  expected current revision and authority. Migration can happen
  lazily at that root's next native admission, not an eager all-session
  rewrite. Keep old physical data as retained compatibility inputs
  until C10 proves reclamation; don't maintain two evolving hot
  formats. A Runtime executable downgrade must fail closed on a
  new schema it cannot decode; rollback of a versioned Agent release
  within the same Runtime remains supported, and a complete logical
  export provides an explicit migration route.
- Branch creation currently validates source/fork/media then writes a
  full v1 seed at revision 0; release adoption can also update a
  full checkpoint directly. P2 must preserve those authorization
  transactions and route new-format root-reference changes through
  the same atomic storage operation. Start by retaining full seed
  fallback for legacy or arbitrary logical imports; a verified
  native branch may reuse a clipped manifest head without copying,
  after independent prefix equality and exact source proof.
- Existing immutable media references and approval/effect ledgers remain
  separate. Runtime retention coverage, snapshot export/copy, rollback,
  media publication, raw evidence and pending physical-model/tool
  operations must be compatible with the root format before enabling
  normal v3 writes.

## Implementation sequence and gates

1. Implement shared immutable chunk/node/head identities, exact
   append/fork/range invariants and malicious collision/interval proof
   tests; use actual Runtime Message encoding, not a substitute
   transcript type. Decide schema/install/probe/transport coverage
   before writing production v3 roots.
2. Implement native tables plus transactional admission in SQLite and
   both SQL network adapters, including protected positive references,
   immutable native APIs, migration and root CAS. Actual three-database
   tests check missing predecessor/chunk, stale lease/root, wrong owner
   and composition, foreign/future ranges, arbitrary public rewrite,
   reopen and duplicate CAS. No independent preference flag or
   user-facing budget configuration.
3. Move native historical range projection and evidence readers onto
   this authority-scoped reader; preserve explicit full-materialization
   compatibility for public SDK and heterogeneous plugins. Fix
   genuinely unchanged pending model request material through the
   same immutable-artifact reference principle only where the measured
   request path requires it; never reconstruct a different request
   after unknown external effects.
4. Measure fixed 100MiB with 1/10/100/1000+ nodes, fixed narrow range over
   1/10/100MiB, actual physical bytes and lookup work plus latency.
   Require exact full exports and crash/restart, mid-turn model
   switch, tool result, compact/evidence, media and branch fixtures.
   Run three OS CI, actual SQLite/PG/MySQL, and real multi-domain
   long-horizon tasks. Optimize actual intelligence and task friction,
   not artificial context shrinkage.
5. C10 can authorize physical collection only after positive reachability
   includes current/historical/branch/export roots, pending and accepted
   peer handoffs, unknown effects, tool staging, derivation parents,
   and active read holds. Until that gate no automated physical
   reclamation or deletion policy is enabled.

### Concrete codec and interval checks

Use checked unsigned logical indices (persist only representable
nonnegative database integers). Hash the actual versioned chunk wire
and immutable node wire, not a text summary or a lossy map.
Columns used for range indexing and reference constraints must agree
with the verified immutable node wire. A digest read is not a
permission check. Only an already authorized root reader may use
the private physical blob lookup.

A head with no node has visible end zero. Otherwise it references a
node whose end is at or above the head's visible end. A regular
append in the same lineage advances from the exact previous end; a
clipped predecessor is legal only on admission of a new lineage by
the existing branch authority. The new interval starts at the exact
old authorized visible end; its length must equal the decoded chunk
message count. The preceding bound strictly decreases when traversing
backward, so invalid cycles cannot be accepted. A root's active tail
remains after its manifest visible end. Full rewrite starts a new
lineage and invalidates the previous seal.

For the current lineage, retrieve only nodes intersecting the requested
interval, bounded above by the admitted head's node end and visible
end. Check contiguous exact interval coverage before returning messages.
If the range predates the first node of the current lineage, read
that first node's authenticated predecessor and clipped bound,
then resolve the remaining ancestor interval. Native unique lineage
start/end and serialized append CAS ensure there is no sibling in
that linear lineage; do not trust a query's sort order alone. Never
return unused suffix bytes of a verified fork-straddling chunk.

DB-side immutable-row UPDATE defenses should follow each existing
backend's migration and trigger conventions, and positive references
should use non-cascading deletion constraints. SQLite native
connections must explicitly verify foreign-key enforcement before
depending on it. The existing placement/fencing triggers and
external storage schema probes are a separate layer and remain
required. C10 may later add exact deletion permits for unreachable
rows; the absence of a current root alone is not a permit.

## Convergence checkpoint (2026-12-28)

The release boundary is a single canonical v3 sealed write path, existing
logical v1 SDK and verified v1/v2 physical recovery/migration, atomic native
root references, and indexed private range materialization. Ordinary complete
turns can seal immutable chunks; oversized individual messages remain intact.
No dual native seal/write path, no automatic deletion, no model-context hard cap.

Current public full snapshots and the live Agent state still materialize full
logical messages; the constant-size metadata commit is not an end-to-end lazy
Agent or a reduced model request. Existing authorized branch seed behavior stays
intact; sharing a clipped catalog lineage between production branches and a
new lazy LiveState are deferred until actual profiling justifies them. The
private lineage/fork fault fixtures verify the storage contract without
claiming production branch sharing. Freeze feature expansion and close the
SQLite, network, host, migration, recovery, lint and three-platform gates first.
