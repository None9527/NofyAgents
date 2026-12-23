# Eval durable storage backends

## Role and first implementation

Eval and its promotion gates own one durable state namespace. The host's
runtime history, immutable releases and catalog remain separate authorities.
The locally configured default is SQLite; PostgreSQL and MySQL are required
second/third adapters. They are optional via the network-storage feature; actual acceptance requires the dedicated database CI, not compilation alone.

The engine calls the business-level `EvalPersistence` contract via the
`EvalStore` coordinator. A backend owns its transaction implementation and
schema; the coordinator owns local verifier scratch files, wake notifications
and scoring-version filtering. Only a real local SQLite path is registered
for the Host's managed file protection.

## Invariants for all three

* Atomic admission of a bounded number of pending evaluations/active gates,
  including request-ID plus digest idempotency. The same ID and different
  digest conflicts; identifiers and digests compare exactly, not by locale.
* An inline eval and its gate commit together, or neither commits. The
  general worker must not see a gate-owned evaluation as standalone work.
* Gate acceptance is conditional on guard_check and no abort; an abort/accept
  race has exactly one winner. Persist the actual outcome, not an estimate.
* Ordered, bounded recovery scans and durable versioned case results, baseline
  cache and apply/rollback receipts. Commit uncertainty must be resolved with
  stored identities before replay. Local notifications are hints; polling
  existing durable state remains authoritative.
* One scheduler per namespace until an explicit cross-process claim/lease
  protocol protects work; selecting a shared database is not permission for
  multiple independent engines to execute the same gate.

## Network adapters

Use native PostgreSQL and MySQL transaction implementations. Both can use a
transactional admission-lock row to serialize count/check/insertion and row
locks or conditional updates for gate transitions. Avoid a generic SQL
interface exposed to Agent modules. PostgreSQL and MySQL have distinct
placeholder, migration/upsert and locking behavior; MySQL must use InnoDB
and exact identifier/digest comparison (binary collation or binary keys);
large JSON payloads must not be truncated to short VARCHAR/TEXT defaults.
Schema version and migration must be locked and idempotent; connection URIs
come from host credentials, never model prompts or diagnostic messages.

The same contract suite must exercise separate connection pools against real
servers and retain the SQLite tests. Include duplicate admission, capacity
races, inline transaction rollback, abort-vs-accept, lost connection/commit
reconciliation, persistence after restart, case/version filtering, and the
existing HTTP integration scenarios. No silent fallback to SQLite on a
network-backend connection failure. Feature selection must not require a
running network server for desktop users.

## Rollout

1. Extract the existing SQLite implementation with no SQL/transaction
   semantics replaced; expose trusted host injection and common tests.
2. Implement and verify PostgreSQL and MySQL adapters and per-backend
   migrations, using real test databases isolated from production.
3. Wire declarative host selection and credential references, add three
   database CI cases; test restart/recovery and document operational support.
4. Only after this proof, generalize the larger runtime authority with its
   own cross-role transaction map. Do not split checkpoints, lease fences,
   mailbox, budget and receipts into unrelated backends.


## Host selection

The default executable and SDK continue to open the existing local SQLite
file. A build with the server network-eval-storage feature accepts
--eval-db-credential REF; the trusted host credential provider resolves REF
to a PostgreSQL or MySQL URL. It is not a literal DSN command-line argument.
The network backend opens a dedicated database before use and the local Eval
directory records its stable, database-generated identity. Reopening with a
different authority, or omitting the backend after a network selection, is
rejected. Existing local Eval history requires an explicit migration; one is
not provided by this initial implementation.

The network implementation uses an explicit dialect pair per fixed SQL
statement and native migrations. Indexed metadata and the serialized durable
record are updated together. A short database-owned admission lock serializes
control-state mutations, with atomic conditional gate operations and no lock
held during external execution. PostgreSQL/MySQL contract jobs use fresh
disposable databases (PostgreSQL 17 and MySQL 8.4). The SQLite integration
suite remains the default; successful compilation or a driver connection
does not by itself establish network parity.
