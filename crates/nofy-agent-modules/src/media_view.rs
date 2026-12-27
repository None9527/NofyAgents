//! Explicit image-region adapter. Selection is Agent-owned; the Runtime
//! authenticates original bytes and publishes the derived evidence.
use nofy_agent_runtime::{
    Error, RunContext, ToolCatalog, ToolEntry,
    context::ToolInvocationState,
    context_policy::{EvidenceQueryError, select_projected_media, select_retained_media},
    media::{
        MEDIA_INTEGRITY_CHUNK, MediaRangeSink, MediaReference, MediaViewTransform,
        media_navigation_available, media_view_available, read_original_media_range_to,
        read_tool_media_parent, stage_tool_derived_media,
    },
    registry::*,
};
use nofy_tool::{
    protocol::ToolId,
    runtime::{
        ApprovalEffect, ContentBlock, ToolCallContext, ToolDispatch, ToolError, ToolStream,
        TypedExtensions, TypedToolOutput, terminal_only,
    },
    types::ToolDefinition,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::Cursor, sync::Arc};

pub struct ImageRegionFactory;
struct ImageRegionDispatch;
struct ImageInfoDispatch;

#[derive(Deserialize, Default)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Source {
    #[default]
    Latest,
    LatestPart {
        part_index: usize,
    },
    Reference {
        id: String,
    },
    Projected {
        source_digest: String,
        message_offset: usize,
        #[serde(default)]
        part_index: Option<usize>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InfoArgs {
    #[serde(default)]
    source: Source,
}

fn source_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["kind"],"properties":{
        "kind":{"enum":["latest","latest_part","reference","projected"]},
        "id":{"type":"string","description":"Exact retained media reference ID for reference"},
        "source_digest":{"type":"string","description":"Certified source digest for projected"},
        "message_offset":{"type":"integer","minimum":0},
        "part_index":{"type":"integer","minimum":0}
    }})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegionArgs {
    #[serde(default)]
    source: Source,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl ModuleFactory for ImageRegionFactory {
    fn descriptor(&self) -> ModuleDescriptor {
        ModuleDescriptor {
            factory: "tool.media_image_region".into(),
            revision: "1".into(),
            kind: ModuleKind::ToolPack,
            config_schema: json!({"type":"object","additionalProperties":false,"properties":{"geometry":{"type":"boolean"}}}),
            input_schema: None,
            output_schema: None,
            dependencies: Default::default(),
            required_capabilities: Default::default(),
        }
    }

    fn build(
        &self,
        config: &Value,
        _: &BTreeMap<String, ModuleInstance>,
    ) -> Result<ModuleInstance, Error> {
        nofy_agent_runtime::settings::validate_json_value(
            &self.descriptor().config_schema,
            config,
        )?;
        let mut tools = ToolCatalog::new();
        let definition = ToolDefinition::function(
            "media_image_region",
            Some(
                "Inspect an explicit pixel region of an authorized PNG/JPEG image. Returns a new lossless PNG crop with original provenance, not an altered original. Coordinates refer to the decoded encoded-pixel grid (no automatic EXIF rotation or resizing). Source defaults to the latest retained single media part; use latest_part for a multi-part image message, reference with its exact retained ID, or projected with context_evidence source digest and relative message/part. Use a region only when useful; the original remains recoverable.",
            ),
            json!({
                "type":"object",
                "additionalProperties":false,
                "required":["x","y","width","height"],
                "properties":{
                    "source":source_schema(),
                    "x":{"type":"integer","minimum":0},
                    "y":{"type":"integer","minimum":0},
                    "width":{"type":"integer","minimum":1},
                    "height":{"type":"integer","minimum":1}
                }
            }),
        );
        tools.insert(ToolEntry {
            definition,
            dispatch: Arc::new(ImageRegionDispatch),
        })?;
        if config.get("geometry").and_then(Value::as_bool) == Some(true) {
            tools.insert(ToolEntry {
                definition: ToolDefinition::function("media_image_info", Some(
                    "Read trusted header geometry of an authorized PNG/JPEG (not a pixel observation). Use this when an original's encoded bytes cannot fit the current model route, then select a useful region with media_image_region. Select the exact retained reference ID or a certified projected source; the original is not modified."
                ), json!({"type":"object","additionalProperties":false,"properties":{"source":source_schema()}})),
                dispatch: Arc::new(ImageInfoDispatch),
            })?;
        }
        Ok(ModuleInstance::ToolPack(tools))
    }
}

#[derive(Default)]
struct ImageBytes(Vec<u8>);
#[async_trait::async_trait]
impl MediaRangeSink for ImageBytes {
    async fn write_chunk(&mut self, chunk: &[u8]) -> Result<(), Error> {
        self.0
            .try_reserve(chunk.len())
            .map_err(|_| Error::Composition("image source allocation failed".into()))?;
        self.0.extend_from_slice(chunk);
        Ok(())
    }
}

struct CropOutput {
    png: Vec<u8>,
    original_width: u32,
    original_height: u32,
}

fn crop_image(
    bytes: Vec<u8>,
    format: image::ImageFormat,
    region: &RegionArgs,
) -> Result<CropOutput, ToolError> {
    let decoded = image::ImageReader::with_format(Cursor::new(bytes), format)
        .decode()
        .map_err(|e| ToolError::invalid_arguments(format!("image decode failed: {e}")))?;
    let original_width = decoded.width();
    let original_height = decoded.height();
    if region.width == 0
        || region.height == 0
        || region
            .x
            .checked_add(region.width)
            .is_none_or(|end| end > original_width)
        || region
            .y
            .checked_add(region.height)
            .is_none_or(|end| end > original_height)
    {
        return Err(ToolError::invalid_arguments(format!(
            "requested region outside decoded {original_width}x{original_height} image"
        )));
    }
    let crop = decoded.crop_imm(region.x, region.y, region.width, region.height);
    let mut png = Cursor::new(Vec::new());
    crop.write_to(&mut png, image::ImageFormat::Png)
        .map_err(|e| ToolError::custom("image_view", format!("PNG encoding failed: {e}")))?;
    Ok(CropOutput {
        png: png.into_inner(),
        original_width,
        original_height,
    })
}

#[async_trait::async_trait]
impl ToolDispatch for ImageRegionDispatch {
    fn should_advertise(&self, context: &TypedExtensions) -> bool {
        media_view_available(context)
    }
    fn approval_effect(&self) -> ApprovalEffect {
        ApprovalEffect::ReadOnly
    }

    // No automatic replay of an uncertain stage/publish. The normal native
    // terminal receipt handles committed output; the original stays pinned
    // if a worker disappears mid-transform.
    async fn call(
        &self,
        id: ToolId,
        args: Value,
        ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        terminal_only(image_region(id, args, ctx).await)
    }
}

fn select_source(
    ctx: &ToolCallContext,
    source: &Source,
    id: &ToolId,
) -> Result<MediaReference, ToolError> {
    let invocation = ctx
        .get::<ToolInvocationState>()
        .ok_or_else(|| ToolError::permission_denied("no active media evidence view"))?;
    let state = invocation.state();
    match source {
        Source::Latest => select_retained_media(state, None, None),
        Source::LatestPart { part_index } => select_retained_media(state, None, Some(*part_index)),
        Source::Reference { id } => select_retained_media(state, Some(id), None),
        Source::Projected {
            source_digest,
            message_offset,
            part_index,
        } => select_projected_media(state, source_digest, *message_offset, *part_index),
    }
    .map_err(|e| match e {
        EvidenceQueryError::Selection { reason, .. } => ToolError::invalid_arguments(reason),
        EvidenceQueryError::Integrity(error) => ToolError::execution(id.clone(), error.to_string()),
    })
}

fn image_format(parent: &MediaReference) -> Result<image::ImageFormat, ToolError> {
    match parent.declared_mime().to_ascii_lowercase().as_str() {
        "image/png" => Ok(image::ImageFormat::Png),
        "image/jpeg" => Ok(image::ImageFormat::Jpeg),
        _ => Err(ToolError::invalid_arguments(
            "image adapter supports PNG and JPEG",
        )),
    }
}

#[async_trait::async_trait]
impl ToolDispatch for ImageInfoDispatch {
    fn should_advertise(&self, context: &TypedExtensions) -> bool {
        media_navigation_available(context)
    }
    fn approval_effect(&self) -> ApprovalEffect {
        ApprovalEffect::ReadOnly
    }
    async fn call(
        &self,
        id: ToolId,
        args: Value,
        ctx: ToolCallContext,
    ) -> ToolStream<TypedToolOutput> {
        terminal_only(image_info(id, args, ctx).await)
    }
}

async fn image_info(
    id: ToolId,
    args: Value,
    ctx: ToolCallContext,
) -> Result<TypedToolOutput, ToolError> {
    let args: InfoArgs = serde_json::from_value(args)
        .map_err(|err| ToolError::invalid_arguments(err.to_string()))?;
    let parent = select_source(&ctx, &args.source, &id)?;
    let format = image_format(&parent)?;
    let run = ctx
        .get::<RunContext>()
        .ok_or_else(|| ToolError::permission_denied("no admitted media reader"))?;
    let mut bytes = ImageBytes::default();
    let len = parent.byte_len();
    let mut offset = 0;
    let mut end = len.min(MEDIA_INTEGRITY_CHUNK as u64);
    let dimensions = loop {
        read_original_media_range_to(&run, &parent, offset..end, &mut bytes)
            .await
            .map_err(|err| ToolError::execution(id.clone(), err.to_string()))?;
        // No pixel raster decode. Read progressively only when an unusually
        // long header has not yet yielded dimensions. Each range is read once.
        let (returned, result) = tokio::task::spawn_blocking(move || {
            let result = image::ImageReader::with_format(Cursor::new(bytes.0.as_slice()), format)
                .into_dimensions();
            (bytes, result)
        })
        .await
        .map_err(|err| ToolError::execution(id.clone(), err.to_string()))?;
        bytes = returned;
        match result {
            Ok(size) => break size,
            Err(err) if end == len => {
                return Err(ToolError::invalid_arguments(format!(
                    "image header decode failed: {err}"
                )));
            }
            Err(_) => {
                offset = end;
                end = len.min(end.saturating_mul(2));
            }
        }
    };
    let value = json!({"reference_id":parent.id(),"sha256":parent.sha256(),"declared_mime":parent.declared_mime(),
        "width":dimensions.0,"height":dimensions.1,"coordinate_space":"decoded_encoded_pixels",
        "header_bytes_inspected":end,"pixel_observation":false});
    Ok(TypedToolOutput {
        tool_id: id,
        value: value.clone(),
        model_output: vec![ContentBlock::Text {
            text: format!(
                "Verified header geometry, not a visual/pixel observation: {value}. Select coordinates only as useful; no original bytes were changed."
            ),
        }],
        direct_result_proof: None,
    })
}

async fn image_region(
    id: ToolId,
    args: Value,
    ctx: ToolCallContext,
) -> Result<TypedToolOutput, ToolError> {
    let args: RegionArgs =
        serde_json::from_value(args).map_err(|e| ToolError::invalid_arguments(e.to_string()))?;
    if args.width == 0
        || args.height == 0
        || args.x.checked_add(args.width).is_none()
        || args.y.checked_add(args.height).is_none()
    {
        return Err(ToolError::invalid_arguments(
            "invalid image region geometry",
        ));
    }
    let parent = select_source(&ctx, &args.source, &id)?;
    let format = image_format(&parent)?;
    let mut bytes = ImageBytes::default();
    let parent_read = read_tool_media_parent(&ctx, &parent, 0..parent.byte_len(), &mut bytes)
        .await
        .map_err(|err| ToolError::execution(id.clone(), err.to_string()))?;
    let selector = json!({
        "space":"decoded_encoded_pixels",
        "x":args.x,"y":args.y,"width":args.width,"height":args.height
    });
    let output_size = json!({"width":args.width,"height":args.height});
    let crop = tokio::task::spawn_blocking(move || crop_image(bytes.0, format, &args))
        .await
        .map_err(|err| ToolError::execution(id.clone(), err.to_string()))??;
    let transform = MediaViewTransform {
        adapter: "image.region".into(),
        revision: "1/image-0.25.10".into(),
        selector,
        observations: json!({
            "source_size":{"width":crop.original_width,"height":crop.original_height},
            "output_size":output_size,
            "encoding":"png","resampled":false,"orientation_applied":false
        }),
    };
    let view = stage_tool_derived_media(
        &ctx,
        1,
        &parent_read,
        transform.clone(),
        "image/png".into(),
        Box::pin(futures::stream::iter([Ok(crop.png)])),
        None,
    )
    .await
    .map_err(|err| ToolError::execution(id.clone(), err.to_string()))?;
    let descriptor = view.descriptor();
    Ok(TypedToolOutput {
        tool_id: id,
        value: json!({"reference":descriptor}),
        model_output: vec![
            ContentBlock::Text {
                text: format!(
                    "Derived image region, not the original. Parent {}, selector {}, observations {}. Inspect the returned pixels.",
                    parent.id(),
                    transform.selector,
                    transform.observations
                ),
            },
            ContentBlock::Media {
                reference: descriptor,
            },
        ],
        direct_result_proof: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_region_is_exact_without_resampling() {
        let mut original = image::RgbImage::new(4, 2);
        for (x, y, pixel) in original.enumerate_pixels_mut() {
            *pixel = image::Rgb([(x * 20) as u8, (y * 70) as u8, 190]);
        }
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(original.clone())
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let args = RegionArgs {
            source: Source::Latest,
            x: 1,
            y: 0,
            width: 2,
            height: 2,
        };
        let crop = crop_image(png.into_inner(), image::ImageFormat::Png, &args).unwrap();
        assert_eq!((crop.original_width, crop.original_height), (4, 2));
        let decoded = image::load_from_memory_with_format(&crop.png, image::ImageFormat::Png)
            .unwrap()
            .to_rgb8();
        assert_eq!(decoded.dimensions(), (2, 2));
        for (x, y, pixel) in decoded.enumerate_pixels() {
            assert_eq!(pixel, original.get_pixel(x + 1, y));
        }
    }
}
