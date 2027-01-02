//! Pure memory-service formatting, topic parsing, sensitivity/secret filtering,
//! Git context, and error conversion helpers.

use super::*;

pub(super) fn timestamp_seconds(time: std::time::SystemTime) -> MemoryServiceResult<i64> {
    match time.duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).map_err(internal_error),
        Err(error) => {
            let duration = error.duration();
            let seconds = i64::try_from(duration.as_secs()).map_err(internal_error)?;
            seconds
                .checked_add(i64::from(duration.subsec_nanos() != 0))
                .and_then(i64::checked_neg)
                .ok_or_else(|| internal_error("memory timestamp out of range"))
        }
    }
}

pub(super) struct LocatedTopic {
    pub(super) area: MemoryArea,
    pub(super) relative_path: PathBuf,
    pub(super) content_hash: ContentHash,
    pub(super) content: String,
    pub(super) metadata: TopicMetadata,
}

pub(super) struct LocatedObservation {
    pub(super) area: MemoryArea,
    pub(super) content_hash: ContentHash,
    pub(super) observation: Observation,
}

#[derive(Default)]
pub(super) struct TopicMetadata {
    pub(super) id: Option<String>,
    pub(super) revision: u64,
    pub(super) origin: Option<String>,
    pub(super) evidence: Option<ObservationId>,
    pub(super) title: String,
    pub(super) body: String,
}

pub(super) fn explain_source_label(
    area: &MemoryArea,
    kind: Option<&ObservationKind>,
    origin: Option<&str>,
) -> String {
    match kind {
        Some(ObservationKind::UserCorrection) => {
            format!("你明确纠正并更新到{}", area.user_label())
        }
        Some(
            ObservationKind::User
            | ObservationKind::Project
            | ObservationKind::Feedback
            | ObservationKind::Reference,
        ) => {
            format!("自动学习并记录到{}", area.user_label())
        }
        Some(ObservationKind::Explicit) => format!("你明确要求记住到{}", area.user_label()),
        Some(ObservationKind::ExperienceProposal) => {
            "模型生成的条件经验提案；非用户事实，需核验证据及适用条件".to_owned()
        }
        None if origin == Some("curator") => format!("自动学习并整理到{}", area.user_label()),
        None => format!("你明确要求记住到{}", area.user_label()),
    }
}

pub(super) fn snapshot_source_for_kind(
    kind: Option<&ObservationKind>,
    origin: Option<&str>,
) -> String {
    match kind {
        Some(ObservationKind::UserCorrection) => "你明确纠正".to_owned(),
        Some(
            ObservationKind::User
            | ObservationKind::Project
            | ObservationKind::Feedback
            | ObservationKind::Reference,
        ) => "自动学习记录".to_owned(),
        Some(ObservationKind::Explicit) => "你明确要求记住".to_owned(),
        Some(ObservationKind::ExperienceProposal) => "模型条件经验提案（非独立验证）".to_owned(),
        None if origin == Some("curator") => "自动学习整理".to_owned(),
        None => "你明确要求记住".to_owned(),
    }
}

pub(super) fn topic_content(
    id: Uuid,
    revision: u64,
    evidence: ObservationId,
    title: &str,
    body: &str,
) -> String {
    format!(
        "<!-- nofy-memory: id={id}; revision={revision}; origin=user; pinned=true; evidence={} -->\n# {}\n\n{}\n",
        evidence.as_uuid(),
        title.trim(),
        body.trim()
    )
}

pub(super) fn curator_topic_content(observation: &Observation) -> String {
    format!(
        "<!-- nofy-memory: id={}; revision=1; origin=curator; pinned=false; evidence={} -->\n# {}\n\n{}\n",
        observation.id.as_uuid(),
        observation.id.as_uuid(),
        summarize(&observation.statement),
        observation.statement.trim(),
    )
}

pub(super) fn parse_topic(content: &str) -> TopicMetadata {
    let mut values = HashMap::new();
    if let Some(line) = content.lines().next()
        && let Some(metadata) = line
            .strip_prefix("<!-- nofy-memory:")
            .and_then(|value| value.strip_suffix(" -->"))
    {
        for pair in metadata.split(';') {
            if let Some((key, value)) = pair.trim().split_once('=') {
                values.insert(key.trim(), value.trim());
            }
        }
    }
    let mut lines = content.lines().skip(1);
    let title = lines
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .trim_start_matches('#')
        .trim()
        .to_owned();
    let body = lines.collect::<Vec<_>>().join("\n").trim().to_owned();
    TopicMetadata {
        id: values.get("id").map(|value| (*value).to_owned()),
        revision: values
            .get("revision")
            .and_then(|value| value.parse().ok())
            .unwrap_or(1),
        origin: values.get("origin").map(|value| (*value).to_owned()),
        evidence: values
            .get("evidence")
            .and_then(|value| Uuid::parse_str(value).ok())
            .and_then(|id| ObservationId::try_from(id).ok()),
        title,
        body,
    }
}

pub(super) fn collect_markdown(directory: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
    match std::fs::symlink_metadata(directory) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    let mut entries = std::fs::read_dir(directory)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            collect_markdown(&path, files)?;
        } else if file_type.is_file() && path.extension().is_some_and(|extension| extension == "md")
        {
            files.push(path);
        }
    }
    Ok(())
}

pub(super) fn require_expected_hash(
    target: &MemoryTarget,
    actual: &ContentHash,
) -> MemoryServiceResult<()> {
    match target.expected_hash.as_deref() {
        Some(expected) if expected == actual.as_str() => Ok(()),
        _ => Err(MemoryServiceError::Conflict),
    }
}

pub(super) fn current_git_context(workspace: &Path) -> UnifiedSearchContext {
    let Ok(Some(repository)) = crate::git_meta::GitRepo::discover(workspace) else {
        return UnifiedSearchContext::default();
    };
    let Some(head) = repository.head() else {
        return UnifiedSearchContext::default();
    };
    UnifiedSearchContext {
        git_ref: Some(head.git_ref),
        anchor_commit: Some(head.commit),
    }
}

pub(super) fn reject_secret(text: &str) -> MemoryServiceResult<()> {
    let lowered = text.to_ascii_lowercase();
    if ["api_key", "api key", "password", "secret", "token="]
        .iter()
        .any(|marker| lowered.contains(marker))
    {
        return Err(MemoryServiceError::Rejected(
            "凭据和密钥永远不会写入记忆".to_owned(),
        ));
    }
    Ok(())
}

pub(super) fn sensitive_category(text: &str) -> Option<&'static str> {
    let lowered = text.to_ascii_lowercase();
    [
        ("financial", ["bank", "salary", "credit card"].as_slice()),
        ("health", ["diagnosis", "medication", "病历"].as_slice()),
        ("identity", ["passport", "身份证", "ssn"].as_slice()),
        ("location", ["home address", "住址", "我住在"].as_slice()),
    ]
    .into_iter()
    .find_map(|(category, markers)| {
        markers
            .iter()
            .any(|marker| lowered.contains(marker))
            .then_some(category)
    })
}

pub(super) fn summarize(statement: &str) -> String {
    statement.chars().take(60).collect()
}

pub(super) fn content_hash(text: &str) -> ContentHash {
    ContentHash::from_blake3(blake3::hash(text.as_bytes()))
}

pub(super) fn hash_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub(super) fn internal_error(error: impl std::fmt::Display) -> MemoryServiceError {
    MemoryServiceError::Internal(error.to_string())
}

pub(super) fn incomplete_forget_error(error: impl std::fmt::Display) -> MemoryServiceError {
    MemoryServiceError::Internal(format!("尚未完全忘记：{error}"))
}
