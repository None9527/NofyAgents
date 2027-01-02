//! Shared wire deserialization helpers for HTTP query parameters and path-bound
//! JSON request bodies backed directly by `nofy-protocol` DTOs.

use super::{HostError, Result, sessions};
use serde::Deserialize;
use serde_json::Value;

pub(super) fn empty_str_as_none<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    Ok(opt.filter(|s| !s.trim().is_empty()))
}

pub(super) fn empty_str_as_none_bool<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some("true") => Ok(Some(true)),
        Some("false") => Ok(Some(false)),
        Some(other) => Err(serde::de::Error::invalid_value(
            serde::de::Unexpected::Str(other),
            &"true or false",
        )),
    }
}

pub(super) fn empty_str_as_none_u64<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(other) => other.parse::<u64>().map(Some).map_err(|_| {
            serde::de::Error::invalid_value(serde::de::Unexpected::Str(other), &"u64")
        }),
    }
}

pub(super) fn empty_str_as_none_usize<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let opt = Option::<String>::deserialize(deserializer)?;
    match opt.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(other) => other.parse::<usize>().map(Some).map_err(|_| {
            serde::de::Error::invalid_value(serde::de::Unexpected::Str(other), &"usize")
        }),
    }
}

pub(super) fn parse_query_enum<T: serde::de::DeserializeOwned + Default>(
    raw: Option<&str>,
    label: &str,
) -> Result<T> {
    match raw {
        None => Ok(T::default()),
        Some(value) => serde_json::from_value(Value::String(value.to_owned()))
            .map_err(|_| HostError::Invalid(format!("invalid {label}: {value}"))),
    }
}

/// Protocol input DTO whose primary identity field is bound from the HTTP path
/// (`Path<String>`) while remaining optional (and verified identical if present)
/// in the JSON request body.
pub(super) trait PathBoundDto: serde::de::DeserializeOwned {
    const ID_FIELD: &'static str;
    fn set_path_id(&mut self, id: String);
}

impl PathBoundDto for nofy_protocol::RunInputRequest {
    const ID_FIELD: &'static str = "run_id";

    fn set_path_id(&mut self, id: String) {
        self.run_id = id;
    }
}

impl PathBoundDto for nofy_protocol::RunControlInput {
    const ID_FIELD: &'static str = "run_id";

    fn set_path_id(&mut self, id: String) {
        self.run_id = id;
    }
}

impl PathBoundDto for nofy_protocol::SessionMutateInput {
    const ID_FIELD: &'static str = "session_id";

    fn set_path_id(&mut self, id: String) {
        self.session_id = id;
    }
}

impl PathBoundDto for nofy_protocol::PolicyRevokeInput {
    const ID_FIELD: &'static str = "grant_id";

    fn set_path_id(&mut self, id: String) {
        self.grant_id = id;
    }
}

/// Streaming JSON wrapper for [`PathBoundDto`] types.
///
/// Decodes directly into `T` without buffering an intermediate `serde_json::Value`,
/// preserving exact `#[serde(deny_unknown_fields)]`, duplicate-field, type, and
/// `missing field` diagnostics for Axum's `Json` rejection envelope while treating
/// `T::ID_FIELD` as optional (`absent` or `null`) on the wire.
pub(super) struct PathBody<T> {
    dto: T,
    body_id: Option<String>,
}

impl<T: PathBoundDto> PathBody<T> {
    pub(super) fn into_with_path_id(mut self, path_id: String) -> Result<T> {
        if let Some(body_id) = &self.body_id {
            sessions::same_id(&path_id, body_id)?;
        }
        self.dto.set_path_id(path_id);
        Ok(self.dto)
    }
}

impl<'de, T: PathBoundDto> Deserialize<'de> for PathBody<T> {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let mut body_id = None;
        let dto = T::deserialize(PathBodyDeserializer {
            inner: deserializer,
            id_field: T::ID_FIELD,
            body_id: &mut body_id,
        })?;
        Ok(Self { dto, body_id })
    }
}

struct PathBodyDeserializer<'a, D> {
    inner: D,
    id_field: &'static str,
    body_id: &'a mut Option<String>,
}

impl<'de, D: serde::Deserializer<'de>> serde::Deserializer<'de> for PathBodyDeserializer<'_, D> {
    type Error = D::Error;

    fn deserialize_any<V: serde::de::Visitor<'de>>(
        self,
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.inner.deserialize_any(PathBodyVisitor {
            inner: visitor,
            id_field: self.id_field,
            body_id: self.body_id,
        })
    }

    fn deserialize_struct<V: serde::de::Visitor<'de>>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        self.inner.deserialize_struct(
            name,
            fields,
            PathBodyVisitor {
                inner: visitor,
                id_field: self.id_field,
                body_id: self.body_id,
            },
        )
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf option unit unit_struct newtype_struct seq tuple
        tuple_struct map enum identifier ignored_any
    }
}

struct PathBodyVisitor<'a, V> {
    inner: V,
    id_field: &'static str,
    body_id: &'a mut Option<String>,
}

impl<'de, V: serde::de::Visitor<'de>> serde::de::Visitor<'de> for PathBodyVisitor<'_, V> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.inner.expecting(formatter)
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(
        self,
        map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        self.inner.visit_map(OptionalIdMapAccess {
            map,
            id_field: self.id_field,
            body_id: self.body_id,
            inner_done: false,
            seen_id: false,
            reading_id: false,
            pending_placeholder: false,
        })
    }
}

struct OptionalIdMapAccess<'a, A> {
    map: A,
    id_field: &'static str,
    body_id: &'a mut Option<String>,
    inner_done: bool,
    seen_id: bool,
    reading_id: bool,
    pending_placeholder: bool,
}

impl<'de, A: serde::de::MapAccess<'de>> serde::de::MapAccess<'de> for OptionalIdMapAccess<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K: serde::de::DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> std::result::Result<Option<K::Value>, Self::Error> {
        use serde::de::IntoDeserializer;
        if self.inner_done {
            return Ok(None);
        }
        if let Some(key) = self.map.next_key::<String>()? {
            if key == self.id_field && !self.seen_id {
                self.seen_id = true;
                self.reading_id = true;
            }
            return seed.deserialize(key.into_deserializer()).map(Some);
        }
        self.inner_done = true;
        if !self.seen_id {
            self.seen_id = true;
            self.pending_placeholder = true;
            return seed
                .deserialize(self.id_field.into_deserializer())
                .map(Some);
        }
        Ok(None)
    }

    fn next_value_seed<V: serde::de::DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> std::result::Result<V::Value, Self::Error> {
        use serde::de::IntoDeserializer;
        if self.pending_placeholder {
            self.pending_placeholder = false;
            return seed.deserialize("".into_deserializer());
        }
        if self.reading_id {
            self.reading_id = false;
            let raw: Option<String> = self.map.next_value()?;
            let forwarded = match raw {
                Some(id) => {
                    *self.body_id = Some(id.clone());
                    id
                }
                None => String::new(),
            };
            return seed.deserialize(forwarded.into_deserializer());
        }
        self.map.next_value_seed(seed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nofy_protocol::{
        ExactU64, PolicyRevokeInput, RunControlAction, RunControlInput, RunInputKind,
        RunInputRequest, SessionMutateAction, SessionMutateInput,
    };

    #[test]
    fn path_body_preserves_wire_validation_and_optional_path_identity() {
        // Omitted and null IDs both bind from the path parameter.
        let omitted: PathBody<RunInputRequest> =
            serde_json::from_str(r#"{"kind":"steer","text":"hi"}"#).unwrap();
        let req = omitted.into_with_path_id("run-1".into()).unwrap();
        assert_eq!(req.run_id, "run-1");
        assert_eq!(req.kind, RunInputKind::Steer);
        assert_eq!(req.text.as_deref(), Some("hi"));

        let null_id: PathBody<RunControlInput> =
            serde_json::from_str(r#"{"run_id":null,"action":"cancel","expected_revision":"7"}"#)
                .unwrap();
        let ctl = null_id.into_with_path_id("run-1".into()).unwrap();
        assert_eq!(ctl.run_id, "run-1");
        assert_eq!(ctl.action, RunControlAction::Cancel);
        assert_eq!(ctl.expected_revision, Some(ExactU64::new(7)));

        // Matching body ID succeeds; mismatched or explicit empty string fails closed.
        let matched: PathBody<SessionMutateInput> =
            serde_json::from_str(r#"{"session_id":"sess-9","action":"close"}"#).unwrap();
        let mut_req = matched.into_with_path_id("sess-9".into()).unwrap();
        assert_eq!(mut_req.session_id, "sess-9");
        assert_eq!(mut_req.action, SessionMutateAction::Close);

        let mismatched: PathBody<PolicyRevokeInput> =
            serde_json::from_str(r#"{"grant_id":"other","expected_revision":"1"}"#).unwrap();
        assert!(mismatched.into_with_path_id("grant-1".into()).is_err());

        let empty_body_id: PathBody<RunInputRequest> =
            serde_json::from_str(r#"{"run_id":"","kind":"steer"}"#).unwrap();
        assert!(empty_body_id.into_with_path_id("run-1".into()).is_err());

        // Strict rejection parity: missing required field preserves exact field name,
        // unknown field / wrong ID type / duplicate ID / noncanonical ExactU64 / non-object fail.
        let missing = serde_json::from_str::<PathBody<RunInputRequest>>(r#"{"text":"hi"}"#)
            .err()
            .unwrap()
            .to_string();
        assert!(missing.contains("missing field `kind`"), "{missing}");

        assert!(
            serde_json::from_str::<PathBody<RunInputRequest>>(r#"{"kind":"steer","extra":1}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<PathBody<RunInputRequest>>(r#"{"run_id":123,"kind":"steer"}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<PathBody<RunInputRequest>>(
                r#"{"run_id":"a","run_id":"b","kind":"steer"}"#
            )
            .is_err()
        );
        assert!(
            serde_json::from_str::<PathBody<RunControlInput>>(
                r#"{"action":"cancel","expected_revision":"01"}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<PathBody<RunInputRequest>>(r#"[]"#).is_err());
    }
}
