//! Canonical decimal string encoding for lossless `u64` values across JSON/JS boundaries.

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{borrow::Cow, fmt, str::FromStr};

/// Maximum cursor value supported by signed 64-bit SQLite integer storage (`i64::MAX`).
pub const MAX_CURSOR: u64 = i64::MAX as u64;

/// Validation errors for [`ExactU64`] parsing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExactU64Error {
    /// Input is not a valid unsigned 64-bit decimal integer (or overflows `u64`).
    InvalidDecimal,
    /// Input parsed as `u64` but is not in canonical form (e.g. `"01"`, `"+1"`, `" 1"`).
    NonCanonical,
    /// Input exceeds [`MAX_CURSOR`] (`i64::MAX`).
    CursorOutOfRange,
}

impl fmt::Display for ExactU64Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDecimal => {
                f.write_str("expected canonical unsigned 64-bit decimal string")
            }
            Self::NonCanonical => f.write_str("noncanonical decimal string"),
            Self::CursorOutOfRange => f.write_str("cursor exceeds signed 64-bit maximum"),
        }
    }
}

impl std::error::Error for ExactU64Error {}

/// A `u64` serialized and deserialized strictly as a canonical base-10 decimal
/// string (`"0"`, `"1"`, `"9007199254740993"`), preserving exact 64-bit
/// precision through IEEE-754 JSON consumers such as JavaScript.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExactU64(u64);

impl ExactU64 {
    /// Construct an [`ExactU64`] from a native `u64`.
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    /// Return the underlying `u64`.
    pub const fn value(self) -> u64 {
        self.0
    }

    /// Format as its canonical decimal string.
    pub fn as_canonical_string(self) -> String {
        self.0.to_string()
    }

    /// Parse a canonical base-10 decimal string (`^(0|[1-9][0-9]*)$`) into `u64`.
    pub fn parse_canonical(raw: &str) -> Result<Self, ExactU64Error> {
        let parsed = raw
            .parse::<u64>()
            .map_err(|_| ExactU64Error::InvalidDecimal)?;
        if parsed.to_string() != raw {
            return Err(ExactU64Error::NonCanonical);
        }
        Ok(Self(parsed))
    }

    /// Parse a canonical base-10 cursor string bounded by `i64::MAX`.
    pub fn parse_cursor(raw: &str) -> Result<Self, ExactU64Error> {
        let parsed = Self::parse_canonical(raw)?;
        if parsed.0 > MAX_CURSOR {
            return Err(ExactU64Error::CursorOutOfRange);
        }
        Ok(parsed)
    }
}

impl From<u64> for ExactU64 {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<ExactU64> for u64 {
    fn from(value: ExactU64) -> Self {
        value.0
    }
}

impl fmt::Display for ExactU64 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for ExactU64 {
    type Err = ExactU64Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_canonical(s)
    }
}

impl Serialize for ExactU64 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.to_string())
    }
}

impl<'de> Deserialize<'de> for ExactU64 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse_canonical(&raw).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for ExactU64 {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("ExactU64")
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^(0|[1-9][0-9]*)$",
            "description": "Canonical base-10 decimal string encoding of an unsigned 64-bit integer."
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_strict_canonical_validation() {
        let big = ExactU64::new(9_007_199_254_740_993);
        let encoded = serde_json::to_string(&big).unwrap();
        assert_eq!(encoded, "\"9007199254740993\"");
        let decoded: ExactU64 = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, big);

        let max = ExactU64::new(u64::MAX);
        assert_eq!(
            ExactU64::parse_canonical(&u64::MAX.to_string()).unwrap(),
            max
        );
        assert_eq!(
            ExactU64::parse_cursor(&u64::MAX.to_string()),
            Err(ExactU64Error::CursorOutOfRange)
        );
        assert_eq!(
            ExactU64::parse_cursor(&i64::MAX.to_string())
                .unwrap()
                .value(),
            MAX_CURSOR
        );

        for invalid in [
            "",
            "01",
            "+1",
            "-1",
            " 1",
            "1 ",
            "1.0",
            "1e3",
            "18446744073709551616",
        ] {
            assert!(
                ExactU64::parse_canonical(invalid).is_err(),
                "expected rejection for {invalid:?}"
            );
            assert!(
                serde_json::from_value::<ExactU64>(serde_json::Value::String(invalid.into()))
                    .is_err(),
                "expected serde rejection for {invalid:?}"
            );
        }
        assert!(serde_json::from_str::<ExactU64>("42").is_err());
    }

    #[test]
    fn json_schema_describes_canonical_decimal_string() {
        let schema = schemars::schema_for!(ExactU64);
        let value = serde_json::to_value(schema).unwrap();
        assert_eq!(value.get("type"), Some(&serde_json::json!("string")));
        assert_eq!(
            value.get("pattern"),
            Some(&serde_json::json!("^(0|[1-9][0-9]*)$"))
        );
    }
}
