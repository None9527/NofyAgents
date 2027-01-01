# Official provider protocol retirement

The sole active official model-control and wire codecs are Chat Completions
V2, Responses V2, and Messages V3. Their current published package manifests
and indexed source files are unchanged. Four obsolete, unindexed Rhai source
files, old native/script hybrid execution, and the official script-only test
lanes are removed. Custom third-party Rhai model protocols and general Rhai
capabilities remain supported; they are not redirected into a native codec.

## Immutable history and recovery

Historical deployment records and receipts are not rewritten. The historical
codec names can still deserialize as identity metadata, but factory,
validation, direct SDK compilation and generation-policy admission reject
those retired codecs. The public factory schema advertises only the current
native codecs.

Known exact official script concatenations without a codec are also rejected
by normalized SHA-256 fingerprints derived from Git history. Rejection does
not guess from filenames or language. An independently authored script is
not an official legacy protocol merely because it uses Rhai. This is an
identity gate against accidental startup of known historical official releases,
not a security blacklist against an authorized user independently writing or
modifying a script to implement the same external wire protocol.

A user should compose and publish a new release selecting the current native
provider coordinate (or specify a source-free native codec using the public
model protocol descriptor), and explicitly activate a new composition. If the Host's installed trusted
generation-route configuration names a retired codec, Host startup/config
validation can reject it. Review the route, credential reference, and effect
authority, then explicitly issue a new trusted-generation grant for the new
native codec. Old grants are not reassigned or upgraded automatically.
For historical sessions use the existing history-transfer/fork facilities
only when the target validates the exact canonical history and opaque
provider-native items; otherwise open a new session while retaining old
evidence. No automatic migration of unsettled requests, effect authority,
budget receipts, or pending tool state is implied. History and receipts
remain available for audit on their original release; no hidden replay.

Native finish has one strict path. Completed meaning and provider-reported
usage remain independent. Retired control cannot bypass terminal validation
or silently reinterpret a former immutable execution identity.

Tests are direct native JSON/SSE and deterministic exact outcomes, including
strict terminal/usage, 7,000-frame reducer, large rendered history, false
retry authority, real tool-call admission and malformed-output recovery.
The native SDK verifies explicit observed usage (not merely visible text)
both with and without the optional script interpreter. Third-party script
contract tests continue to exercise independent permitted extensions.
