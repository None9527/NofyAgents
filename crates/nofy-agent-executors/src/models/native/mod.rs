//! Versioned native protocol data-plane implementations.
pub(crate) mod chat;
pub(crate) mod chat_request;
mod messages;
mod responses;
pub(crate) mod structured_request;
mod value;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeCodec {
    ChatCompletionsV1,
    ResponsesV1,
    MessagesV1,
    MessagesV2,
}
impl NativeCodec {
    pub(crate) fn history(
        self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, nofy_agent_runtime::Error> {
        match self {
            Self::ChatCompletionsV1 => chat_request::history(input),
            other => structured_request::history(input, other),
        }
    }
    pub(crate) fn render(
        self,
        input: &serde_json::Value,
        cap: usize,
    ) -> Result<serde_json::Value, nofy_agent_runtime::Error> {
        match self {
            Self::ChatCompletionsV1 => chat_request::render(input, cap),
            other => structured_request::render(input, cap, other),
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
            NativeCodec::ChatCompletionsV1 => Self::Chat(chat::ChatStream::new(state, cap)?),
            NativeCodec::MessagesV1 | NativeCodec::MessagesV2 => Self::Messages(
                messages::MessagesStream::new(state, cap, codec == NativeCodec::MessagesV2)?,
            ),
            NativeCodec::ResponsesV1 => {
                Self::Responses(responses::ResponsesStream::new(state, cap)?)
            }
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
