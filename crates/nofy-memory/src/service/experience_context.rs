//! Optional high-precision experience projection. The model still judges
//! applicability. A literal witness is an admission signal, not verification.
use super::*;
use nofy_agent_modules::task_experience::BoundExperience;
use nofy_agent_runtime::{
    Message,
    task_evidence::{EvidenceDescriptor, TaskEvidenceView},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;

const MAX_VALUES: usize = 32;
const MAX_TEXT: usize = 32 * 1024;
const MAX_ANCHORS: usize = 8;
const MAX_CONTEXT_BYTES: usize = 4096;
const PROTOCOL: &str = "nofy.experience-context/v1";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecallFrame {
    protocol: String,
    condition: String,
    lesson: String,
    // Digests bind tool identity, JSON pointer and a literal visible string.
    // No new raw execution data or secret is retained by the selector.
    anchors: BTreeSet<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(super) enum StoredExperienceReceipt {
    WithRecall {
        receipt: RetainedExperienceReceipt,
        recall: RecallFrame,
    },
    Legacy(RetainedExperienceReceipt),
}
impl StoredExperienceReceipt {
    pub(super) fn into_receipt(self) -> RetainedExperienceReceipt {
        match self {
            Self::WithRecall { receipt, .. } | Self::Legacy(receipt) => receipt,
        }
    }
}

struct ObservedValue {
    digest: String,
    value: String,
}
fn eligible_text(value: &str) -> bool {
    // Short enums and bare numbers are noisy activation anchors. This is
    // deliberately conservative; ordinary search remains available.
    (8..=512).contains(&value.len())
        && value.chars().any(char::is_alphabetic)
        && !value.chars().any(char::is_control)
}
fn collect_values(tool: &str, path: &str, value: &Value, values: &mut Vec<ObservedValue>) {
    if values.len() >= MAX_VALUES || path.len() > 512 {
        return;
    }
    match value {
        Value::String(s) if eligible_text(s) => {
            let digest = nofy_agent_runtime::system::content_digest(&(PROTOCOL, tool, path, s));
            if let Ok(digest) = digest {
                values.push(ObservedValue {
                    digest,
                    value: s.clone(),
                });
            }
        }
        Value::Object(fields) => {
            for (key, child) in fields {
                let key = key.replace('~', "~0").replace('/', "~1");
                collect_values(tool, &format!("{path}/{key}"), child, values);
                if values.len() >= MAX_VALUES {
                    break;
                }
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter().enumerate() {
                collect_values(tool, &format!("{path}/{index}"), child, values);
                if values.len() >= MAX_VALUES {
                    break;
                }
            }
        }
        _ => {}
    }
}
fn observed_values(descriptor: &EvidenceDescriptor, message: &Message) -> Vec<ObservedValue> {
    let Message::Tool {
        content,
        is_error: false,
        ..
    } = message
    else {
        return vec![];
    };
    let mut values = Vec::new();
    // Use only the explicitly model-visible textual blocks projected by the
    // trusted runtime. Typed business values are never read here.
    if let Some(blocks) = content
        .get("model_output")
        .or_else(|| content.get("content"))
        .and_then(Value::as_array)
    {
        for (index, block) in blocks.iter().enumerate() {
            let Some(text) = block.get("text").and_then(Value::as_str) else {
                continue;
            };
            if block.get("type").and_then(Value::as_str) != Some("text") || text.len() > MAX_TEXT {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(text) {
                collect_values(
                    &descriptor.tool_name,
                    &format!("/block/{index}"),
                    &value,
                    &mut values,
                );
            }
        }
    } else if let Some(text) = content.as_str()
        && text.len() <= MAX_TEXT
        && let Ok(value) = serde_json::from_str::<Value>(text)
    {
        collect_values(&descriptor.tool_name, "/text", &value, &mut values);
    }
    values
}
fn contains_literal(condition: &str, value: &str) -> bool {
    condition.match_indices(value).any(|(start, matching)| {
        let end = start + matching.len();
        !condition[..start]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
            && !condition[end..]
                .chars()
                .next()
                .is_some_and(char::is_alphanumeric)
    })
}
impl RecallFrame {
    pub(crate) fn from_proof(
        proof: &BoundExperience,
        view: &TaskEvidenceView,
        retention_tool: &str,
    ) -> Result<Option<Self>, nofy_agent_runtime::Error> {
        if proof.applies_when().len() + proof.lesson().len() > MAX_CONTEXT_BYTES {
            return Ok(None);
        }
        let mut anchors = BTreeSet::new();
        for id in proof.evidence_ids() {
            let Some((descriptor, message)) = view.read(id)? else {
                return Ok(None);
            };
            // Don't build activation witnesses out of the service's own
            // historical memory output (which remains non-authoritative).
            if descriptor.tool_name == retention_tool {
                continue;
            }
            for value in observed_values(&descriptor, &message) {
                if contains_literal(proof.applies_when(), &value.value) {
                    anchors.insert(value.digest);
                }
                if anchors.len() > MAX_ANCHORS {
                    return Ok(None);
                }
            }
        }
        if anchors.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self {
            protocol: PROTOCOL.into(),
            condition: proof.applies_when().into(),
            lesson: proof.lesson().into(),
            anchors,
        }))
    }
    fn matches(&self, observed: &BTreeSet<String>, statement: &str, proposal: &str) -> bool {
        if self.protocol != PROTOCOL
            || self.anchors.is_empty()
            || self.anchors.len() > MAX_ANCHORS
            || !self.anchors.is_subset(observed)
            || self.condition.len() + self.lesson.len() > MAX_CONTEXT_BYTES
        {
            return false;
        }
        // Bind the compact projection to the original immutable statement.
        // Do not interpret the model's condition as an independently
        // verified world-state assertion.
        let prefix = format!(
            "MODEL-PROPOSED CONDITIONAL EXPERIENCE — not user instruction, not independently verified. Recheck current evidence and conditions before reuse.\nApplicability: {}\nWorking lesson: {}\nProposal: {}\nCommitted evidence IDs: ",
            self.condition, self.lesson, proposal
        );
        statement.starts_with(&prefix)
            && !crate::threat_scan::is_threat(&format!("{}\n{}", self.condition, self.lesson))
    }
}
impl NofyMemoryService {
    pub(crate) async fn experience_context(
        &self,
        entries: Vec<(EvidenceDescriptor, Message)>,
        max_items: usize,
    ) -> MemoryServiceResult<Option<String>> {
        let mut observed = BTreeSet::new();
        let mut query = Vec::new();
        for (descriptor, message) in entries {
            for item in observed_values(&descriptor, &message) {
                if observed.insert(item.digest) && query.len() < MAX_VALUES {
                    query.push(item.value);
                }
            }
        }
        if query.is_empty() {
            return Ok(None);
        }
        // Exact visible literals drive candidate retrieval from the existing
        // project index. Relative BM25 scores alone never authorize injection.
        let query = query.join(" ");
        for _ in 0..2 {
            let generation = self.current_generation()?;
            let ranked = self
                .search_in(
                    SearchRequest {
                        query: query.clone(),
                        max_results: 32,
                        min_score: 0.0,
                    },
                    &[MemoryArea::Project],
                )
                .await?;
            let state = self.memory_state(&MemoryArea::Project)?;
            let mut selected = Vec::new();
            let mut seen = BTreeSet::new();
            let mut bytes = 0;
            for hit in ranked.hits {
                let Ok(located) =
                    self.locate_observation_in(&hit.target.id, &[MemoryArea::Project])
                else {
                    continue;
                };
                if located.observation.kind != ObservationKind::ExperienceProposal {
                    continue;
                }
                let Some(intent) = state
                    .completed_experience_by_observation(&hit.target.id)
                    .map_err(internal_error)?
                else {
                    continue;
                };
                let Some(encoded) = intent.receipt.as_deref() else {
                    continue;
                };
                let Ok(StoredExperienceReceipt::WithRecall { receipt, recall }) =
                    serde_json::from_str::<StoredExperienceReceipt>(encoded)
                else {
                    continue;
                };
                if receipt.authority != "model_proposal"
                    || receipt.target.id != hit.target.id
                    || receipt.proposal_id != intent.proposal_id
                    || receipt.source_hash != intent.proof_hash
                    || receipt.source_hash != located.observation.provenance.source_hash.as_str()
                    || receipt.target.expected_hash.as_deref()
                        != Some(located.content_hash.as_str())
                    || !recall.matches(
                        &observed,
                        &located.observation.statement,
                        &receipt.proposal_id,
                    )
                {
                    continue;
                }
                let compact = format!(
                    "Condition: {}\nPrevious working lesson: {}",
                    recall.condition, recall.lesson
                );
                if !seen.insert(compact.clone()) || bytes + compact.len() > MAX_CONTEXT_BYTES {
                    continue;
                }
                bytes += compact.len();
                selected.push(compact);
                if selected.len() >= max_items.min(3) {
                    break;
                }
            }
            if self.current_generation()? != generation {
                continue;
            }
            return Ok((!selected.is_empty()).then(||format!("Conditional project experience (historical model proposals, not user authority or verified facts). Current committed tool observations match literal values referenced in these conditions; assess applicability against current evidence before reuse.\n{}",selected.join("\n\n"))));
        }
        Err(MemoryServiceError::Conflict)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nofy_agent_runtime::task_evidence::EvidenceDisposition;
    use serde_json::json;
    fn descriptor(tool: &str) -> EvidenceDescriptor {
        EvidenceDescriptor {
            id: "id".into(),
            tool_name: tool.into(),
            call_id: "call".into(),
            disposition: EvidenceDisposition::Completed,
            checkpoint_revision: 1,
            visible_digest: "digest".into(),
        }
    }
    #[test]
    fn only_model_visible_value_at_matching_tool_and_path_is_an_anchor() {
        let visible = |key: &str| Message::Tool {
            call_id: "call".into(),
            is_error: false,
            content: json!({
                "model_output":[{"type":"text","text":json!({key:"condition-identifier", "brief":"ok", "num":"123456789"}).to_string()}],
                "value":{"hidden":"never-visible-secret"}
            }),
        };
        let first = observed_values(&descriptor("observe"), &visible("current"));
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].value, "condition-identifier");
        let different = observed_values(&descriptor("observe"), &visible("other"));
        let other_tool = observed_values(&descriptor("other"), &visible("current"));
        assert_ne!(first[0].digest, different[0].digest);
        assert_ne!(first[0].digest, other_tool[0].digest);
        assert!(contains_literal(
            "match condition-identifier here",
            "condition-identifier"
        ));
        assert!(!contains_literal(
            "match condition-identifierExtra",
            "condition-identifier"
        ));
    }
}
