//! Pure, deterministic native media delivery planning. This is a wire-size
//! calculation, not a context policy: the logical request remains untouched.
use crate::models::{count_encoded_size, failure};
use nofy_agent_runtime::{
    Error, InputPart, Message, ModelRequest,
    media::{self, MediaReference},
};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Withheld {
    UnsupportedModality,
    WireCapacity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Position {
    User(usize, usize),
    Tool(usize, usize),
}

impl Position {
    fn indices(self) -> (usize, usize) {
        match self {
            Self::User(m, p) | Self::Tool(m, p) => (m, p),
        }
    }

    fn put(self, request: &mut ModelRequest, representation: Representation) -> Result<(), Error> {
        let error = || failure("media_projection_position_changed");
        match self {
            Self::User(m, p) => {
                let Some(Message::UserParts { content }) = request.messages.get_mut(m) else {
                    return Err(error());
                };
                *content.get_mut(p).ok_or_else(error)? = representation.user();
            }
            Self::Tool(m, p) => {
                let Some(Message::Tool { content, .. }) = request.messages.get_mut(m) else {
                    return Err(error());
                };
                *media::tool_model_blocks_mut(content)
                    .and_then(|blocks| blocks.get_mut(p))
                    .ok_or_else(error)? = representation.tool();
            }
        }
        Ok(())
    }
}

enum Representation {
    Image { mime: String, base64: String },
    Marker(String),
}

impl Representation {
    fn user(self) -> InputPart {
        match self {
            Self::Image { mime, base64 } => InputPart::Image {
                url: format!("data:{mime};base64,{base64}"),
            },
            Self::Marker(text) => InputPart::Text { text },
        }
    }

    fn tool(self) -> Value {
        match self {
            Self::Image { mime, base64 } => {
                json!({"type":"image","mime_type":mime,"data":base64})
            }
            Self::Marker(text) => json!({"type":"text","text":text}),
        }
    }

    fn encoded_size(self, pos: Position) -> Result<u128, Error> {
        match pos {
            Position::User(..) => count_encoded_size(&self.user(), usize::MAX),
            Position::Tool(..) => count_encoded_size(&self.tool(), usize::MAX),
        }
        .map(|n| n as u128)
    }
}

fn marker(reference: &MediaReference, reason: Withheld) -> Representation {
    let reason = match reason {
        Withheld::UnsupportedModality => "unsupported modality on selected route",
        Withheld::WireCapacity => "selected route wire capacity",
    };
    let provenance = reference.view().map(|view| {
        json!({"parent":view.parent_id, "adapter":view.transform.adapter,
            "selector":view.transform.selector, "revision":view.transform.revision})
    });
    let identity = json!({"id":reference.id(),"mime":reference.declared_mime(),
        "byte_len":reference.byte_len(),"sha256":reference.sha256(),"derived":provenance});
    Representation::Marker(format!(
        "[Media retained but NOT observed by this model request: {reason}. Evidence metadata {identity}. Use the exact reference ID with an available evidence or media-view tool; do not infer pixels or contents from metadata.]"
    ))
}

fn image(reference: &MediaReference, base64: String) -> Representation {
    Representation::Image {
        mime: reference.declared_mime().to_ascii_lowercase(),
        base64,
    }
}

struct Candidate {
    pos: Position,
    reference: MediaReference,
    image_bytes: Option<u128>,
    marker_bytes: u128,
    withheld: Option<Withheld>,
}

impl Candidate {
    fn new(pos: Position, reference: MediaReference, image_input: bool) -> Result<Self, Error> {
        reference.validate()?;
        let compatible = image_input
            && reference
                .declared_mime()
                .to_ascii_lowercase()
                .starts_with("image/");
        let reason = if compatible {
            Withheld::WireCapacity
        } else {
            Withheld::UnsupportedModality
        };
        // Standard Base64 contains no JSON characters needing escapes.
        let image_bytes = if compatible {
            let shell = image(&reference, String::new()).encoded_size(pos)?;
            Some(shell + (reference.byte_len() as u128).div_ceil(3) * 4)
        } else {
            None
        };
        let marker_bytes = marker(&reference, reason).encoded_size(pos)?;
        Ok(Self {
            pos,
            reference,
            image_bytes,
            marker_bytes,
            withheld: Some(reason),
        })
    }

    fn representation(&self) -> Representation {
        match self.withheld {
            Some(reason) => marker(&self.reference, reason),
            None => image(&self.reference, String::new()),
        }
    }
}

pub(super) struct MediaProjection {
    shell: ModelRequest,
    candidates: Vec<Candidate>,
    encoded_bytes: usize,
}

impl MediaProjection {
    /// Validate every typed source before planning, including omitted parts.
    /// The callback is the original native reader's authority-only check;
    /// this function itself does not read any blob bytes.
    pub(super) fn plan(
        request: &ModelRequest,
        image_input: bool,
        max_bytes: usize,
        mut validate: impl FnMut(&MediaReference) -> Result<(), Error>,
    ) -> Result<Option<Self>, Error> {
        let mut candidates = Vec::new();
        for (m, message) in request.messages.iter().enumerate() {
            match message {
                Message::UserParts { content } => {
                    for (p, part) in content.iter().enumerate() {
                        if let InputPart::Media { reference } = part {
                            validate(reference)?;
                            candidates.push(Candidate::new(
                                Position::User(m, p),
                                reference.clone(),
                                image_input,
                            )?);
                        }
                    }
                }
                Message::Tool {
                    content, is_error, ..
                } => {
                    for (p, block) in media::tool_model_blocks(content)
                        .into_iter()
                        .flatten()
                        .enumerate()
                    {
                        if media::is_media_block(block) {
                            if *is_error {
                                return Err(Error::Composition(
                                    "unaccepted error result contains media reference".into(),
                                ));
                            }
                            let reference = media::media_block_reference(block)?;
                            validate(&reference)?;
                            candidates.push(Candidate::new(
                                Position::Tool(m, p),
                                reference,
                                image_input,
                            )?);
                        }
                    }
                }
                _ => {}
            }
        }

        // Baseline uses the smaller of each compatible empty-image envelope
        // plus exact bytes or its marker. For tiny images the full object can
        // actually be smaller than a metadata marker; never drop those.
        let mut shell = request.clone();
        let mut deferred_bytes = 0u128;
        for candidate in &mut candidates {
            if candidate
                .image_bytes
                .is_some_and(|n| n <= candidate.marker_bytes)
            {
                candidate.withheld = None;
                deferred_bytes += (candidate.reference.byte_len() as u128).div_ceil(3) * 4;
            }
            candidate.pos.put(&mut shell, candidate.representation())?;
        }
        let mut used = count_encoded_size(&shell, usize::MAX)? as u128 + deferred_bytes;
        if used > max_bytes as u128 {
            return Ok(None);
        }

        // Most recent explicitly retained media first. This is transport
        // admission ordering, not semantic ranking or history mutation.
        // Any full-fit request necessarily selects all compatible parts.
        for candidate in candidates.iter_mut().rev() {
            if let (Some(Withheld::WireCapacity), Some(image_bytes)) =
                (candidate.withheld, candidate.image_bytes)
            {
                let added = image_bytes - candidate.marker_bytes;
                if used + added <= max_bytes as u128 {
                    used += added;
                    candidate.withheld = None;
                    candidate.pos.put(&mut shell, candidate.representation())?;
                }
            }
        }
        Ok(Some(Self {
            shell,
            candidates,
            encoded_bytes: used as usize,
        }))
    }

    /// Measure the real protocol-rendered envelope with a four-character
    /// placeholder in each selected image. No source bytes are fetched.
    /// Native codec rendering preserves Base64 exactly, so its size delta is
    /// independent of image content. If wire framing (not canonical JSON)
    /// is the limiting resource, withhold earlier expensive parts and repeat.
    pub(super) fn fit_wire(
        mut self,
        max_bytes: usize,
        mut measure: impl FnMut(&ModelRequest) -> Result<usize, Error>,
    ) -> Result<Option<Self>, Error> {
        loop {
            let mut wire_shell = self.shell.clone();
            let mut deferred = 0u128;
            for part in self.candidates.iter().filter(|p| p.withheld.is_none()) {
                part.pos
                    .put(&mut wire_shell, image(&part.reference, "AA==".into()))?;
                deferred += (part.reference.byte_len() as u128).div_ceil(3) * 4 - 4;
            }
            let wire_bytes = measure(&wire_shell)? as u128 + deferred;
            if wire_bytes <= max_bytes as u128 {
                return Ok(Some(self));
            }
            let required = wire_bytes - max_bytes as u128;
            let mut saved = 0u128;
            // Prefer the latest model-requested observation. Never drop small
            // images whose metadata costs more than the actual image.
            for part in &mut self.candidates {
                if part.withheld.is_some() {
                    continue;
                }
                let Some(saving) = part
                    .image_bytes
                    .and_then(|n| n.checked_sub(part.marker_bytes))
                else {
                    continue;
                };
                if saving == 0 {
                    continue;
                }
                part.withheld = Some(Withheld::WireCapacity);
                part.pos.put(&mut self.shell, part.representation())?;
                saved += saving;
                if saved >= required {
                    break;
                }
            }
            if saved == 0 {
                return Ok(None);
            }
            self.encoded_bytes -= saved as usize;
        }
    }

    pub(super) fn full(&self) -> bool {
        self.candidates.iter().all(|part| part.withheld.is_none())
    }

    pub(super) fn shell(&self) -> &ModelRequest {
        &self.shell
    }

    pub(super) fn delivery(&self) -> Value {
        Value::Array(
            self.candidates
                .iter()
                .map(|part| {
                    let (message_index, part_index) = part.pos.indices();
                    json!({"message_index":message_index,"part_index":part_index,
                "reference_id":part.reference.id(),
                "status":if part.withheld.is_none() {"delivered"} else {"not_observed"},
                "withheld_reason":part.withheld})
                })
                .collect(),
        )
    }

    /// The same native authority authenticates actual materialized bytes.
    /// Omitted parts never invoke a byte reader.
    pub(super) async fn materialize(
        mut self,
        context: &nofy_agent_runtime::RunContext,
        max_bytes: usize,
    ) -> Result<ModelRequest, Error> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        for part in self
            .candidates
            .into_iter()
            .filter(|part| part.withheld.is_none())
        {
            let bytes =
                media::read_original_model_media(context, &part.reference, Some(max_bytes as u64))
                    .await?;
            part.pos.put(
                &mut self.shell,
                image(&part.reference, STANDARD.encode(bytes)),
            )?;
        }
        if count_encoded_size(&self.shell, max_bytes)? != self.encoded_bytes {
            return Err(failure("media_projection_size_mismatch"));
        }
        Ok(self.shell)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(mime: &str, bytes: u64) -> MediaReference {
        serde_json::from_value(json!({"id":media::MediaIncarnation::new().as_str(),
            "declared_mime":mime,"byte_len":bytes,"sha256":"a".repeat(64)}))
        .unwrap()
    }

    fn request(parts: Vec<InputPart>) -> ModelRequest {
        ModelRequest {
            messages: vec![Message::UserParts { content: parts }],
            tools: vec![],
            settings: json!({}),
        }
    }

    #[test]
    fn full_fit_has_exact_base64_and_json_cost() {
        let a = reference("image/png", 11);
        let req = request(vec![
            InputPart::Text {
                text: "escaped \" text".into(),
            },
            InputPart::Media {
                reference: a.clone(),
            },
        ]);
        let plan = MediaProjection::plan(&req, true, 4096, |_| Ok(()))
            .unwrap()
            .unwrap();
        assert!(plan.full());
        let mut expected = req.clone();
        use base64::{Engine, engine::general_purpose::STANDARD};
        Position::User(0, 1)
            .put(&mut expected, image(&a, STANDARD.encode([0; 11])))
            .unwrap();
        let exact = count_encoded_size(&expected, usize::MAX).unwrap();
        assert_eq!(plan.encoded_bytes, exact);
        assert!(
            MediaProjection::plan(&req, true, exact, |_| Ok(()))
                .unwrap()
                .unwrap()
                .full()
        );
        assert!(
            MediaProjection::plan(&req, true, exact - 1, |_| Ok(()))
                .unwrap()
                .is_none()
        );
        assert!(media::has_media_references(&req));
    }

    #[test]
    fn oversized_original_does_not_block_recent_small_result() {
        let original = reference("image/png", 1_000_000);
        let crop = reference("image/png", 256);
        let mut req = request(vec![InputPart::Media {
            reference: original.clone(),
        }]);
        req.messages.push(Message::Tool {
            call_id: "crop".into(),
            is_error: false,
            content: json!({"tool_id":"crop","value":{"private":"never expose"},
                "model_output":[{"type":"text","text":"crop"},{"type":"media","reference":crop}]}),
        });
        let mut verified = Vec::new();
        let plan = MediaProjection::plan(&req, true, 4096, |r| {
            verified.push(r.id().to_owned());
            Ok(())
        })
        .unwrap()
        .unwrap();
        assert_eq!(verified, [original.id(), crop.id()]);
        assert!(!plan.full());
        let d = plan.delivery();
        assert_eq!(d[0]["status"], "not_observed");
        assert_eq!(d[0]["withheld_reason"], "wire_capacity");
        assert_eq!(d[1]["reference_id"], crop.id());
        assert_eq!(d[1]["status"], "delivered");
        assert!(
            matches!(&plan.shell().messages[0],Message::UserParts {content} if matches!(&content[0],InputPart::Text{text} if text.contains(original.id()) && text.contains("NOT observed")))
        );
        assert!(
            matches!(&plan.shell().messages[1],Message::Tool { call_id,content,.. } if call_id=="crop" && content["model_output"][1]["type"]=="image")
        );
        assert!(media::has_media_references(&req));
    }

    #[test]
    fn exact_wire_envelope_can_withhold_part_that_fits_canonical() {
        let original = reference("image/png", 4096);
        let latest = reference("image/png", 256);
        let req = request(vec![
            InputPart::Media {
                reference: original.clone(),
            },
            InputPart::Media {
                reference: latest.clone(),
            },
        ]);
        let cap = 6150;
        let plan = MediaProjection::plan(&req, true, cap, |_| Ok(()))
            .unwrap()
            .unwrap();
        assert!(plan.full());
        let plan = plan
            .fit_wire(cap, |shell| {
                // An isolated provider envelope includes additional controls;
                // the pure mock identity codec includes placeholders verbatim.
                Ok(count_encoded_size(shell, usize::MAX)? + 512)
            })
            .unwrap()
            .unwrap();
        let delivery = plan.delivery();
        assert_eq!(delivery[0]["withheld_reason"], "wire_capacity");
        assert_eq!(delivery[1]["status"], "delivered");
        assert!(
            matches!(&plan.shell().messages[0],Message::UserParts{content}
            if matches!(&content[0],InputPart::Text{text} if text.contains(original.id())))
        );
    }

    #[test]
    fn unsupported_is_metadata_but_invalid_or_unaccepted_is_fatal() {
        let a = reference("video/mp4", u64::MAX);
        let req = request(vec![InputPart::Media {
            reference: a.clone(),
        }]);
        let plan = MediaProjection::plan(&req, false, 4096, |_| Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(
            plan.delivery()[0]["withheld_reason"],
            "unsupported_modality"
        );
        assert!(
            MediaProjection::plan(&req, false, 4096, |_| Err(Error::Checkpoint(
                "foreign".into()
            )))
            .is_err()
        );
        let mut invalid = req.clone();
        invalid.messages.push(Message::Tool {call_id:"bad".into(),is_error:true,
            content:json!({"tool_id":"bad","value":null,"model_output":[{"type":"media","reference":a}]})});
        assert!(MediaProjection::plan(&invalid, false, 4096, |_| Ok(())).is_err());
    }
}
