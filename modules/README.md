# Reusable Nofy module source repository

`module-repository.json` indexes independently versioned, reusable source packages. It is consumed by `ModuleStore`; it is not the trusted runtime `ModuleRegistry` and does not install code or grant authority.

## Package inventory

The repository indexes 18 packages. Main Agent currently imports 15 by immutable coordinate and content digest; inclusion in the repository is not the same as default tool exposure.

| Group | Packages | Current use |
|---|---|---|
| Foundation | context-compaction, media-view, task-experience, agent-collaboration, ask-user, resilience | Main's native policy, evidence, collaboration, and recovery components |
| Foundation | agent-task@0.1.0, plan@0.1.0, execution-escalation@0.1.0 | Optional, independently reusable SDK packages; not imported by Main |
| Main-agent | main-agent-guardrails, main-agent-delegate, dynamic-assembly | Main's assembly and inherited governance |
| Model | model-chat-completions, model-responses, model-messages, model-supply | Native provider protocol declarations and configurable routing |
| Workspace | workspace-files, workspace-command | Optional workspace file and command capabilities |

The package's `module.json` defines its exact version, schema, exports and factory references; `source-files.json` defines its complete distributed content. Consult `presets/index.json` and `presets/main-agent/preset.json` for the current Main version and exact imports instead of treating this overview as a version lock.

The three optional foundation packages were indexed and tested in the original 2026-11-05 kernel capability implementation (see [verification](../docs/verification/kernel-gaps-2026-11-05.md)); their manifests and source lists are unchanged since that source revision. They are not a second official Main Agent and must not be deleted merely because Main no longer imports them: independent SDK consumers can pin those coordinates.

## Source and compatibility boundaries

The official provider packages now use native wire codecs. Their shared settings/schema copies remain byte-identical by the existing `scripts/verify-module-sync.py --sync-official-provider-schemas` check so each immutable package can be exported and built independently. The current context-compaction package similarly selects the native indexed policy. The old official Rhai provider routines have been retired and removed from the source tree; current official packages contain no executable Rhai. Old provider coordinates and exact archived receipts remain historical evidence, but their runtime cannot resume under the retired protocol. Compose a new native release and explicitly migrate or fork compatible history; do not overwrite legacy release identities. The separate unindexed `compact.rhai` remains a context-policy test reference. The unindexed `embedding/` directory is a standalone semantic-memory protocol example and is checked against the actual example artifact by the semantic-memory integration test.

The source inventory gate explicitly distinguishes these auxiliary sources and docs from package content. Newly unlisted files or unregistered package directories are rejected instead of silently ending up as development leftovers.

## Use and publish

Register the source with `nofy repository add nofy --host-directory /absolute/path/to/modules`, retain the returned revision, then explicitly synchronize with `nofy repository sync nofy --expected-revision <returned-revision>`. These are host management operations requiring the existing resource/edit scopes; they are not performed merely by building a source project. Query `nofy schema --input` using a package coordinate to obtain its parameters, ports and exports, then use `agent.module.use` to pin it.

The canonical `presets/main-agent` source imports digest-pinned references resolved directly from `modules/` during development. Standalone package blobs are materialized only when assembling an offline distribution via `scripts/package-main-agent.py`; the source tree does not retain extra generated package blobs. Rebuild the source with the public-API example documented in [Main Agent README](../presets/main-agent/README.md).

Versions are immutable in ModuleStore. Do not edit an already published package in place: publish the next version and explicitly replace the import. Removing an indexed package would remove discovery for fresh installs and requires an explicit compatibility decision. No remote repository is created and no source is uploaded by these files; they contain only source and credential references, never secret values.
