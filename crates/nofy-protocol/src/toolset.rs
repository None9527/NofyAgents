//! Orthogonal capability bitmask controlling CLI, SDK, and MCP operation visibility.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

/// Capability bit for always-visible meta operations (`describe`, `schema`).
pub const CAP_META: u8 = 0;
/// Capability bit for `run` operations (5 session + 6 run = 11 ops).
pub const CAP_RUN: u8 = 1 << 0;
/// Capability bit for `build` operations (6 project + 4 release + 6 package = 16 ops).
pub const CAP_BUILD: u8 = 1 << 1;
/// Capability bit for `eval` operations (2 eval + 3 gate = 5 ops).
pub const CAP_EVAL: u8 = 1 << 2;
/// Capability bit for `ops` operations (7 MCP + 2 CLI-only = 9 ops).
pub const CAP_OPS: u8 = 1 << 3;
/// Capability bitmask enabling every capability group.
pub const CAP_FULL: u8 = CAP_RUN | CAP_BUILD | CAP_EVAL | CAP_OPS;

/// Error returned when parsing an invalid [`ToolsetMask`] specification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolsetParseError(pub String);

impl fmt::Display for ToolsetParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ToolsetParseError {}

/// Orthogonal capability bitmask supporting single profiles (`run`, `build`, `eval`,
/// `ops`, `full`) and comma-separated combinations (e.g. `run,build`, `build,eval`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "String", into = "String")]
pub struct ToolsetMask(u8);

impl ToolsetMask {
    /// Default minimal runtime profile (`meta` + `run`: 13 MCP tools).
    pub const RUN: Self = Self(CAP_RUN);
    /// Authoring, release, and package profile (`meta` + `build`: 18 MCP tools).
    pub const BUILD: Self = Self(CAP_BUILD);
    /// Evaluation and promotion-gate profile (`meta` + `eval`: 7 MCP tools).
    pub const EVAL: Self = Self(CAP_EVAL);
    /// Operations, resources, policy, terminal, and credentials profile (`meta` + `ops`).
    pub const OPS: Self = Self(CAP_OPS);
    /// Full capability mask (`meta` + `run` + `build` + `eval` + `ops`: 43 SDK / 41 MCP).
    pub const FULL: Self = Self(CAP_FULL);

    /// Canonical single-profile names accepted by `--toolset`.
    pub const PROFILE_NAMES: &'static [&'static str] = &["run", "build", "eval", "ops", "full"];

    /// Raw bitmask value.
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Combine two capability masks with bitwise OR.
    pub const fn union(self, other: Self) -> Self {
        Self((self.0 | other.0) & CAP_FULL)
    }

    /// Return `true` if every bit in `other` is enabled in `self`.
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    /// Return `true` if an operation with `capability_bit` is visible under this mask.
    /// Meta operations (`CAP_META == 0`) are always visible.
    pub const fn allows_bit(self, capability_bit: u8) -> bool {
        capability_bit == CAP_META || (self.0 & capability_bit) != 0
    }

    /// Return canonical string representation (`"full"` or comma-joined sorted group names).
    pub fn canonical_name(self) -> String {
        if self.0 == CAP_FULL {
            return "full".to_owned();
        }
        let mut parts = Vec::with_capacity(4);
        if (self.0 & CAP_RUN) != 0 {
            parts.push("run");
        }
        if (self.0 & CAP_BUILD) != 0 {
            parts.push("build");
        }
        if (self.0 & CAP_EVAL) != 0 {
            parts.push("eval");
        }
        if (self.0 & CAP_OPS) != 0 {
            parts.push("ops");
        }
        if parts.is_empty() {
            "run".to_owned()
        } else {
            parts.join(",")
        }
    }

    /// Parse a single profile name or comma-separated profile list.
    pub fn parse(raw: &str) -> Result<Self, ToolsetParseError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ToolsetParseError(
                "toolset must be one or more comma-separated profiles from: run, build, eval, ops, full"
                    .to_owned(),
            ));
        }
        let mut bits = 0u8;
        for segment in trimmed.split(',') {
            let token = segment.trim();
            let bit = match token {
                "run" => CAP_RUN,
                "build" => CAP_BUILD,
                "eval" => CAP_EVAL,
                "ops" => CAP_OPS,
                "full" => CAP_FULL,
                _ => {
                    return Err(ToolsetParseError(format!(
                        "invalid toolset profile `{token}`; expected comma-separated subset of: run, build, eval, ops, full"
                    )));
                }
            };
            bits |= bit;
        }
        Ok(Self(bits))
    }
}

impl Default for ToolsetMask {
    fn default() -> Self {
        Self::RUN
    }
}

impl FromStr for ToolsetMask {
    type Err = ToolsetParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for ToolsetMask {
    type Error = ToolsetParseError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<ToolsetMask> for String {
    fn from(mask: ToolsetMask) -> Self {
        mask.canonical_name()
    }
}

impl fmt::Display for ToolsetMask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical_name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_and_combined_profiles() {
        assert_eq!(ToolsetMask::default(), ToolsetMask::RUN);
        assert_eq!(ToolsetMask::parse("run").unwrap(), ToolsetMask::RUN);
        assert_eq!(ToolsetMask::parse("build").unwrap(), ToolsetMask::BUILD);
        assert_eq!(ToolsetMask::parse("eval").unwrap(), ToolsetMask::EVAL);
        assert_eq!(ToolsetMask::parse("ops").unwrap(), ToolsetMask::OPS);
        assert_eq!(ToolsetMask::parse("full").unwrap(), ToolsetMask::FULL);

        let combo = ToolsetMask::parse("eval,run,build").unwrap();
        assert_eq!(combo.canonical_name(), "run,build,eval");
        assert!(combo.allows_bit(CAP_META));
        assert!(combo.allows_bit(CAP_RUN));
        assert!(combo.allows_bit(CAP_BUILD));
        assert!(combo.allows_bit(CAP_EVAL));
        assert!(!combo.allows_bit(CAP_OPS));

        let all = ToolsetMask::parse("run,build,eval,ops").unwrap();
        assert_eq!(all, ToolsetMask::FULL);
        assert_eq!(all.canonical_name(), "full");

        for invalid in ["", ",", "run,", "development", "operations", "unknown"] {
            assert!(
                ToolsetMask::parse(invalid).is_err(),
                "expected error for {invalid:?}"
            );
        }
    }
}
