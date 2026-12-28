//! Approval contracts; proposal/acceptance authority lives in the backend.
use crate::{Error, ToolCall, lease::LeaseAuthority};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub run_id: String,
    pub thread_id: String,
    pub step: usize,
    pub call: ToolCall,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingApproval {
    #[serde(flatten)]
    pub request: ApprovalRequest,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub can_allow_for_session: bool,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub scope_offer: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    #[serde(rename = "ask", alias = "build")]
    Build,
    #[serde(rename = "auto", alias = "guarded")]
    Guarded,
    #[serde(rename = "full_access", alias = "yolo")]
    Yolo,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalScope {
    #[default]
    Once,
    Root,
    Thread,
    Session,
}
impl ApprovalScope {
    pub fn name(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Root => "root",
            Self::Thread => "thread",
            Self::Session => "session",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalGrant {
    pub protocol: String,
    pub grant_id: String,
    pub scope: String,
    pub anchor: String,
    pub policy_id: String,
    pub rule_key: String,
    pub summary: Value,
    pub source_approval: String,
    pub allow: bool,
    pub revision: u64,
    pub active: bool,
    pub created_at_ms: u64,
    pub revoke_command_id: Option<String>,
}

impl ApprovalRequest {
    pub fn key(&self) -> Result<String, Error> {
        if let Some(policy) = &self.policy_id {
            if policy.len() != 64
                || !policy
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(Error::Checkpoint("invalid approval policy identity".into()));
            }
            return serde_json::to_string(&(
                &self.run_id,
                &self.thread_id,
                self.step,
                &self.call.id,
                policy,
            ))
            .map_err(|e| Error::Checkpoint(format!("approval receipt encoding: {e}")));
        }
        serde_json::to_string(&(&self.run_id, &self.thread_id, self.step, &self.call.id))
            .map_err(|e| Error::Checkpoint(format!("approval receipt encoding: {e}")))
    }
}

/// Compiled policy evidence passed to the backend. The private policy hint
/// capability remains distinct; deserializing this data does not authorize it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleApprovalEvidence {
    pub policy_id: String,
    pub rule_key: String,
    pub summary: Value,
}
impl RuleApprovalEvidence {
    #[cfg(any(feature = "sqlite", feature = "network-storage"))]
    pub(crate) fn validate_for(&self, request: &ApprovalRequest) -> Result<(), Error> {
        fn digest(value: &str) -> bool {
            value.len() == 64
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }
        if request.policy_id.as_deref() != Some(&self.policy_id)
            || !digest(&self.policy_id)
            || !digest(&self.rule_key)
        {
            return Err(Error::Checkpoint(
                "invalid compiled approval rule identity".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(any(feature = "sqlite", feature = "network-storage"))]
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ApprovalRuleOffer {
    pub(crate) hint: RuleApprovalEvidence,
    pub(crate) anchors: std::collections::BTreeMap<String, String>,
    pub(crate) request_digest: String,
}
/// Public projection of the *stored original* authority offer. Never
/// recompute a grant from the current request or disclose anchor identities.
#[cfg(any(feature = "sqlite", feature = "network-storage"))]
pub(crate) fn public_approval_scope_offer(
    payload: &Value,
    request: &ApprovalRequest,
) -> Result<Value, Error> {
    let Some(raw) = payload.get("_rule_offer").filter(|offer| !offer.is_null()) else {
        return Ok(serde_json::json!({"scopes":["once"],"memory":"not_offered"}));
    };
    let offer: ApprovalRuleOffer = serde_json::from_value(raw.clone())
        .map_err(|_| Error::Checkpoint("invalid stored approval offer".into()))?;
    offer.hint.validate_for(request)?;
    if offer.request_digest != crate::system::content_digest(request)? {
        return Err(Error::Checkpoint("stored offer request changed".into()));
    }
    Ok(
        serde_json::json!({"policy_id":offer.hint.policy_id,"match":offer.hint.summary,
       "scopes":std::iter::once("once".to_string()).chain(offer.anchors.keys().cloned()).collect::<Vec<_>>(),
       "memory":"only this compiled rule and the selected original scope"}),
    )
}

#[async_trait::async_trait]
pub trait ApprovalLifecycle: LeaseAuthority {
    async fn request_approval(
        &self,
        proof: &Self::Proof,
        request: ApprovalRequest,
        rule: Option<RuleApprovalEvidence>,
    ) -> Result<(Option<bool>, Value), Error>;
    async fn decide_approval(
        &self,
        request: &ApprovalRequest,
        allow: bool,
        scope: ApprovalScope,
        continue_root: Option<&str>,
    ) -> Result<(), Error>;
    async fn decide_fenced_approval(
        &self,
        proof: &Self::Proof,
        root: &str,
        request: &ApprovalRequest,
        allow: bool,
        scope: ApprovalScope,
    ) -> Result<(), Error>;
    async fn revoke_approval(
        &self,
        grant_id: &str,
        revision: u64,
        command: &str,
    ) -> Result<ApprovalGrant, Error>;
}
