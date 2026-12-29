use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::LazyLock};

pub const PROTOCOL: &str = nofy_protocol::KERNEL_PROTOCOL;
pub use nofy_protocol::{
    CONTRACT_REVISION, ERROR_CODES, Envelope, EnvelopeError, EnvelopeStatus, ErrorCode,
    ErrorCodeSpec, ErrorOrigin, ExactU64, KERNEL_PROTOCOL, OPERATIONS, OperationExport,
    OperationSpec, ProtocolSpec, SSE_STREAMS, SseStreamSpec, ToolsetMask, ToolsetParseError,
    contract_document, envelope_schema, lookup_cli_path, lookup_mcp_tool, lookup_operation,
    operations_for_mask,
};

static VALIDATORS: LazyLock<
    BTreeMap<&'static str, std::result::Result<jsonschema::Validator, String>>,
> = LazyLock::new(|| {
    OPERATIONS
        .iter()
        .map(|spec| {
            let schema = spec.input_schema();
            let compiled = jsonschema::validator_for(&schema).map_err(|err| err.to_string());
            (spec.operation, compiled)
        })
        .collect()
});

/// Return the authoritative slice of all 43 `nofy.kernel` operations.
pub fn operations() -> &'static [OperationSpec] {
    OPERATIONS
}

pub(crate) fn set_field(target: &mut Value, key: &str, value: Value) {
    if !target.is_object() {
        *target = Value::Object(serde_json::Map::new());
    }
    if let Some(map) = target.as_object_mut() {
        map.insert(key.to_owned(), value);
    }
}

/// Return up to three closest candidate names to `name`, nearest first.
pub fn nearest<'a>(name: &str, candidates: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    fn distance(a: &str, b: &str) -> usize {
        let b: Vec<char> = b.chars().collect();
        let mut prev: Vec<usize> = (0..=b.len()).collect();
        let mut curr = Vec::with_capacity(b.len() + 1);
        for (i, ca) in a.chars().enumerate() {
            curr.clear();
            curr.push(i + 1);
            let mut left = i + 1;
            for ((cb, &diag), &up) in b.iter().zip(prev.iter()).zip(prev.iter().skip(1)) {
                let cost = (diag + usize::from(ca != *cb)).min(left + 1).min(up + 1);
                curr.push(cost);
                left = cost;
            }
            std::mem::swap(&mut prev, &mut curr);
        }
        prev.last().copied().unwrap_or(0)
    }

    let wanted = name.trim().to_lowercase();
    if wanted.is_empty() {
        return Vec::new();
    }
    let limit = (wanted.chars().count() / 3).max(2);
    let mut scored: Vec<(usize, &str)> = candidates
        .into_iter()
        .filter_map(|candidate| {
            let lowered = candidate.to_lowercase();
            let score = distance(&wanted, &lowered);
            let related = lowered.contains(&wanted) || wanted.contains(&lowered);
            (score <= limit || related)
                .then_some((if related { score.min(limit) } else { score }, candidate))
        })
        .collect();
    scored.sort();
    scored
        .into_iter()
        .take(3)
        .map(|(_, candidate)| candidate.to_owned())
        .collect()
}

/// Look up an [`OperationSpec`] by canonical operation name, returning structured
/// suggestions when the name is unknown.
pub fn operation(name: &str) -> Result<&'static OperationSpec> {
    lookup_operation(name).ok_or_else(|| {
        let suggestions = nearest(name, OPERATIONS.iter().map(|spec| spec.operation));
        let mut error = Error::new(
            "unsupported_operation",
            if suggestions.is_empty() {
                format!("unknown operation: {name}; `describe` lists the available operations")
            } else {
                format!(
                    "unknown operation: {name}; did you mean {}?",
                    suggestions.join(" or ")
                )
            },
        );
        error.details = json!({"origin": "adapter", "suggestions": suggestions});
        error
    })
}

/// Describe a JSON Schema validation error without echoing offending values
/// (inputs may contain sensitive tokens or user data).
fn violation(error: &jsonschema::ValidationError<'_>) -> String {
    use jsonschema::error::{TypeKind, ValidationErrorKind as Kind};
    fn short(value: &Value) -> String {
        let text = value.to_string();
        if text.chars().count() > 160 {
            format!("{}…", text.chars().take(160).collect::<String>())
        } else {
            text
        }
    }
    match error.kind() {
        Kind::AdditionalProperties { unexpected } => {
            format!("unknown fields: {}", unexpected.join(", "))
        }
        Kind::Type { kind } => match kind {
            TypeKind::Single(only) => format!("expected {only}"),
            TypeKind::Multiple(set) => format!(
                "expected {}",
                set.iter()
                    .map(|item| item.to_string())
                    .collect::<Vec<_>>()
                    .join(" or ")
            ),
        },
        Kind::Enum { options } => format!("must be one of {}", short(options)),
        Kind::Constant { expected_value } => format!("must equal {}", short(expected_value)),
        Kind::Minimum { limit } => format!("must be at least {limit}"),
        Kind::Maximum { limit } => format!("must be at most {limit}"),
        Kind::ExclusiveMinimum { limit } => format!("must be greater than {limit}"),
        Kind::ExclusiveMaximum { limit } => format!("must be less than {limit}"),
        Kind::MinLength { limit } => format!("must be at least {limit} characters"),
        Kind::MaxLength { limit } => format!("must be at most {limit} characters"),
        Kind::MinItems { limit } => format!("must have at least {limit} items"),
        Kind::MaxItems { limit } => format!("must have at most {limit} items"),
        Kind::MinProperties { limit } => format!("must have at least {limit} properties"),
        Kind::MaxProperties { limit } => format!("must have at most {limit} properties"),
        Kind::Pattern { pattern } => format!("must match the pattern {pattern}"),
        Kind::UniqueItems => "items must be unique".to_owned(),
        Kind::OneOfNotValid { .. } => {
            "matches none of the allowed shapes (oneOf); check the discriminating field".to_owned()
        }
        Kind::OneOfMultipleValid { .. } => "matches more than one allowed shape (oneOf)".to_owned(),
        Kind::AnyOf { .. } => "matches none of the allowed shapes (anyOf)".to_owned(),
        _ => format!(
            "value violates {}",
            error
                .schema_path()
                .to_string()
                .rsplit('/')
                .next()
                .unwrap_or("contract")
        ),
    }
}

/// Validate `input` locally against `spec.input_schema()` for `operation_name`.
pub fn validate(operation_name: &str, input: &Value) -> Result<()> {
    let spec = operation(operation_name)?;
    let validator = VALIDATORS
        .get(spec.operation)
        .ok_or_else(|| Error::new("local_input", "missing operation validator"))?
        .as_ref()
        .map_err(|_| Error::new("local_input", "invalid protocol operation schema"))?;

    if validator.iter_errors(input).next().is_some() {
        let issues: Vec<Value> = validator
            .iter_errors(input)
            .take(8)
            .map(|error| {
                let mut path = error.instance_path().to_string();
                let message = if let jsonschema::error::ValidationErrorKind::Required { property } =
                    error.kind()
                {
                    if let Some(name) = property.as_str() {
                        path.push('/');
                        path.push_str(&name.replace('~', "~0").replace('/', "~1"));
                    }
                    if property.as_str() == Some("expected_revision") {
                        "required field is missing: pass the revision you last read, unchanged"
                            .to_owned()
                    } else {
                        "required field is missing".to_owned()
                    }
                } else {
                    violation(&error)
                };
                json!({
                    "path": path,
                    "schema_path": error.schema_path().to_string(),
                    "message": message,
                })
            })
            .collect();

        let path = issues
            .first()
            .and_then(|value| value.get("path"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let first = issues
            .first()
            .and_then(|value| value.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("invalid value");
        let at = if path.is_empty() {
            "the input root"
        } else {
            path
        };
        return Err(Error {
            code: "local_input".into(),
            message: format!("input does not match {} at {at}: {first}", spec.operation),
            details: json!({
                "origin": "adapter",
                "operation": spec.operation,
                "path": path,
                "issues": issues,
            }),
            unconfirmed: false,
            refs: BTreeMap::new(),
        });
    }
    Ok(())
}

/// Structured client/kernel error carrying canonical `ErrorCode` string, details,
/// unconfirmed-write flag, and preserved business references.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct Error {
    pub code: String,
    pub message: String,
    pub details: Value,
    pub unconfirmed: bool,
    pub refs: BTreeMap<String, Option<String>>,
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: json!({"origin": "adapter"}),
            unconfirmed: false,
            refs: BTreeMap::new(),
        }
    }

    /// Return the canonical CLI exit code for this error via [`ErrorCode::exit_code`].
    pub fn exit_code(&self) -> i32 {
        error_exit_code(&self.code)
    }
}

impl From<nofy_agent_project::Error> for Error {
    fn from(error: nofy_agent_project::Error) -> Self {
        Self {
            code: error.code,
            message: error.message,
            details: error.details,
            unconfirmed: false,
            refs: BTreeMap::new(),
        }
    }
}

impl From<ToolsetParseError> for Error {
    fn from(error: ToolsetParseError) -> Self {
        Self::new("local_input", error.0)
    }
}

impl From<serde_json::Error> for Error {
    /// Report where and what kind of JSON failure occurred without echoing user data.
    fn from(error: serde_json::Error) -> Self {
        use serde_json::error::Category;
        let message = match error.classify() {
            Category::Syntax => format!(
                "invalid JSON syntax at line {} column {}",
                error.line(),
                error.column()
            ),
            Category::Data => format!(
                "JSON value has the wrong shape or type at line {} column {}",
                error.line(),
                error.column()
            ),
            Category::Eof => "JSON ended unexpectedly".to_owned(),
            Category::Io => "JSON could not be read".to_owned(),
        };
        Self::new("local_input", message)
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::new("local_io", error.to_string())
    }
}

/// Construct a successful `nofy.kernel` [`Envelope`].
pub fn envelope_ok(operation: &str, data: Value) -> Envelope {
    Envelope {
        protocol: PROTOCOL.to_owned(),
        operation: operation.to_owned(),
        status: EnvelopeStatus::Ok,
        data,
        error: None,
        refs: BTreeMap::new(),
        next_cursor: None,
    }
}

/// Construct an accepted (HTTP 202 / async prepared) `nofy.kernel` [`Envelope`].
pub fn envelope_accepted(operation: &str, data: Value) -> Envelope {
    Envelope {
        protocol: PROTOCOL.to_owned(),
        operation: operation.to_owned(),
        status: EnvelopeStatus::Accepted,
        data,
        error: None,
        refs: BTreeMap::new(),
        next_cursor: None,
    }
}

/// Construct a failed or unconfirmed `nofy.kernel` [`Envelope`].
pub fn envelope_failed(operation: &str, error: Error) -> Envelope {
    Envelope {
        protocol: PROTOCOL.to_owned(),
        operation: operation.to_owned(),
        status: if error.unconfirmed {
            EnvelopeStatus::Unconfirmed
        } else {
            EnvelopeStatus::Error
        },
        data: Value::Null,
        error: Some(EnvelopeError {
            code: error.code,
            message: error.message,
            details: error.details,
        }),
        refs: error.refs,
        next_cursor: None,
    }
}

/// Map a wire error code string to its canonical CLI exit code using `nofy_protocol::ErrorCode::exit_code`.
pub fn error_exit_code(code: &str) -> i32 {
    ErrorCode::from_code(code).map_or(7, ErrorCode::exit_code)
}

/// Convenience helpers on the unified [`Envelope`] type.
pub trait EnvelopeExt {
    fn is_error(&self) -> bool;
    fn error_code(&self) -> Option<&str>;
    fn exit_code(&self) -> i32;
}

impl EnvelopeExt for Envelope {
    fn is_error(&self) -> bool {
        self.error.is_some()
            || matches!(
                self.status,
                EnvelopeStatus::Error | EnvelopeStatus::Unconfirmed
            )
    }

    fn error_code(&self) -> Option<&str> {
        self.error.as_ref().map(|err| err.code.as_str())
    }

    fn exit_code(&self) -> i32 {
        if !self.is_error() {
            return 0;
        }
        self.error_code().map_or(7, error_exit_code)
    }
}

pub fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| Error::new("local_input", format!("{key} is required")))
}

pub fn identity(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_envelopes_validate_against_canonical_envelope_schema() {
        let schema = envelope_schema();
        let validator = jsonschema::validator_for(&schema).unwrap();

        let ok = envelope_ok("describe", json!({"protocol": PROTOCOL}));
        let accepted = envelope_accepted("run.start", json!({"run_id": "r1"}));
        let failed = envelope_failed("run.start", Error::new("local_input", "bad input"));
        let mut unconfirmed_err = Error::new("result_unconfirmed", "timeout");
        unconfirmed_err.unconfirmed = true;
        let unconfirmed = envelope_failed("run.start", unconfirmed_err);

        for env in [ok, accepted, failed, unconfirmed] {
            let val = serde_json::to_value(&env).unwrap();
            let errors: Vec<String> = validator
                .iter_errors(&val)
                .map(|e| format!("{}: {e}", e.instance_path()))
                .collect();
            assert!(
                errors.is_empty(),
                "envelope failed schema: {errors:?}\n{val}"
            );
        }
    }

    #[test]
    fn exit_codes_delegate_directly_to_protocol_error_codes() {
        for spec in ERROR_CODES {
            assert_eq!(error_exit_code(spec.code), spec.error.exit_code());
            let env = envelope_failed("describe", Error::new(spec.code, "boom"));
            assert_eq!(env.exit_code(), spec.exit_code);
        }
        assert_eq!(error_exit_code("unregistered_code"), 7);
        assert_eq!(envelope_ok("describe", json!({})).exit_code(), 0);
        assert_eq!(envelope_accepted("run.start", json!({})).exit_code(), 0);
    }
}
