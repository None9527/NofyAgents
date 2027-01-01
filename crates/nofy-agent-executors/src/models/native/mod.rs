//! Versioned native protocol data-plane implementations.
pub(crate) mod chat;
pub(crate) mod chat_request;
mod control;
mod messages;
mod responses;
pub(crate) mod structured_request;
mod value;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeCodec {
    ChatCompletionsV1,
    ChatCompletionsV2,
    ResponsesV1,
    ResponsesV2,
    MessagesV1,
    MessagesV2,
    MessagesV3,
}
impl NativeCodec {
    pub(crate) fn has_native_control(self) -> bool {
        matches!(
            self,
            Self::ChatCompletionsV2 | Self::ResponsesV2 | Self::MessagesV3
        )
    }

    pub(crate) fn control(
        self,
        input: &serde_json::Value,
        cap: usize,
    ) -> Result<serde_json::Value, nofy_agent_runtime::Error> {
        match self {
            Self::ChatCompletionsV2 => control::evaluate(input, cap, control::Provider::Chat),
            Self::ResponsesV2 => control::evaluate(input, cap, control::Provider::Responses),
            Self::MessagesV3 => control::evaluate(input, cap, control::Provider::Messages),
            _ => Err(crate::models::failure("native_control_unavailable")),
        }
    }

    fn structured_wire_codec(self) -> Self {
        match self {
            Self::ResponsesV2 => Self::ResponsesV1,
            Self::MessagesV3 => Self::MessagesV2,
            other => other,
        }
    }
    pub(crate) fn history(
        self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, nofy_agent_runtime::Error> {
        match self {
            Self::ChatCompletionsV1 | Self::ChatCompletionsV2 => chat_request::history(input),
            other => structured_request::history(input, other.structured_wire_codec()),
        }
    }
    pub(crate) fn render(
        self,
        input: &serde_json::Value,
        cap: usize,
    ) -> Result<serde_json::Value, nofy_agent_runtime::Error> {
        match self {
            Self::ChatCompletionsV1 | Self::ChatCompletionsV2 => {
                chat_request::render(input, cap, false)
            }
            other => structured_request::render(input, cap, other.structured_wire_codec(), false),
        }
    }
    pub(crate) fn render_wire(
        self,
        input: &serde_json::Value,
        cap: usize,
    ) -> Result<serde_json::Value, nofy_agent_runtime::Error> {
        match self {
            Self::ChatCompletionsV1 | Self::ChatCompletionsV2 => {
                chat_request::render(input, cap, true)
            }
            other => structured_request::render(input, cap, other.structured_wire_codec(), true),
        }
    }
    pub(crate) fn validates_control(self, source: &str) -> bool {
        use sha2::{Digest, Sha256};
        match self {
            Self::MessagesV1 => {
                format!("{:x}", Sha256::digest(source.as_bytes()))
                    == "9233cfbfd297414c5b7a00a2b3479d2e04c36e96bb90543c3fa5a93296e1bc7b"
            }
            Self::MessagesV2 => {
                format!("{:x}", Sha256::digest(source.as_bytes()))
                    == "116a61a26427df29cccbe7678339e85a755235f8aa88ed668ad6ffdecf775ca4"
            }
            Self::ResponsesV1 => {
                format!("{:x}", Sha256::digest(source.as_bytes()))
                    == "eef5ce5ac27f6b4ac28064c6ddcc0b9c0ff845cefdf2ad5ffc8ccaca28a2fe70"
            }
            Self::ChatCompletionsV2 | Self::ResponsesV2 | Self::MessagesV3 => source.is_empty(),
            Self::ChatCompletionsV1 => {
                format!("{:x}", Sha256::digest(source.as_bytes()))
                    == "b079c33ed21bd8555189093599d15454c59740889da9f9c2ab6fa6b6bf0a9cd2"
            }
        }
    }
}

pub(crate) enum NativeStream {
    Chat(chat::ChatStream),
    Responses(responses::ResponsesStream),
    Messages(messages::MessagesStream),
}
impl NativeStream {
    pub(crate) fn new(
        codec: NativeCodec,
        state: serde_json::Value,
        cap: usize,
    ) -> Result<Self, nofy_agent_runtime::Error> {
        Ok(match codec {
            NativeCodec::ChatCompletionsV1 | NativeCodec::ChatCompletionsV2 => Self::Chat(
                chat::ChatStream::new(state, cap)?.with_native_control(codec.has_native_control()),
            ),
            NativeCodec::MessagesV1 | NativeCodec::MessagesV2 | NativeCodec::MessagesV3 => {
                Self::Messages(
                    messages::MessagesStream::new(
                        state,
                        cap,
                        matches!(codec, NativeCodec::MessagesV2 | NativeCodec::MessagesV3),
                    )?
                    .with_native_control(codec.has_native_control()),
                )
            }
            NativeCodec::ResponsesV1 | NativeCodec::ResponsesV2 => Self::Responses(
                responses::ResponsesStream::new(state, cap)?
                    .with_native_control(codec.has_native_control()),
            ),
        })
    }
    pub(crate) fn push(
        &mut self,
        frame: &serde_json::Value,
        cap: usize,
    ) -> Result<serde_json::Value, nofy_agent_runtime::Error> {
        match self {
            Self::Chat(s) => s.push(frame, cap),
            Self::Responses(s) => s.push(frame, cap),
            Self::Messages(s) => s.push(frame, cap),
        }
    }
    pub(crate) fn into_state(self) -> serde_json::Value {
        match self {
            Self::Chat(s) => s.into_state(),
            Self::Responses(s) => s.into_state(),
            Self::Messages(s) => s.into_state(),
        }
    }
}

#[cfg(test)]
mod wire_input_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_request_media_strings_are_not_script_scalars() {
        let base64 = "A".repeat(5 * 1024 * 1024);
        let image = format!("data:image/png;base64,{base64}");
        let input = json!({"phase":"request_messages","messages":[
            {"role":"user_parts","content":[{"type":"image","url":image}]}
        ]});
        for codec in [
            NativeCodec::ChatCompletionsV1,
            NativeCodec::ResponsesV1,
            NativeCodec::MessagesV1,
            NativeCodec::MessagesV2,
        ] {
            assert!(
                codec.render(&input, usize::MAX).is_err(),
                "legacy control scalar remains bounded: {codec:?}"
            );
            let result = codec.render_wire(&input, usize::MAX).unwrap();
            assert!(serde_json::to_string(&result).unwrap().contains(&base64));
            assert!(
                codec.render_wire(&input, 4 * 1024 * 1024).is_err(),
                "explicit real transport ceiling is retained"
            );
        }
    }
}
