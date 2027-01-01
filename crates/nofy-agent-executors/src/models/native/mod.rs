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

    pub(crate) fn retired(self) -> bool {
        !self.has_native_control()
    }
    pub(crate) fn history(
        self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, nofy_agent_runtime::Error> {
        match self {
            Self::ChatCompletionsV2 => chat_request::history(input),
            Self::ResponsesV2 | Self::MessagesV3 => structured_request::history(input, self),
            _ => Err(retired_error()),
        }
    }
    pub(crate) fn render(
        self,
        input: &serde_json::Value,
        cap: usize,
    ) -> Result<serde_json::Value, nofy_agent_runtime::Error> {
        match self {
            Self::ChatCompletionsV2 => chat_request::render(input, cap, false),
            Self::ResponsesV2 | Self::MessagesV3 => {
                structured_request::render(input, cap, self, false)
            }
            _ => Err(retired_error()),
        }
    }
    pub(crate) fn render_wire(
        self,
        input: &serde_json::Value,
        cap: usize,
    ) -> Result<serde_json::Value, nofy_agent_runtime::Error> {
        match self {
            Self::ChatCompletionsV2 => chat_request::render(input, cap, true),
            Self::ResponsesV2 | Self::MessagesV3 => {
                structured_request::render(input, cap, self, true)
            }
            _ => Err(retired_error()),
        }
    }
    pub(crate) fn validates_control(self, source: &str) -> bool {
        self.has_native_control() && source.is_empty()
    }
}

/// Retain serialized legacy codec names so immutable releases can be decoded
/// and diagnosed, never executed or silently reassigned.
pub(crate) fn retired_error() -> nofy_agent_runtime::Error {
    crate::models::invalid(
        "model_protocol_retired: the official Rhai provider protocol is no longer executable; compose a new release using the current source-free native provider and explicitly migrate/fork history. Original releases and receipts are unchanged.",
    )
}

// Exact historical official script identities (ordered source with normalized
// final whitespace, artifact and inline joins). Git revisions are provenance,
// not runtime dependencies. No filename/fuzzy-content matching.
const RETIRED_OFFICIAL_SOURCE_DIGESTS: &[&str] = &[
    "247cacd1bd34a0e32d7c6128f663945d35f79a35628ec56477ce04d58e248c57", // responses f5b3c05c
    "2d99d7672e8a1cb590951e291b762396062c1a6a68676d97afe5c8a218cfcf93", // messages 6241a9a8
    "31a9a42c1c7e85647f66d9f22927fb0401e954b0078adb6a54db5c0659e8217f", // coding/responses d1d2e66e
    "33c2534518790e1d164a0b8302146678a41081fab48b019abbfcdd0dedfbdc8c", // coding/responses d1d2e66e
    "409dc3c0c4900613ad935800e007579c0633253d15df23c781ccac4fdba63ce6", // messages 1f2f1f7c
    "4b2f1da8790135c85e1b24a3eab3bb704636513b5857737c86c546f3a741700e", // coding/responses 558be01f
    "4c58fc11233abcf4441b975055450ef7c37c95b9ea9bd1ff68d0d641ce4639f8", // responses 6241a9a8
    "5250577c5751f2a9c95611f02e22eacb84747f5377f3945f4d638ac2c8ef6911", // messages 366a5b19
    "5373b4557b6fa2502adca350e65550b3ee81a62e5377603b289b5729fbbaa7a8", // responses ef5122fa
    "538ca57b20baa4d8acd2f95e0fe975c166e8542611fe28ad04d88d48a69fa633", // chat-completions 1f2f1f7c
    "5a577432786e02421300798a7c6417056bb61190ef32ccef68ef80b3cae71e42", // coding/messages d1d2e66e
    "5e18629cb89e1dde6ba87cd5a50484537a2d03d75c6ed085ed21b85d038db12d", // chat-completions 6241a9a8
    "5e776fd05eb44f0ec8543ff85b1b8866cb95b01c2216b884ab3d9ee737c4262d", // coding/messages 558be01f
    "5f7ca6da9bdcfcbcddaa263c948bab34833f3798a0a301f64b23120fa057a03d", // chat-completions ceda60a6
    "66018d5b4381d43de59fa4728769a0710055a6d7f5332d67110b5ee926bd1810", // responses 1f2f1f7c
    "6789dacb55e8318cb40066f40d6026ac101ebd594657bae9d0733d7de05b5a53", // responses ef5122fa
    "69873b084b79b1cc89e51d32cc347bdd72943c097ef058411b08c43daf94abe0", // responses 366a5b19
    "6bdbaa8664915a10860517705f99e4c8bad5bc3ac8d3eaa6ed60a2d29377bf19", // messages a3abd9db
    "6c9dc3e37362ed1df7a5068bc4b3b3ad3679f0c00efe23a3b342a2da4c041b40", // messages ef5122fa
    "6f0546aa954a0fd0ce7f05f425c5d805d271aa94f6b56623f13d2510b635bd5d", // coding/chat_completions 558be01f
    "7331a48c5e1077fe34fae5fffd9fa3bb9dc44cb7452641f05a59e4e4aff141ac", // responses ef5122fa
    "822343d19c3d6b138b7958713dc37b18522019b8bf296db321aa8748ae391d5e", // messages ef5122fa
    "85840894f4751cdf11aa80ad5f5b3e19b894ac520d21fac93bf6f6ad1aa8151d", // responses 6241a9a8
    "88a94d6cd9661b3abad3baebed5e31b9463259737f7a26dd91fea729fc89916b", // messages ef5122fa
    "8c656ea311b48773937eaf4baa63799e8223e987c5c8764240d10adbfb12fdcd", // coding/chat_completions d1d2e66e
    "901b000f4989309dd64166b4846a530bb5f23422e7ab42232ff7993e2e0f8f57", // responses ef5122fa
    "933f10b97b47bba88d73f7d0cf5c43c6e1e756dadde17c3c19e7b90f694bc378", // chat-completions 1f2f1f7c
    "93776b123802ecf0bcf56cf4f2d3eb45d2d770bc2764dc277ffad3cf0bb2a526", // messages ef5122fa
    "96376521527dc6955eda5d4c61497ed15ee175646e8577a1ee790aa4b8899b2c", // messages f5b3c05c
    "99f9a8f2116b8c14205797d89025e4674423e32ac19e10a1828fa2a07b51184d", // chat-completions 366a5b19
    "9f3dfef05f25cc485c845659f518669464cb1497c29e7b05d18ce5b9841e428f", // chat-completions f5b3c05c
    "a7d96b8cc7bdbe722676a6b0c08e30ca45e3e3c2d6579c3b08fcf5bffdf78826", // messages 1f2f1f7c
    "bd9fe8d8ba649b9c1a266e9bd6e77700746ab43db404c3d8f7b15f1b1803e0a2", // responses 1f2f1f7c
    "bf69465424a4231c801e4d03e680e72d019b351fd350f537ebb5135c87d71918", // coding/chat_completions 558be01f
    "c00e274970a8eb6109a607fc00cd5953ad9bc2c95d6f4eb5d46a8735862fc2a3", // responses f5b3c05c
    "c01ae9a204d352a61bb09a43a60f80ad592b2ca7ccfecac61e35f91dcf7a2230", // coding/chat_completions d1d2e66e
    "c16baa4f78188d0c8bb2d86374094a8b75f6178390a0de6e31cc8c438ab12dd7", // messages a3abd9db
    "c72e71d13a00e4fbcf2ea53f6566735622bcfb04f3a08bcd4defe39cdcf5ec17", // coding/responses 558be01f
    "d9f43775d7acd153a86b52e2669875c96ffffe4d1a8216490eb9a87f330dd848", // chat-completions 366a5b19
    "db5a5ebd3df4c30178ecfa99a98e8105d8398d4c3d8942fced00e475a1264a6a", // messages 6241a9a8
    "e017754d99a500864505a9347c8610924385a18338686d78df93b7b2d76968f5", // messages 366a5b19
    "e5d7c90b0994f50557e182fdb073ef8a7522dc616a6d6ce8037a70afb19227b3", // coding/messages d1d2e66e
    "e946dbe541956038314b2d392fecb492e530df935134f9b77931b108418c1794", // chat-completions ceda60a6
    "f4eb0f66eb6734dc3e8a8e439687afdfe2bd7b4b21a3a355f3a64bd7c59f6b19", // chat-completions f5b3c05c
    "f6ee6c566b70804ee8933ea405a030e88649588e224ad20cf8eaf866afcd4aab", // coding/messages 558be01f
    "f750cf449625932180ff54c7ba5d1db20c3fb9a9766e63b3bd42ce46173e18de", // messages f5b3c05c
    "f94431b92d7b4c7d2007d417cae9152530a4856ce3b100ef99c629fa4652d898", // chat-completions 6241a9a8
    "fda4b243657f6c139038327dfe1c1f68498678d06aa42d81f7b3025f5e8ccd03", // responses 366a5b19
];
pub(crate) fn retired_official_source(source: &str) -> bool {
    use sha2::{Digest, Sha256};
    if source.len() > 65536 || source.trim().is_empty() {
        return false;
    }
    // Historical Git checkouts were LF-normalized. Recognize an exact Windows
    // CRLF transport copy as retired too, without changing the stored source
    // or its release identity and without touching arbitrary script semantics.
    let normalized = if source.contains("\r\n") {
        std::borrow::Cow::Owned(source.replace("\r\n", "\n"))
    } else {
        std::borrow::Cow::Borrowed(source)
    };
    let digest = format!("{:x}", Sha256::digest(normalized.trim_end().as_bytes()));
    RETIRED_OFFICIAL_SOURCE_DIGESTS
        .binary_search(&digest.as_str())
        .is_ok()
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
            NativeCodec::ChatCompletionsV2 => Self::Chat(chat::ChatStream::new(state, cap)?),
            NativeCodec::MessagesV3 => Self::Messages(messages::MessagesStream::new(state, cap)?),
            NativeCodec::ResponsesV2 => {
                Self::Responses(responses::ResponsesStream::new(state, cap)?)
            }
            _ => return Err(retired_error()),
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
            NativeCodec::ChatCompletionsV2,
            NativeCodec::ResponsesV2,
            NativeCodec::MessagesV3,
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
