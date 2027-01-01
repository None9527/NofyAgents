# Context 2.1: 不可变原始媒体证据、动态可逆上下文

Status: Context 2.1 implementation begins from frozen M3 d6c3b441; the CI candidate remains unchanged. This document states the target boundary and acceptance gates, not completed functionality.

## Existing boundaries and deliberate non-reuse

- nofy-agent-runtime/artifact.rs ArtifactBundle and nofy-agent-host loader/artifacts.rs ArtifactStore are versioned source packages (UTF-8, 2 MiB total); a media blob is not software source or a Release module. Keep source artifact identity and quotas unchanged.
- model.rs InputPart today only Text/Image(url). Host sessions/runs parse PendingInterjection<InputPart>; inline data URLs may embed large raw bytes. Message::Tool arbitrary JSON, nofy-tool TypedToolOutput/ContentBlock are distinct provenance layers. Don't find/convert arbitrary strings by a broad regex; only typed binary, declared attachments, structurally valid canonical data URLs or explicitly authorized parse/materialization.
- C3 context_policy/history_segments.rs is a transactional immutable history segment/prefix keyed by owner, composition, position and digest. Its logical Checkpoint remains v1. Avoid storing raw multimedia base64 in root/segment/messages or repeatedly hashing it for every turn. Preserve old v1 exact logical history; migration of legacy inline data must be explicit, lossless and independently verified.
- context_policy/scope.rs currently refuses a UserParts group containing image rather than silently compress it. active.rs visible_source_message excludes non-text model output. Context_evidence tool uses scoped read-only original evidence ID/digest and text pagination, never grants filesystem access. Extend authorized evidence query semantics rather than give the model unrestricted blob path access.
- Runtime authority is independent of UI and generic source package, permit same SDK and third-party Agents; Main decides when/what to look at and whether to reuse media.

## Contracts: minimum deterministic boundary

A. Physical immutable bytes: content digest over raw bytes, length, verified range and stable incarnation locator. Storage is streamed/chunked; per-object/chunk safety is operational resource protection, not an LLM context budget. No base64 for durable object storage. A content hash is neither an access token nor a provider file ID.
B. Reference/provenance: unguessable ref id bound to owning/contributing session/root/run, source event/input/message/tool call and index, MIME and parser facts; distinguish observed original bytes, unmaterialized external URL, inferred summary and derivative. Equal hash across security domains must not imply read authority.
C. Projection: typed ref in new logical inputs/results or explicitly certified lossless legacy import. Actual model-visible projection preserves source order and role, record derivation/selector/adapter scope. Bytes remain stored; context builder may include actual media when needed. Recorded original identity cannot depend on current LLM provider, preview or resolution. Adapter alone can materialize known wire forms (inline, file ID, native video, audio, document); no invented support.
C.1 View identity: byte-perfect original recovery is necessary, not sufficient for semantic evidence recovery. Bind each requested/generated view and resulting observation to the original scoped reference, source digest, named coordinate space (encoded pixels or orientation-normalized displayed pixels), source and view dimensions, explicit transform/order (orientation, crop, resize), and produced view digest when exact replay is needed. Bounds and selector meaning must be stable across Compact, Host restart and route change. Provider resizing or remote file handles are separate transport facts, not evidence identity. Original metadata is queried against original bytes; absent metadata on a stripped preview says nothing about the original. Reuse native evidence/receipt records; no extra ordinary-turn inference or separate provenance service.
D. Governance: current unresolved input/first-observation tool result is protected until a confirmed semantic model response consumes it, not merely inserted in request or bytes sent with unknown outcome. Omitted prior media visible as typed metadata/navigation, recoverable through authorized evidence. User-supplied media must not silently become an LLM summary. Agent can explicitly recover original or page/region/time/audio/frame segment and choose resolution; unsupported media/route reported as typed capability degradation.
E. Model-provider ephemeral handles: tuple of storage object version, route/credential scope, remote ID, expiry and upload/recovery receipt. No shared provider handles across unrelated credentials; stale handles refresh from immutable source if authorized. Remote cleanup independently scheduled, never tombstones local primary object. File IDs are transmission savings, not zero model input cost.

## Data/lifecycle and permissions

Keep bytes data plane pluggable (filesystem implementing durable streaming I/O for three local OSes, DB/object-store implementations as appropriate); metadata/ref index/lease and checkpoint reachability are an authority transaction in whichever SQLite/Postgres/MySQL is installed. Bytes are written under a unique immutable incarnation locator and verified before publishing reference. Atomic metadata reference/checkpoint publication owns CAS and lineage; failed CAS leaves an unreachable staging object, not a visible false reference. Rollback/import, pending model/tool dispatch, history segment/manifest, execution records/events and branch/session/release references participate in reachability. Reference export/branch copy is explicit authorized duplication, never automatic because a digest exists.

The first migration adds a version-2 media-object catalog inside the same RuntimeAuthority database, not an independent storage authority. A writer reserves its exact incarnation and writer identity before durable bytes are written, and confirms the immutable manifest only once. Reserved, verified, and abandoned staging are not model-visible references; abandonment keeps any previously confirmed receipt and cannot be reversed. A late writer after abandonment may leave orphan bytes but can never publish a reachable object; cleanup must fence the original writer or retain a tombstone for repeated reconciliation. Missing a marked v2 catalog is corruption, never an excuse to recreate an empty catalog. Version-1 logical checkpoints remain unchanged.

Job input publication is now explicit: a staged writer reserves a prospective run/thread and original attachment position, independently generates the opaque reference ID, and verifies original bytes. The actual job queue insertion atomically moves matching verified stages to reachable; a failed second reference or later job admission rollback preserves all previous staged states. Stored input includes only the descriptor (ref ID, declared MIME, original digest and byte length), not writer or physical locator. Replays verify reachable state instead of minting a replacement. A reachable stage cannot be abandoned. The model dispatcher explicitly refuses to bill an unmaterialized typed reference until the authorized view/materializer is installed. Other input paths, including mailbox, remain rejected until their own source admission is integrated.

States: staging -> verified -> reachable -> deletion_pending -> physically deleted. A live reference or operation lease prevents deletion_pending; readers hold lease scoped to original ref, not a global file path. The deletion permit is fenced to a specific physical incarnation and non-reused locator. If delete(gen1) succeeded but ACK lost, a newly ingested equal digest becomes gen2; stale retry delete(gen1) cannot delete gen2. GC cannot treat a metadata recheck alone as sufficient or treat expiry as authority to delete still reachable bytes. Never destroy raw object if derivative cache evicted. Lease protects liveness and isn't read authorization. An authorized read must revalidate reference lineage and requested selector before pinning; GC, import, retention and external file handles never expand permission.

## Execution paths and acceptance

- Normal text path no media upload, extra context projection, LLM or GC call in hot turn. Typed media ingested once, streamed; no re-encoding for every model request when unchanged. Ordinary current image use preserves native detail and can avoid any extra LLM. Old history projection can reference exact originals without including huge strings in the compaction prompt.
- Metadata and derivative adapters are replaceable. Deterministic safe initial extraction where supported (MIME/size/dimensions/page count/duration), not universal fixed-rate sampling. Preserve no loss original; route/model can select low-res preview, full image, PDF page ranges, video frame/time ranges with explicit time coordinates, audio ranges. Prohibit no semantic access merely to optimize cost.
- Tool reads/calls must preserve original result identity and typed side-effect receipts. If nested JSON has base64 fields with declared media semantics, keep original structured contract/digest and use typed reference projection; arbitrary text is not rewritten heuristically. Large text read via bytes/lines with traceable digest; if file/URL source changes, revision differs, cannot claim original exact.
- Evidence test suite: mixed text/image/video/PDF/log + nested typed result; large base64 not present in compaction input; same image current input remains available; two 4.25s 102-frame clips with marker exclusively frames50–52 vs no marker and same 1Hz previews require full-rate range recovery after compaction/restart; cross-router provider ID expiry, cross-branch unauthorized read rejected, retained context can read; same-digest reingest after stale gen1 delete ACK; cancelled/unknown model/tool retain source; zero extra model calls for text ordinary path.
- Deterministic geometric regression: asymmetric orientation-6 JPEG with two differently colored corner markers in encoded/displayed coordinates; the same numeric upper-left box intentionally selects different pixels in those coordinate systems. Assert exact selector mapping and crop pixels after Compact/restart and mock route swap. Freeze produced view identity independently from provider-driven resize. Remove one original EXIF field from a preview and prove the authorized original-metadata query still returns the field (or reports parser capability explicitly), never a false absence. Run offline before real model trials; this is a future acceptance gate, not a diagnosed current crop bug.
- Compare end-to-end quality/verified evidence recovery, actual selected region precision, task completion, repeated reads, tokens per modality (provider reports vs estimate, unknown not 0), wire bytes, peak RSS, wall time, intervention. No fixed 16K surrogate benchmark. Test SQLite/network backend contract parity, Windows/macOS/Linux physical adapters, cross-gateway native capability only when genuinely supported.

## Recommended staged implementation

1. Data/reference/lease/GC contracts, native streaming local backend plus portable metadata integration and fault-injection. Stable public API; no product changes before closed lifecycle proofs.
2. Ingest typed media via Host/Tool boundary with exact source/lineage, current observation semantics and driver-capability resolution. SDK extension, migration test, no duplicate inline primary.
3. Projection and evidence read tool through existing context policy; model chooses selector, no hardcoded intelligence; old media scopes become eligible only with recoverability proof.
4. Real multimodal end-to-end eval + performance, three-platform/backends. Keep optional provider remote file adapters separate. No UI in scope.

### Original job read admission (native schema 3)

The first read capability deliberately accepts only the original running
job's exact attachment and a live worker lease for that job's thread key.
The authority verifies the persisted job submission digest, source position,
opaque reference, declared MIME, original digest/length and reachable
incarnation in the same transaction that acquires a raw half-open range
hold. Identical bytes and references in another job, another attachment
position, a queued job, a stale lease or another lease key grant no access.

A small separate native read catalog stores immutable reader identity,
job digest, source, lease key/owner/fence, incarnation and range. Its
index is by incarnation and release state; it does not clone the chunk
manifest into each reader. Exact acquisition replay observes the original hold without minting a
second usable reader; if its grant ACK was lost, allocate a fresh reader ID
and retain the original hold until proof of quiescence. A changed request or retired/released ID can
never revive the hold. Release records only the original reader's completion
and is idempotent, even if that reader's lease has ended. Elapsed lease
time alone never drops a physical hold or releases a newer reader.

SQLite upgrades schema 1/2 to 3 transactionally; network authority
migration serializes the same additive change under the original marker.
A marked missing reader catalog is corruption, not a fresh database.
No media garbage collection path is installed yet, and a grant is a
trusted Host/storage handle, not a tool permission. Read access across
historical turns, branches and provider-specific materialization still
requires lineage and lifecycle verification. No text-only job touches a
media reader table.

### Next integration boundary: native materialization

The durable PendingModel request and historical checkpoint keep typed
references and original source metadata. Raw byte materialization belongs
to the trusted model dispatch path and its registered store/codec binding,
not to the compaction script or a new Agent context policy that overwrites
the transcript. The resolved route must declare supported representation;
unsupported image/audio/video/PDF is a capability observation, not silent
text substitution. Before billing, an authorized materializer acquires one
original source reader and verifies the exact bytes in the requested view.
It releases the reader only after physical byte work ends; an outstanding
hold after an uncertain reader exit remains pinned.

The original logical request identity continues to bind immutable reference
and view semantics. Route-specific encoded bytes, upload IDs and expiry
are physical request/transport evidence. A replay must either materialize
the same verified source/view or refuse before provider dispatch; it must
not substitute a newly mutable path or a generated summary. First-observation
and historical retrieval permissions remain separate. Same-thread historical
and explicit branch grants require committed lineage validation before
they can participate in automatic materialization.

Existing text-only request construction, meter admission and native
protocol codecs remain unchanged on the ordinary path. This is a
model-facing projection over the existing evidence authority, not an
extra reasoning model, blanket media budget or vendor-locked kernel.

### Implemented original-image wire slice (not historical/media GC acceptance)

The initial job worker now installs a private live source binding from the
actual committed job submission and its own fenced lease. The Host/SDK may
supply a trusted byte-store resolver, but it cannot manufacture access by
registering a storage backend or by copying a digest. The runtime checks
both run and thread identities; inherited child contexts cannot claim their
parent's original sources. The normal initial-input checkpoint is committed
and acknowledged before an adapter can obtain a read hold.

The logical request, model router, native journal fingerprint and compaction
history retain typed media references. The ordinary model dispatch boundary
requires an explicit adapter media contract before resource admission.
Only official native codecs with the native request projection and declared
image-input capability materialize original images in this slice. Their
transport-side reader acquires a new one-use durable hold, resolves the
catalog-issued store identity, independently verifies complete original byte
length and SHA-256, and releases only after the physical byte stream has
ended or reached a known quiescent boundary. An aborted in-flight read
retains its hold. Temporary bytes are encoded in the native transport path,
not in the logical request or repeated Rhai control-state tree.

Routers match typed image intent; incompatible backup routes are skipped
instead of silently substituting text or charging for an impossible model
call. The legacy image/context omission fallback cannot strip a request
containing typed sources. Unsupported modalities, missing bindings and
capacity violations fail explicitly. The existing adapter wire capacity is
enforced on encoded bytes; it is not a model context-window policy.

The local integration fixture uses a real submitted-job worker, reopened
SQLite authority and reopened immutable store, and exact original PNG bytes.
The three official native protocol loopbacks each receive the original bytes
once; while the Chat Completions provider is deliberately blocked after
acceptance, the persisted pending request is inspected and contains the
typed reference, not base64. Final checkpoints retain that same original
reference. The fixture does not claim real visual recognition quality,
historical attachment resolution, resumable cross-branch access or deletion
safety; those are distinct gates. No caching of arbitrary encoded variants
or full-video materialization has been added. Unknown physical retirement
remains pinned rather than deleting based on elapsed time.

Next: use the same native authority for prior same-thread committed sources,
with a distinct original-source proof and the current active reader lease.
A closed source must precede the active job and belong to its exact thread
identity; branch copies require their own validated lineage, not content hash
equality. Keep semantic selection separate: a compact prompt may refer to
the original source and verified views, but must never include the raw
media by default. Native evidence retrieval should recover the exact view
only when requested. GC is deferred until complete live reachability and
physical reader/writer retirement are established across all these paths.

### Same-thread historical original (native reader proof)

Historical original-byte reads use a separate request carrying the active
reader job/thread, exact reference, range and fresh read identity. The native
authority resolves the original job/index from the immutable catalog ticket,
not from caller-supplied source coordinates. In one lease-fenced transaction,
the current reader must be the active, acknowledged Running job, and the
source must be an earlier Closed job in the exact same thread key and thread
identity. The source descriptor must still match the original accepted
attachment at the recorded position and reachable incarnation. Content
equality alone remains insufficient. The read record keeps the source
submission digest and additionally binds the later reader run/digest; older
v3 original-read records omit this additive field, preserving serialization
and digest identity. Acquisition replay and release fences remain identical.

The supervisor permits prior references from its already-loaded authoritative
fenced checkpoint (not arbitrary IDs in a generated request). A later
text-only job can retain and use the prior original through the same wire
adapter; raw bytes are never part of the durable user/tool history. Cross-
thread/branch inheritance still needs an independent lineage contract.

The local real-model acceptance uses a generated 224×224 red/blue split PNG
and the existing WSL RTX 5090 Qwen4-35B-A3B NVFP4 NInfer endpoint. Through a
real Nofy submitted job and native Chat Completions model journal, the first
turn asked only for the left color and returned Red; a subsequent text-only
job asked for the previously attached right color and returned Blue. The
two-turn test completed in 1.14 seconds, with the original reference retained
and no Base64 in the checkpoint. Three native protocol loopbacks separately
assert exact original wire bytes once per turn, both current and historical.
This verifies the implemented capability, not general visual understanding
or long-context compaction quality. The real-model test is explicit/ignored
for ordinary deterministic CI. The fixture is generated locally, not private
user media.

### Compact metadata projection and exact original recall

The tool/model-facing content contract now includes a typed media descriptor,
not an inline image payload. It carries original identity and size but no
permission. Native adapters validate the descriptor against the existing
active run's admitted current/retained source map and catalog read hold.
For a tool result only the explicit typed model-output block list is
interpreted; arbitrary nested business JSON is not searched for media IDs.

A source-preserving indexed context policy can opt into media-bearing
historical scopes. It retains the exact original message, source digest and
artifact descriptor; the compact evaluator receives metadata and navigation
text. Legacy inline image URLs/data URIs and explicitly typed binary resource
blocks are withheld from compact inputs, not erased from durable history.
Legacy destructive policies decline media-bearing compaction rather than
silently drop attachments. The ordinary main model view still receives
authorized current media, without fixed resizing or forced selection.
The read-only context_evidence operation=media selects a certified source
digest, relative message and optional exact content-part index. The tool's
durable receipt carries a typed descriptor. The native adapter materializes
only that selected original for the actual model wire; it never places the
encoded payload in the receipt or checkpoint. Cross-thread source lookup
remains forbidden without explicit lineage proof.

The local NInfer Qwen4-35B-A3B visual integration tested the real context
program (compact.rhai), real context_evidence tool, actual submitted jobs,
native Chat Completions, and an instrumented localhost HTTP relay that
captured the actual inference requests in memory. The first turn asked
only for the left color (Red). The next explicit /compact turn summarized
the earlier session using text plus metadata, not the original PNG; then
the model invoked the retained-media tool and correctly recovered Blue
from the right half of the original. Four physical requests, of which
exactly one re-materialized the image after compaction; 3.95 seconds
end-to-end. The final durable checkpoint preserved the original typed
source and typed retrieval receipt and contained no base64. A prior
experiment used an artificially small 512-token summarization output
limit and failed with a confirmed provider completion_length (813 input,
512 output, 1 physical request). That result is retained as a failure;
the successful run used the existing ordinary 4096-token compaction
model-settings default. The known settled length-discard case now has an independent recovery
test. The context sampler accepts only a native local physical failure
with confirmed observed usage and no uncertain or hosted side effects.
If the optional summary is unusable, the runtime retains the original
context, completes that projection attempt without creating a historical
scope, and continues the task without silently repeating the failed
summary. The accounting event and checkpoint carry the actual settled
usage; replay must corroborate the same physical receipt and cannot
dispatch again. An ambiguous provider or tool effect remains unresolved.
The real 512-token test now returns Red then Blue using the retained
original, with three physical requests in 2.47 seconds, rather than
retrying the summary. The deterministic native regression checks actual
wire request count, retained typed original, and absence of base64 in
the checkpoint. Metered and unmetered SQLite reopen tests separately
verify receipt identity, one-time usage and refusal of ambiguous effects.

The sole active source preset candidate is main-agent@0.3.14, importing
context-compaction@0.3.6 with historical media projection and original
media evidence explicitly enabled. Frozen older compositions retain
their original configuration; the new media selection option is not an
implicit second main agent. This is a positive real-model smoke test, not
a broad visual intelligence benchmark. Further work includes mixed media
and long-running tasks, exact selected views/ranges and explicit branch
lineage, provider-compatible caching, and fully proven reachability/GC.

### Managed Host ingress (initial job-owned originals)

The ordinary Host now provides a native streaming producer without a custom
test resolver. Trusted in-process SDK callers choose the prospective run and
thread identities and original attachment index, then stage the byte stream.
The Host reserves a fresh writer/incarnation in the same Runtime authority
before reading any input, writes and verifies the original through the local
blob store, and returns the typed descriptor. The descriptor becomes reachable
only when the matching job submission is accepted in its existing atomic
transaction. The producer does not receive the write ticket or physical path.
The caller may supply a deployment-specific byte cap; the default does not
tie physical evidence size to model-window or compact limits.

The managed local directory has a private, bounded, atomic identity marker
independent of the database name, placement or network authority. Reopening
reuses its identity; unrelated directories receive distinct identities. An
invalid marker or a missing marker beside existing originals fails closed.
The default resolver can resolve only that identity. A custom resolver overrides
the default and intentionally disables this producer, so no bytes are staged
into an inaccessible local store.

The execution/history guard covers staging and the canonical Runtime owns the
reservation and verification. A dropped future or uncertain I/O/verification
result is not proof that a writer is gone: the reserved object stays pinned,
with no elapsed-time deletion or automatic publish. Failed or lost stage calls
may leave unreachable reservations. This is deliberately not an idempotent
remote upload API; future transport retries need an exact operation identity
and reconciliation contract. Physical GC, cross-Host transfer of referenced
bytes and branch lineage remain separate work. A database snapshot alone is
not a self-contained copy of the media store.

The managed Host contract has been exercised with both an exact-wire local
HTTP fixture and the real WSL RTX 5090 Qwen4-35B-A3B visual endpoint. It stages
the image in chunks, rejects a different run/thread and a different attachment
position without creating a job, admits the correct session, reopens the
ordinary Host before the first turn, then reopens again for a text-only second
turn. The model correctly identifies Red and Blue from the two sides of one
original in two physical requests (2.68 seconds in the live smoke test).
Captured wires each contain the exact original once; the checkpoint retains
only the reference. The default-store identity, distinct directory identities,
missing/corrupt marker refusal, custom-resolver refusal without polling the
stream, and explicit ingest-cap failure are independently tested.

### Session forks and rewinds (original job media)

Media provenance follows the committed branch, not the descriptor's hash or
its presence in arbitrary model context. At fork admission the native
transaction checks the exact saved source turn, source prefix, policy and
target composition. Each distinct typed media reference in that prefix must
resolve to a published original job attachment, with the originating closed
job and its exact session membership. If the parent itself inherited an
original, the same ancestry proof applies before the branch is admitted.

A later worker still has to own its active reader lease. Same-thread history
keeps the existing fast path. Cross-thread original reads independently
verify the existing immutable branch and command receipts, source execution
digest, precise copied message prefix, seed checkpoint digest, target root
identity, and the original source job's membership and order at each
ancestor. An unrelated thread, a later original outside the rewind boundary,
or a forged descriptor cannot grant access even when its bytes are identical.
The resulting physical hold uses the existing reader and writer identity
contract and no new database tables or model calls. Raw bytes stay in the
original store, and neither branch message history nor checkpoint is a second
blob copy. The read path does not acquire foreign session writer locks.
This first branch path is proof-first: it checks committed lineage on demand;
for very deep histories profile the incremental cost before introducing an
indexed, authority-owned inheritance projection. The existing maximum session
lineage depth is unchanged. No new context or media budget is added.

Acceptance must cover real Host forks, nested rewinds, Host reopen, exact
wire originals and a distinct ticket with identical bytes outside the
selected prefix. The latter must be rejected by the active native catalog
while the retained original is readable. SQLite, PostgreSQL and MySQL use
the same proof invariants and existing versioned branch receipts.
Mailbox and tool-result producers remain a separate source-admission
boundary; support for them cannot be inferred from job-origin inheritance.

### Next boundary: asynchronous and tool producers (design, not implemented)

Do not make a mailbox upload or tool output pretend to be an initial job
attachment. Introduce one source algebra at the existing catalog boundary:
job (current serialized shape preserved), mailbox (exact InputAddress,
input_id, kind, attachment index), and tool (exact runtime operation ID,
owning run/thread/call, frozen dispatch identity and output location). The
opaque reference and immutable byte store remain producer-independent.
Tagged new source variants must not change the old job ticket/receipt digest.
Only the Host/SDK trusted producer can reserve before reading bytes. Existing
job convenience APIs should delegate to the same source machinery rather than
maintain a parallel catalog or independent ownership scheme.

- Mailbox: stage before enqueue, publish/refuse atomically with exact
  MailEnvelope identity and sequence. Reachability for storage is distinct
  from permission to read. The reader must prove native Delivered (not just
  the checkpoint's delivered map, which also contains rejected IDs), exact
  accepted sequence/digest/address and matching raw capture/message lineage.
  Claim -> checkpointed raw input and transformed view -> acknowledge is
  the existing commit sequence. A hook may select or omit exact authorized
  descriptors but not introduce new references. A dropped stream, cancelled
  input, denied hook or unacknowledged claim is not proof of consumption or
  permission. Continue after restart with the same unacknowledged receipt.
- Tool: a trusted execution adapter receives the existing operation identity,
  not an arbitrary model-supplied ID. The terminal typed output owns exact
  reference positions and publication; receipt replay must recover it
  without writing bytes again. Uncertain operations remain unreconciled and
  cannot publish false results. Ordinary inline text or business JSON must
  not be scanned heuristically for base64 or media IDs. Model-facing selection
  does not grant permission to read another tool's evidence.
- Both: the live reader must gain newly committed sources without restarting
  the worker or rebinding the model route. An original/source-specific native
  receipt and active reader fence are required before materializing bytes.
  Carry the same source proof through later turns and branch inheritance;
  no new independent Host database or implicit privilege for Main Agent.
  Do not treat the checkpoint cache or a model-generated descriptor as the
  authority. Preserve the ordinary text path and prohibit extra LLM rounds
  just to register or resolve evidence. Verify on the full actual lifecycle,
  including failed enqueue/output, rejection, hook transformation, duplicate
  receipt, kill/reopen, branch truncation and cancellation.

### In-turn mailbox media: root Agent producer

The stage ticket now has a disjoint source origin (legacy initial job or
mailbox address/ID/kind/index). The job JSON shape and its digest are unchanged.
Both producers reuse the same catalog row and native publication primitive,
with reachability committed atomically with their native admission. Mailbox
retry verifies the existing reachable reference, never uploads or publishes
another incarnation. The envelope remains small metadata, not raw bytes.

Reachability is not delivery. The original mailbox claim is checkpointed,
including exact raw capture and the accepted view. A hook can select or
omit references from this input; it cannot introduce or duplicate a reference.
The native acknowledgement transaction loads the exact recipient checkpoint
once, verifies the pending acknowledgement, receipt sequence/digest and
unique raw capture, and binds a small immutable acceptance certificate to
the existing stage row (checkpoint revision, input digest, raw/view digests).
A Delivered retry checks the existing certificate without creating a new one.
A rejection or unacknowledged/pending input is not an accepted media source.
All native read grants verify the current reader lease, typed source, exact
original descriptor, native Delivered status and acceptance receipt; they
share the existing physical read hold and stream retirement lifecycle.
No database table or second catalog is introduced. Later same-thread reads
and committed branch inheritance use the established job order and prefix
proof, with the mailbox receipt as source evidence.

The root reader is installed even for a text-only initial job where the
catalog and resolver are available. It gains exactly accepted media after
native ACK without rebinding the model route, restart, or LLM registration
call. Checkpoint reconstruction retains the actual admitted original and
accepted raw input captures; the live map is a visibility cache, not
authority. The byte store is still independent of the producer.

Validation: ordinary Host, exact-wire loopback and real RTX 5090 Qwen4
35B-A3B visual requests; image A -> in-flight user correction with image B,
same-ID replay, changed answer, subsequent text-only turn after Host reopen
and cross-session fork. Additional deterministic and real-Qwen variants hold
a harmless tool effect, submit B during the outstanding tool, then pause at
the existing before-model gate after durable acceptance; rebuild the Host,
replay the original input ID, and resolve the same gate. Independently
check that the first frozen request has A but never B, the successor contains
B exactly once after the settled tool result, and the tool effect runs once.
This is a deliberate recoverable gate, not a claimed process-crash test.
Network backend tests use the same ordinary Host fixtures with real PostgreSQL
and MySQL in CI. Attached child Agents derive their own private reader when they enter
their invocation after native child admission. Their visibility cache uses
only their own checkpoint, not parent or peer context. The live root lease
fences the actual native recipient; a child-addressed request is independently
checked against the exact running attached record and its same-address
acceptance certificate. The ack transaction validates the native recipient
checkpoint key, composition and run identity. Root and peer readers cannot
materialize a child source solely by obtaining its opaque descriptor.
Ordinary Host validation covers a workflow whose first child receives a new
image while running and whose second child cannot acquire or read it, including
real Qwen4 inference (three physical calls, 1.63 seconds). Tool-produced media
and derived representations remain separate implementation boundaries.

### Agent tool originals: exact terminal checkpoint publication

A third disjoint source variant identifies the actual root/child address,
operation ID, call ID, frozen tool revision and dispatch fingerprint, tool
name, and model-output block index. The same immutable byte stage and
physical hold records serve all three producers. Legacy job and mailbox
source/receipt representations are unchanged. A tool obtains a private
writer only after native operation admission and from its own in-flight
Agent invocation. The writer is not an inherited parent capability and
cannot accept caller-supplied operation identities. A writable store binding
is explicit; read-only resolvers and standalone SDK adapters do not acquire
one automatically.

The trusted terminal dispatch exposes a typed Media block, not arbitrary
JSON with a guessed base64 key. A small ToolMediaCommit is made from the
actual terminal output and passed to the native checkpoint CAS. SQLite and
network stores independently validate the exact previous in-flight
checkpoint, run/recipient, frozen composition/tool revision, operation
identity and result digest, and exact typed source block positions. The
source is published with its immutable terminal acceptance certificate in
the *same transaction* as the paired new checkpoint. Any mismatched slot,
digest, lease or checkpoint aborts publication. The normal checkpoint and
budget/operation settlement remain the authorities; no serialized second
journal, per-turn marker, or new database table is introduced. The raw blob
may be pinned but unreachable if a tool never settles. Receipt replay uses
the original descriptor; it cannot write bytes a second time or mint an
unconfirmed result. The live reader registers an accepted source only
after the CAS succeeds. Reopened readers seed only their exact checkpoint,
including explicit typed tool results; inherited session branches prove the
same exact copied prefix and source root. Separate child recipients cannot
implicitly read one another's originals.

Native tool adapters may stream originals directly with stage_tool_media.
The MCP adapter additionally replaces the binary data field of validated
image content blocks with a durable typed reference (structuredContent and
unrelated JSON remain unchanged); this is a known protocol field, not a
recursive data search. An absent writable producer preserves the existing
read-only/unsupervised adapter contract. Image-only routes still reject
unsupported media; handling audio/video model representations, direct
model-free tool/workflow media transfer and physical GC are later boundaries.

Validation uses ordinary managed Host with a real declared native image
tool and Qwen4; the model calls it once, the tool stages an original, and
a before-model gate deterministically pauses after committed terminal output
before successor transport. Rebuilding the Host and resolving that exact
gate keeps the effect count at one; successor and fork each receive the
original exactly once; no base64 in durable checkpoint. Separate MCP end-to-end
fixture verifies native remote image output and retained structuredContent
without inline base64. Both are independent of the image-input/branch tests.

#### Existing originals returned by a tool

A tool may also relay an existing authorized original, most notably
`context_evidence(operation=media)`. It does not become a tool-created
source. The native terminal CAS checks the same prior in-flight identity
and requires that each relayed reference already occur verbatim in the
prior committed transcript or accepted raw input capture. Its catalog stage
must be reachable and already accepted by its original producer. The CAS
does not mutate the source or mint another publication/receipt for a relay;
the next native materializer independently checks the original producer and
active reader lineage. A tool cannot introduce an unrelated reference
merely by returning a model-facing block. Newly produced references still
require exact tool operation and output position.

The deterministic compact/retrieve test runs four physical fixture calls
and exactly one original-image retrieval after the metadata-only summary.
The same actual local Qwen4 workflow also succeeds, with the original
attachment still retained in the checkpoint and no inline base64.


## Media 2.2: scoped reads, derived views and explicit transfer (next-stage design)

Baseline: 2639b0bb, three platforms and SQLite/PostgreSQL/MySQL acceptance
completed. This section is a plan, not a claim that the following capabilities
are implemented. No UI work or replacement Agent Loop is required.

### Stage V1 — range data plane, with the existing native authority

The current catalog already admits `MediaReadRequest` and
`HistoricalMediaReadRequest` ranges and records an immutable physical hold;
`MediaBlobStore::read_range` verifies the touched chunks. The consumer path is
still deliberately whole-object-only: `validate_full_read` demands 0..length,
`collect_original` assembles and verifies one full byte buffer, and
`BoundOriginalReader::read` always requests the whole object. Expose a scoped
range consumer for trusted adapters without widening admission or returning
an unowned byte stream.

- Keep native job/mailbox/tool/branch/child lineage and reader lease checks,
  existing physical read records, store resolver, and opaque reference. Do
  not add a second byte catalog or permission map. An ID/hash is not authority.
- A range is a half-open byte interval of the exact immutable original, never
  a pixel/page/time coordinate. Pass the exact range through the existing
  grant; enforce nonempty/in-bounds, exact length, and physical chunk integrity.
  For partial reads the native consumer requests only the aligned touched
  chunks from the trusted backend, checks their manifest hashes independently,
  and exposes exactly the granted slice (no adjacent bytes). Extra memory is
  at most one chunk for fragmented streams; no second full object read.
  Full reads continue to verify the original content SHA-256.
- An adapter processes chunks inside the lifetime of the acquired hold. Only
  a physically completed read, error/EOF, or a positively quiescent cancellation
  boundary finishes that hold. If a future disappears or a read/write remains
  uncertain, preserve the native hold for reconciliation. Never return a
  detached caller-owned stream whose destructor silently publishes release.
  Do not allocate a second full object simply to read a range.
- The existing model original-byte path remains compatible. The new trusted
  adapter API has no implicit default range, forced resolution or model context
  cap; explicit backend or route capacity is a real operational constraint.

Acceptance: same and historical root, authorized mailbox and tool sources,
attached child, inherited branch and restart; exact range crossing chunk
boundaries, large local source without full materialization, wrong reference,
wrong recipient, out-of-bounds, corrupt chunk, cancelled/aborted reader and
no premature hold release. Native SQLite/PG/MySQL must share the same proof
semantics. Plain text and original-image wire behavior must not regress.

### Stage V2 — deterministic views through ordinary extensible adapters

A derived view is new immutable bytes with certified provenance, not the
original silently converted to another representation. Use a trusted,
declared adapter (registered through the existing factory/executor interfaces)
to interpret a semantic selector. Runtime does not implement universal image,
video, audio or document policy. The first end-to-end implementation should
prove one image region or lossless orientation transform, then use the same
port for timestamp, frame, page or audio adapters. A tool or model-provided
string is not a trusted transform receipt.

The canonical view identity binds the exact source reference and digest,
adapter identity + version/code artifact, selector and its coordinate space,
canonical parameters and operation order, original and output observations
(e.g. source/display dimensions and transform), actual output digest/length,
and originating accepted tool operation. Separate requested view identity
from the resulting physical incarnation; reuse bytes only for the identical
verified output identity within authorized visibility. A derived view is
labeled as such in typed evidence and in model context. Preserve the original
descriptor, exact source and transformation even if the derivative is cached.

Publish a view using the existing tool-stage native terminal CAS. Extend its
catalog proof narrowly for parent authorization/receipt and transform identity;
do not introduce a hidden filesystem write path, automatic parent sharing,
or arbitrary references in business JSON. In an unknown effect, keep staged
bytes pinned and do not claim a completed transform. Cached representations
must obey the same source/recipient authority and stable read/eviction proof.
No default automatic conversion, and no extra model turn for ordinary images.

The model decides whether to request the original or a semantic view. Extend
the existing scoped context_evidence navigation rather than create a parallel
memory system. A provider capability declares which media/wire forms it can
actually consume; distinguish unsupported media, unavailable source, and
capacity. Keep the exact original route for images that fit. Provider-specific
upload or codec negotiation belongs in executors, not inner Runtime, and may
not silently convert media into prose or substitute a preview for evidence.
Text-only routes can see metadata/navigation explicitly but must not claim
visual/audio observations. Legacy wire and serialized checkpoints remain
compatible. Provider-side file IDs/expiry are transport facts, not evidence
identities; an upload cache can be a later optimization, not a second source.

Acceptance: independent pixel/region truth with original comparison, identical
transform reproducibility and exact source receipt under reopen and Compact,
real Qwen4 region inference, cross-route fallback without silent information
loss, wrong source/selector/version/recipient rejection, bounded streaming
under a large input, no raw media in checkpoint/pending requests/summary or
tool business JSON. Measure end-to-end time, bytes and peak memory, not merely
request size. Preserve original recoverability and model autonomy.

### Stage V3 — explicit handoff and lifecycle closure

A child does not inherit the parent's media authority by cloning extensions.
An explicit handoff must originate from a verified visible source and a
declared exact recipient (native root/child/thread/run/address or model-free
workflow edge), with accepted operation/input/sequence and stable identity.
Reuse existing native admission/acknowledgement or committed typed result
where possible; record a durable handoff receipt, not a fresh source origin
or duplicate blob. A recipient reads only its accepted subset; an unaccepted,
replayed-but-different, rejected, or cancelled transfer is not a grant.
Branch/rewind must prove handed-off media was in the exact copied prefix.
Do not give sibling agents broad access or introduce a second Agent.

Only after producer, view, handoff and pending-operation roots are represented
in native reachability can physical GC or cross-Host transfer be enabled.
Separate logical retention from physical quiescence: no deletion by elapsed
TTL or stale worker lease, no deletion while reserved/uncertain writer,
unreleased reader, retained history/branch, unresolved effect, handoff,
derivation parent, or export/migration can reach the incarnation.
A durable GC decision must bind the exact non-reused incarnation, catalog
generation and fences, with replay-safe delete and independent confirmation.
A database copy alone is not a full backup; transport immutable manifests and
bytes, verify all digests before activate, and preserve authority/recipient
semantics under a compatible migration. Never clean arbitrary workspace files.

Acceptance: explicit selective sharing without new byte copy; child/peer/
unrelated denial and replays, crash/reopen around native acceptance and physical
reads, branch/rewind, exact cross-backend semantics. GC/transfer require a
separate adversarial fault-injection matrix (writers/readers interrupted
between physical I/O and durable acknowledgement, concurrent new references,
partial export and missing/corrupt bytes, rollback). Ship deletion only after
positive quiescence and complete live reachability proofs; until then pin.

#### V1 implementation evidence (local before platform/database CI)

Whole and partial reads now share the same admitted consumer and scoped reader
entry. The full wire compatibility path still assembles only a demanded
original and checks its complete hash. Partial reads verify aligned manifest
chunks independently, including arbitrarily fragmented backend chunks, then
stream only the exact requested slice and return its length and digest.
The digest is an observation, never a permission. Aborted in-flight reads
retain their existing native hold. No new storage schema or Agent round.

The common publication contract now uses a multi-chunk 2 MiB+ original,
tests a crossing 18-byte interval, verifies byte-exact output and a digest,
rejects invalid/corrupt/short/overlong physical chunks, tests fragmented
backends and cancellation/abandoned hold, and exercises historical reads.
The ordinary managed Host independently exercises a native range-reading
tool from the current source and an inherited source after reopen/fork,
with rejection of an equal-content foreign descriptor. SQLite contract and
five local store tests passed, Host media suite 8 active cases passed,
and real Qwen4 repeated original-image Compact/recall (four physical
requests, one image recall; Red then Blue). The real PostgreSQL/MySQL
contract uses the same fixture and awaits this new candidate's CI.


#### V2 implementation evidence (local before full acceptance)

The immutable descriptor/ticket now optionally includes a non-recursive view
provenance: exact parent ID and whole descriptor digest, parent length/hash,
successful read range/hash, adapter revision, selector and observations.
Omitted provenance retains legacy original serialization. A private
non-serializable ToolMediaParentRead can only be obtained through the current
native tool's successful authorized byte read; it binds its exact dispatch.
The tool-stage publication checks the exact output slot and previous
checkpoint's retained parent identity for newly produced views. Existing
authorized view relay uses the original acceptance; it creates no new source.
No separate storage table or authority.

Image region is an independently registered tool module (not Runtime codec).
The adapter uses PNG/JPEG decoding, explicit decoded encoded-pixel coordinates,
checked rectangle bounds and lossless PNG output; no automatic orientation,
resampling or source replacement. Metadata and replay distinguish derived
from original; the selection can be latest/part, exact retained ref ID, or
certified projected source+offset. It dynamically advertises only for the
existing scoped writable reader with visible media. The official single main
preset 0.3.15 imports this tool module and selects views only when useful.

Independent pixel truth was verified on a generated two-color fixture in the
ordinary Host. The actual Qwen4 model on RTX5090 selected the region tool,
received both original and newly derived image in successor wire, and answered
Blue; after Host reopen and branch the original plus byte-identical crop
remained visible without a second transformation. Three physical model
requests; source/derived digest, selector, parent descriptor and actual output
pixel rectangle checked independently. The network equivalent fixtures require
one database per deployment. This is not yet full platform/database CI for
this candidate. Explicit capability degradation/metadata negotiation for
sources too large or unsupported by a selected model route remains a separate
boundary; no claim that V2 resolves arbitrary video/audio/document formats.

### Media 2.3 — route capability negotiation before dispatch

Media2.2 reached main at ced46a64 after all 17 CI jobs, real local Qwen4
image/derived-view recovery, and the PG/MySQL stage + 12 Host media fixtures.
The remaining failure is a **delivery capability boundary**, not an Agent
intelligence or history-retirement policy. Currently validate_media_input
rejects an entire logical request when any retained media exceeds the
selected native protocol's materialization limit. This prevents the model
from choosing a smaller view at all. A second trap: after a successful crop
an oversized parent remains in history, so validating only the aggregate
still prevents the crop from being observed.

#### Contracts and placement

- Preserve the exact typed logical request in PendingModel, original source
  admission, history/Compact and the governance fingerprint. All references,
  including ones whose bytes will not be sent, must pass existing recipient
  and source validation. Unknown, corrupt, foreign, invalid and cancelled
  sources are failures, never eligible for metadata-only fallback.
- A trusted adapter can expose a pure, typed readiness observation (full,
  navigable with withheld parts, unavailable); readiness describes the
  selected route's actual capabilities, not a request to toggle model
  intelligence. Opt in through a versioned declaration; old frozen routes
  retain strict behavior. Native codec/wire support and declared endpoint
  capabilities determine compatibility. No arbitrary token/byte threshold
  below an actual contract. Do not infer image support from model names.
- The ordered model-supply graph should choose a compatible full route before
  a navigable route **within the explicitly configured eligible alternatives**.
  Honor role/predicate routing and settings/history compatibility; never
  route to an unrelated service just because its advertised capability is
  higher. Pre-dispatch skips consume zero provider calls. request_bound
  and stream must agree on the eligible sequence. After physical dispatch
  continue to use the existing evidence-based fallback barrier: an ambiguous
  acceptance, hosted effect, visible delta, or foreign opaque history may not
  be silently replayed. Do not convert arbitrary provider errors into
  capability errors; explicitly confirmed provider rejection is a distinct
  later test case.
- In the opt-in native transport, first try the whole message projection.
  Determine the encoded canonical request size using counted text/JSON
  envelopes and exact Base64 expansion, without fetching bytes. If the whole
  request fits, preserve the byte-for-byte existing wire behavior. Otherwise
  build a deterministic mixed projection from allowable references. Newest
  visible explicit tool result or recall is considered first, then earlier
  compatible parts; only an actual wire constraint justifies withholding.
  This is delivery ordering, not a semantic relevance ranking. Use one
  conservative, checkable budget for the existing adapter limit and preserve
  the final actual wire check. If even metadata/text cannot fit, report the
  original typed capacity failure; do not silently truncate text.
- For each omitted native part emit an explicit unobserved marker in its
  original position, with exact reference ID, MIME, byte length, hash,
  original/derived provenance, and reason (unsupported modality or
  capacity). No bytes, invented captions, or hidden business fields in the
  marker. Preserve tool-call identity and response nesting. The current
  response's metadata must expose which parts were/not delivered, not assert
  that a model cognitively inspected a delivered image. The projection is
  deterministic for the immutable request/route and must not overwrite the
  native evidence or be recorded as a successful visual observation.
  Existing opaque assistant messages are not edited. Verify native history
  compatibility and exact pending/physical replay; do not opt in stateful or
  effectful provider modes until their contract is proved.
- Reuse context_evidence / existing exact retained selection for explicit
  original recall; recall yields the same reference, not another staged
  copy. If source geometry is unknown, a read-only image inspection adapter
  can report independently decoded header dimensions from the same native
  authorized reader (not guessed model perception); region generation
  remains explicit, not automatic. Keep that module independent of route
  selection and preserve the original; compact and fork still reference the
  same evidence. A text-only route can navigate descriptors and report it
  cannot see pixels; it cannot be credited with visual observation.
- Preserve strict failure for legacy input URLs and arbitrary nested JSON;
  only typed native references have this verified navigation contract.
  Respect explicit source-sharing boundaries, credentials, cancellation,
  exact accounting and durable physical I/O holds. No second media catalog,
  new agent loop, or unconditional fallback/preview.

#### Acceptance, in large-stage order

1. Deterministic dual route: primary cannot materialize, configured backup
   can; exact original on the backup only, zero physical primary request.
   When both fit, preserve primary; when both cannot, choose explicit
   navigable path, not an unbounded retry. No alternate dispatch on fatal
   identity/permission errors. Settings/opaque/hosted-effect and verified
   retry/cancellation remain fenced. Preserve old release behavior.
2. Native mixed projection: oversized retained original plus small explicit
   derived region must deliver the region and an unobserved original marker
   in one successor request. Fit-all and unsupported-type cases, competing
   multiple references, exact size boundary (including complete text/tool
   envelope), forged source, and unsupported legacy data. Markers contain
   identity only; no hidden data or Base64. No unnecessary I/O.
3. Actual Qwen4/RTX5090: use an image exceeding declared adapter wire capacity
   but accepted by original-job storage, independently confirm geometry,
   let model choose a bounded useful region, and verify its answer against
   independent pixel truth. The original stays intact through real Host
   restart and branch; recover exact bytes through a capable route when
   available. Check model calls, physically settled usage, exact wire
   delivery metadata, wall time and raw bytes read. Separately verify a
   true text-only route does not claim to see the omitted original.
4. Common Linux/Windows/macOS and SQLite/PostgreSQL/MySQL acceptance, native
   route, checkpoint and source authority regression, no new package drift.
   Merge only the exact fully green candidate. V3 handoff/GC follows this
   closure, with no deletion of original user files.

#### Media 2.3 local implementation and acceptance

The opt-in native transport now performs two distinct checks: canonical
request size using exact Base64 expansion and the actual provider envelope
(using the pinned control program's initial exchange, same native codec and
same Messages body assembly as dispatch). Four-character placeholder
payloads allow exact wire measurements without reading original bytes. If
the wire envelope tightens the limit, an earlier expensive part is marked
unobserved before any read. The actual hard limit is still checked before
every physical dispatch. The runtime has separate pure/async readiness
observations; model supply prefers an eligible full-capability route without
an unsuccessful physical primary attempt. Legacy frozen protocols omit the
flag, retaining strict semantics. A trusted connection can optionally declare
per-model image capability; a protocol's support alone is not proof the
endpoint model accepts images. Unknown or ambiguous provider rejection is
not automatically retried as metadata-only.

Official single Main 0.3.16 enables the stateless native contract, retained
reference recall and scoped image header geometry. Geometry reads only
authorized native ranges and reports decoded encoded-pixel dimensions,
not visual observations. The crop adapter produces immutable derived
evidence; retained recall relays the exact reference without duplicate
stage allocation. Metadata-only delivery never claims the original was
observed.

Local real Qwen4-35B-A3B on RTX5090 tested a 3,237,828-byte independently
generated original against a declared 1 MiB fixture route: the first model
request had explicit unobserved source metadata, zero native media read
holds, and no image bytes. Qwen requested geometry and selected a small
right-side crop, returning Blue in three real provider requests. An
independent pixel comparison verified the actual view; the original
remained typed in the checkpoint. Real reopen/fork preserved the exact
view and original identity with one more provider request and no second
transform. Repeated live root runs took 2.34s and 2.14s with different valid
model-selected crops (378 and 1126 bytes respectively). A separate real
Qwen route declared text-only returned Not observed with zero media reads.
Scripted native two-route test selected only the full-capable backup,
confirmed one physical model call, and recalled the same original via
context_evidence without new media objects. All 13 active Host media
regressions passed locally; cross-platform and database CI still pending.

The real tests were subsequently rerun with the official resilient
connection and durable native model journal. Each physical usage receipt
was present, closed, and matched the logical checkpoint's input/output
token totals (three original-navigation calls; one metadata-only call on
the declared text route). The latter Qwen4 run did not receive pixels and
returned Not observed. The repeated journal-bound root took 2.17s. The
same-source no-read and reopen/fork assertions remained in force.

An in-turn delivery regression was also tested: the old mailbox validator
gated even authenticated media references on image capability, before the
model route could negotiate them. The opt-in route now accepts the typed
logical references at the mailbox boundary; physical source access remains
native, and the route chooses full or metadata-only later. The ordinary old
strict mailbox contract still rejects unsupported media. A live Host fixture
queued an image and a PDF during the first text-only model request, then
delivered both originals once, with two explicit unobserved wire markers,
zero physical media reads and closed model-usage receipts. No attachment
bytes entered the successor request; the exact two references remained
committed.

## Media 3.0 — Explicit peer handoff and lifecycle

### Boundary and end-to-end invariant

An Agent may explicitly give another attached Agent access to an original
or derived view it can already access. A handoff transfers a scoped reference,
not bytes, ownership or the original producer's identity. No recipient gains
the parent of a derived view, the rest of the sender's context, or a general
ability to look up objects by digest. The default remains isolation. Main and
third-party Agents use exactly the same capability. Text reports on the
message board never confer access.

The native Runtime authority is the only issuer. A handoff binds the active
sender's exact address, committed dispatch (call, operation, revision and
fingerprint), exact retained descriptor and original source identity, and
recipient resolved from the recorded attached tree. The authority verifies
the sender and recipient under the same root lease and proves the sender's
current checkpoint actually contains the source. For a later or delegated
source, it verifies the native origin and the full access lineage. Verification
is separate from admission of a physical read hold: sending a reference does
not read the content or acquire a fictitious physical hold.

The first scope is a single active attached root. No wildcard, detached,
cross-root, or ambient workspace transfer. The existing durable mailbox is
the delivery channel. Its offer is created atomically with the exact reference
and recipient receipt; ordinary user mail APIs cannot submit this kind.
A peer offer is explicitly untrusted Agent data, not a user instruction,
hook invocation, permission grant or raw user capture.

### Lifecycle and authority

1. Native offer: immutable sender, recipient, original descriptor/source and
   exact mailbox delivery. Same operation replays the same offer; different
   payload under the same operation fails. An offer is not a recipient read
   grant, although it pins the source against reclamation.
2. Claim and checkpoint acceptance: only at a safe Agent input boundary;
   commit the exact synthetic transcript slot and delivery acknowledgement.
   No model request or tool dispatch may consume the offer before native ACK.
3. Native ACK: verify the committed delivery, composition, transcript index
   and view digest; seal the acceptance with the mailbox status in the same
   transaction. A rejected, cancelled, pending or unknown delivery never
   becomes a grant. After success the scoped reader can admit the exact
   reference, not an arbitrary ID. Lost ACK and worker restart are idempotent.
4. Reads: independently verify the original published source and recipient
   acceptance. Child readers require exact active address; root continuation
   and branch readers require the historical accepted recipient and an exact
   retained prefix at the branch cut. Explicit further transfer must prove
   the sender's own access again; it does not change the original source.

The first implementation must prove parent-to-child, child-to-root and
sibling exact-recipient isolation, same-original zero-copy, replay after
producer/recipient transaction interruptions, forbidden forged external
mailbox and board payloads, negative cross-root and descriptor substitutions,
prior-job and inherited branch recovery. Run the same native contracts on
SQLite/PostgreSQL/MySQL, all operating systems, then a real model task where
the recipient uses the handed-off media. Only publish the official optional
collaboration action when the native path is complete.

### Reclamation follows handoff, not the reverse

Reclamation is a separate positive reachability and physical quiescence
decision. A pending or uncertain handoff, accepted reachable checkpoint,
historical/branch evidence, derived parent, staged tool effect, export or
active/uncertain read/write hold pins the exact incarnation. Elapsed TTL,
closed Agent, or absence from its latest prompt is not proof. Deletion must
be native-authorized and bound to a non-reused incarnation; it must never
delete user workspace files. Migration moves catalog identity and verified
bytes together; failed import never activates an incomplete history.


### Normal inference is not Compact

Normal conversation preserves the original, full-detail media supported by
the chosen route. Neither the script evaluator's control-plane memory
budget nor the Compact policy may constrain a native model request's media
bytes. No automatic crop, rescale, recompression or deletion is authorized
merely to reduce token consumption or internal request size. Internal
streaming and storage representations must preserve the exact source bytes.

Native protocol versions may declare a genuine transport capability or
limit; a route that cannot receive an original exposes a navigable reference
and reason instead of silently discarding pixels. The Agent may deliberately
choose a derived view or another capable route. Frozen declarations retain
their source/config identity; the native request renderer must never
reintroduce a control-plane byte ceiling (see the mandatory boundary
below). A physical provider failure remains an observable failure,
not a synthetic success.

Compact is a different request purpose: construct the summary from textual
history, observations, provenance and media descriptors, without copying
original image/video payloads into the summarizer. The exact original remains
available to a subsequent authorized context recall, independently of
summary or route projection.

Native Host regression with local Qwen4-35B-A3B: two 1536x1024 PNG originals
(3,237,828 and 3,237,875 bytes) passed byte-for-byte and in order to one real
model request even with a 1 MiB script input budget. The model identified both
colors correctly. Native codec regression covers Chat Completions, Responses,
and both Messages codec versions; custom evaluator constraints and explicitly
declared transport limits remain effective in their own domains. Runtime Compact scope tests preserve metadata-only
projection and exact original recall, including historical branch scope.

V3 native peer acceptance also passed the full local Qwen4 Agent loop:
five physical model requests completed the root/child exchange, with one
original catalog object (1,406 bytes) and one native accepted handoff.
After a Host restart, the retained branch delivered the exact original;
a branch cut before acceptance delivered no image and the real model
answered "No image". The full run including both branch calls took
65.25 seconds. The test watchdog bounds the fixture only, not inference.
The final Host media regression suite passed 16/16 local active cases.

### Normal native input cannot opt back into script limits

The versioned compatibility marker native_wire_input is retained only
so already-published declarations continue to deserialize and retain
their original identities. It is not a runtime switch: every exact
native codec with ordered request projection now necessarily renders
on the native data plane. An older declaration that omits the marker
or sets it false cannot silently revive the control-plane byte cap.
Only max_wire_input_bytes, when explicitly declared as actual transport
capacity, can limit that native wire. Custom non-native evaluators keep
their own execution constraints; they are not native media adapters.

The missing-marker regression reproduced a real failure: the mocked
upstream received zero original images for the same two 1536x1024
originals despite a capable route. After making the native boundary
mandatory, both navigation-enabled and strict ordinary-dialogue
routes delivered the two exact images (6,475,703 raw bytes in order)
and correctly identified both colors with the local real Qwen4 model,
one physical request per case. The 1 MiB control guard here is
deliberately a test fixture to prove independence, not a media limit.
The separate incompatible-route fixture declares a genuine simulated
provider cap explicitly; the 1 MiB integrity chunk is merely the unit
of streaming verification, never a maximum original size.
