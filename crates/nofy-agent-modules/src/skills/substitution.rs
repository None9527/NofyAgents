//! Bounded replacement limits and errors shared by declared skill rendering.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubstitutionLimits {
    pub max_input_bytes: usize,
    pub max_output_bytes: usize,
    pub max_work_bytes: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SubstitutionError {
    #[error("skill substitution input exceeds byte limit")]
    InputLimit,
    #[error("skill substitution output exceeds byte limit")]
    OutputLimit,
    #[error("skill substitution work exceeds byte limit")]
    WorkLimit,
    #[error("skill substitution allocation failed")]
    Allocation,
}
