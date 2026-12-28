use super::*;
use crate::{
    compile::CompilationSnapshot,
    program::{ExecutionSnapshot, ProgramSnapshot},
    registry::ResolvedModule,
    tool_program::ToolCompilationSnapshot,
};
use serde::de::DeserializeOwned;

#[derive(Deserialize)]
struct Submission {
    snapshot: ExecutionSnapshot,
    composition_digest: String,
}
#[derive(Deserialize)]
struct Job {
    submission: Submission,
}
#[derive(Deserialize)]
struct Execution {
    snapshot: ExecutionSnapshot,
    composition: String,
}
#[derive(Deserialize)]
struct Composition {
    composition: String,
}
#[derive(Deserialize)]
struct Checkpoint {
    version: u32,
    composition: String,
    #[serde(default)]
    history_head: Option<crate::context_policy::history_segments::Head>,
    #[serde(default)]
    history_catalog_head: Option<crate::context_policy::history_catalog::Head>,
}
#[derive(Deserialize)]
struct SessionProfileRow {
    #[serde(default)]
    policy: Option<crate::session_policy::Frozen>,
}
#[derive(Deserialize)]
struct SessionRecordRow {
    profile: SessionProfileRow,
    #[serde(default)]
    branch: Option<crate::runtime_contract::SessionBranch>,
}
#[derive(Deserialize)]
struct SessionAdmission {
    policy: Option<crate::session_policy::Frozen>,
}
#[derive(Deserialize)]
struct SessionPrepared {
    policy: Option<crate::session_policy::Frozen>,
    submission: Submission,
}
#[derive(Deserialize)]
struct SessionOperation {
    prepared: Option<SessionPrepared>,
}

fn session_definitions(
    frozen: &crate::session_policy::Frozen,
) -> Result<Vec<&ModuleDefinition>, Error> {
    if crate::system::content_digest(&frozen.modules)? != frozen.identity.closure_digest {
        return Err(failure("retained session policy closure changed"));
    }
    let root = frozen
        .modules
        .iter()
        .find(|m| m.definition.reference == frozen.identity.module)
        .ok_or_else(|| failure("retained session policy root missing"))?;
    if root.factory.kind != crate::registry::ModuleKind::SessionPolicy
        || root.factory.revision != frozen.identity.factory_revision
    {
        return Err(failure("retained session policy kind/revision changed"));
    }
    Ok(resolved(&frozen.modules))
}

fn decode<T: DeserializeOwned>(payload: &str) -> Result<T, Error> {
    serde_json::from_str(payload)
        .map_err(|_| failure("unrecognized or malformed retained configuration"))
}
fn resolved(modules: &[ResolvedModule]) -> Vec<&ModuleDefinition> {
    modules.iter().map(|m| &m.definition).collect()
}
fn agent(snapshot: &CompilationSnapshot) -> Result<Vec<&ModuleDefinition>, Error> {
    if snapshot.version != 1
        || !matches!(snapshot.agent.schema_version, 1 | 2)
        || (snapshot.agent.schema_version == 1 && snapshot.agent.session_policy.is_some())
    {
        return Err(failure("unsupported retained Agent snapshot"));
    }
    Ok(resolved(&snapshot.modules))
}
fn tool(snapshot: &ToolCompilationSnapshot) -> Result<Vec<&ModuleDefinition>, Error> {
    if snapshot.version != 1 || snapshot.definition.schema_version != 1 {
        return Err(failure("unsupported retained tool snapshot"));
    }
    Ok(resolved(&snapshot.modules))
}
fn declarations(snapshot: &ExecutionSnapshot) -> Result<Vec<&ModuleDefinition>, Error> {
    if snapshot.version != 2 {
        return Err(failure("unsupported retained program version"));
    }
    match &snapshot.program {
        ProgramSnapshot::Agent { snapshot } => agent(snapshot),
        ProgramSnapshot::Tool { snapshot, .. } => tool(snapshot),
        ProgramSnapshot::Event { snapshot } => {
            if snapshot.version != 1 || snapshot.definition.schema_version != 1 {
                return Err(failure("unsupported retained event snapshot"));
            }
            let mut definitions = resolved(&snapshot.modules);
            definitions.extend(tool(&snapshot.host)?);
            Ok(definitions)
        }
        #[cfg(feature = "workflow")]
        ProgramSnapshot::Workflow { snapshot, .. } => {
            if snapshot.version != 1 || snapshot.document.schema_version != 1 {
                return Err(failure("unsupported retained workflow snapshot"));
            }
            let mut definitions = resolved(&snapshot.modules);
            definitions.extend(&snapshot.document.modules);
            Ok(definitions)
        }
    }
}

pub(crate) fn record(
    kind: &str,
    payload: &str,
    origin: &RetentionOrigin,
    scan: &mut Scan,
    mut visit: impl FnMut(&RetentionOrigin, &[&ModuleDefinition]) -> Result<(), Error>,
) -> Result<(), Error> {
    match kind {
        "approval_grant" => {
            let row: crate::runtime_contract::ApprovalGrant = decode(payload)?;
            if row.protocol != "nofy.approval-grant/v1"
                || row.grant_id.len() != 64
                || row.policy_id.len() != 64
                || row.rule_key.len() != 64
            {
                return Err(failure("invalid retained approval grant"));
            }
        }
        "session" => {
            let row: SessionRecordRow = decode(payload)?;
            if let Some(branch) = &row.branch
                && (branch.protocol != "nofy.session-branch/v1"
                    || branch.session_id == branch.parent_session_id
                    || branch.seed_digest.len() != 64
                    || branch.source_execution_digest.len() != 64
                    || branch.through_message == 0)
            {
                return Err(failure("invalid retained session lineage"));
            }
            if let Some(policy) = row.profile.policy {
                visit(origin, &session_definitions(&policy)?)?;
            }
        }
        "session_admission" => {
            let row: SessionAdmission = decode(payload)?;
            if let Some(policy) = row.policy {
                visit(origin, &session_definitions(&policy)?)?;
            }
        }
        "session_operation" => {
            let row: SessionOperation = decode(payload)?;
            if let Some(prepared) = row.prepared {
                let defs = declarations(&prepared.submission.snapshot)?;
                remember(scan, &prepared.submission.composition_digest, &defs)?;
                visit(origin, &defs)?;
                if let Some(policy) = prepared.policy {
                    visit(origin, &session_definitions(&policy)?)?;
                }
            }
        }
        "job" => {
            let row: Job = decode(payload)?;
            let defs = declarations(&row.submission.snapshot)?;
            remember(scan, &row.submission.composition_digest, &defs)?;
            visit(origin, &defs)?;
        }
        "execution" => {
            let row: Execution = decode(payload)?;
            let defs = declarations(&row.snapshot)?;
            remember_text(scan, &row.composition, &defs);
            visit(origin, &defs)?;
        }
        "checkpoint" => {
            let row: Checkpoint = decode(payload)?;
            match (row.version, row.history_head, row.history_catalog_head) {
                (1, None, None) | (2, Some(_), None) => {}
                (3, None, Some(head)) => head.validate()?,
                _ => return Err(failure("unsupported retained checkpoint version")),
            }
            composition(&row.composition, origin, scan, visit)?;
        }
        "child" => {
            let row: Composition = decode(payload)?;
            composition(&row.composition, origin, scan, visit)?;
        }
        _ => return Err(failure("unsupported retained source")),
    }
    Ok(())
}

fn remember(scan: &mut Scan, digest: &str, defs: &[&ModuleDefinition]) -> Result<(), Error> {
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(failure("invalid retained composition digest"));
    }
    let normalized = digest.to_ascii_lowercase();
    scan.known_compositions
        .entry(normalized.clone())
        .or_insert_with(|| defs.iter().map(|d| (*d).clone()).collect());
    scan.produced_compositions.insert(normalized);
    Ok(())
}
fn remember_text(scan: &mut Scan, text: &str, defs: &[&ModuleDefinition]) {
    let digest = format!("{:x}", Sha256::digest(text));
    scan.known_compositions
        .entry(digest.clone())
        .or_insert_with(|| defs.iter().map(|d| (*d).clone()).collect());
    scan.produced_compositions.insert(digest);
}

fn composition(
    text: &str,
    origin: &RetentionOrigin,
    scan: &mut Scan,
    mut visit: impl FnMut(&RetentionOrigin, &[&ModuleDefinition]) -> Result<(), Error>,
) -> Result<(), Error> {
    let digest = format!("{:x}", Sha256::digest(text));
    if let Some(defs) = scan.known_compositions.get(&digest) {
        scan.coverage.covered_compositions += 1;
        if !defs.is_empty() {
            let refs: Vec<&ModuleDefinition> = defs.iter().collect();
            visit(origin, &refs)?;
        }
    } else {
        scan.opaque(origin.clone());
    }
    Ok(())
}
