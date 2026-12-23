//! Pure operator-owned bounded composition grant, shared by the SDK factory
//! and source preset schemas. It is not a Runtime execution paradigm.
use crate::ProgramKindDto;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_PROGRAMS: usize = 32;
pub const MAX_OPTIONAL_PINS: usize = 256;
const fn default_nodes() -> u32 {
    32
}
const fn default_agents() -> u32 {
    8
}
const fn default_workflows() -> u32 {
    8
}
const fn default_runtimes() -> u32 {
    8
}
const fn default_parallelism() -> u32 {
    4
}
const fn default_loops() -> u32 {
    4
}

/// Exact allowed public entry names and kinds. Embedded workflow Agents may
/// have arbitrary local IDs under the aggregate graph bounds. Available pins
/// are an optional pool, not requirements to retain every module.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StructuralBuildGrant {
    pub entry_program: String,
    pub programs: BTreeMap<String, Vec<ProgramKindDto>>,
    #[serde(default)]
    pub available_module_digests: Vec<String>,
    #[serde(default = "default_nodes")]
    pub max_workflow_nodes: u32,
    #[serde(default = "default_agents")]
    pub max_workflow_agents: u32,
    #[serde(default = "default_workflows")]
    pub max_workflows: u32,
    #[serde(default = "default_runtimes")]
    pub max_tool_runtimes: u32,
    #[serde(default = "default_parallelism")]
    pub max_parallelism: u32,
    #[serde(default = "default_loops")]
    pub max_loop_iterations: u32,
    #[serde(default)]
    pub allow_human_nodes: bool,
}

impl StructuralBuildGrant {
    /// Pure validation of trusted configuration before a runtime is built.
    pub fn validate(&self) -> Result<(), String> {
        fn token(s: &str) -> bool {
            !s.trim().is_empty()
                && s.len() <= 256
                && !s.chars().any(char::is_control)
                && !s.contains('*')
        }
        if !token(&self.entry_program)
            || self.programs.is_empty()
            || self.programs.len() > MAX_PROGRAMS
            || !self.programs.contains_key(&self.entry_program)
            || self.available_module_digests.len() > MAX_OPTIONAL_PINS
            || self.max_workflow_nodes > 1024
            || self.max_workflow_agents > 128
            || self.max_workflows > 128
            || self.max_tool_runtimes > 128
            || !(1..=32).contains(&self.max_parallelism)
            || self.max_loop_iterations > 128
        {
            return Err("invalid bounded structure grant".into());
        }
        let mut pins = BTreeSet::new();
        for pin in &self.available_module_digests {
            if pin.len() != 64
                || !pin
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || !pins.insert(pin)
            {
                return Err("invalid or duplicate available structure module digest".into());
            }
        }
        for (name, kinds) in &self.programs {
            if !token(name)
                || kinds.is_empty()
                || kinds.len() > 3
                || kinds
                    .iter()
                    .enumerate()
                    .any(|(i, k)| kinds.iter().take(i).any(|other| other == k))
            {
                return Err("structure requires exact program names and unique kinds".into());
            }
        }
        Ok(())
    }

    /// Authoring configuration schema, intentionally separate from operation
    /// input schemas. Bounds here and runtime validation agree.
    pub fn schema() -> Value {
        json!({
            "type":"object","additionalProperties":false,
            "required":["entry_program","programs"],
            "properties":{
                "entry_program":{"type":"string","minLength":1,"maxLength":256},
                "programs":{"type":"object","minProperties":1,"maxProperties":MAX_PROGRAMS,
                    "additionalProperties":{"type":"array","minItems":1,"maxItems":3,"uniqueItems":true,
                        "items":{"enum":["agent","tool","workflow"]}}},
                "available_module_digests":{"type":"array","maxItems":MAX_OPTIONAL_PINS,"uniqueItems":true,"items":{"type":"string","pattern":"^[0-9a-f]{64}$"}},
                "max_workflow_nodes":{"type":"integer","minimum":0,"maximum":1024,"default":default_nodes()},
                "max_workflow_agents":{"type":"integer","minimum":0,"maximum":128,"default":default_agents()},
                "max_workflows":{"type":"integer","minimum":0,"maximum":128,"default":default_workflows()},
                "max_tool_runtimes":{"type":"integer","minimum":0,"maximum":128,"default":default_runtimes()},
                "max_parallelism":{"type":"integer","minimum":1,"maximum":32,"default":default_parallelism()},
                "max_loop_iterations":{"type":"integer","minimum":0,"maximum":128,"default":default_loops()},
                "allow_human_nodes":{"type":"boolean","default":false}
            }
        })
    }
}
