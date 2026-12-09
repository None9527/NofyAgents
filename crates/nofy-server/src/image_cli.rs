//! Runtime image capture and Ed25519 attestation signing subcommands (`nofyd image`).

use base64::Engine;
use nofy_agent_host::loader::{
    images::{CaptureDefinition, RuntimeImage},
    sources::ImageAttestation,
};
use std::{
    io::{Read, Write},
    path::Path,
};
use zeroize::Zeroizing;

/// Capture an explicit local runtime dependency closure into an immutable image JSON file.
pub fn capture(definition: &Path, output: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let output = std::path::absolute(output)?;
    if output.try_exists()? {
        return Err("output already exists".into());
    }
    let metadata = std::fs::metadata(definition)?;
    if !metadata.is_file() || metadata.len() > 2 * 1024 * 1024 {
        return Err("invalid capture definition".into());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(definition)?
        .take(2 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 2 * 1024 * 1024 {
        return Err("capture definition exceeds 2 MiB".into());
    }
    let parsed: CaptureDefinition = serde_json::from_slice(&bytes)?;
    let image = RuntimeImage::capture(parsed)?;
    let parent = output.parent().ok_or("missing output parent")?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(temporary.as_file_mut(), &image)?;
    temporary.flush()?;
    temporary.as_file().sync_all()?;
    nofy_fs::durable::persist_new_file(temporary, &output)?;
    nofy_fs::durable::sync_directory(parent)?;
    Ok(image.manifest.digest()?)
}

fn read_bounded(path: &Path, max: u64) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() || meta.len() > max {
        return Err("invalid signing input file type/size".into());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(max + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err("signing input grew beyond limit".into());
    }
    Ok(bytes)
}

/// Sign exact runtime image transport bytes using a private base64-encoded 32-byte Ed25519 seed file.
pub fn sign(
    image: &Path,
    key_file: &Path,
    key_id: &str,
    output: &Path,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let output = std::path::absolute(output)?;
    if output.try_exists()? {
        return Err("signature output already exists".into());
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    let opened = nofy_fs::path::open_no_follow(&options, key_file)?;
    nofy_fs::private::verify_private_open_file(&opened, key_file)?;
    let metadata = opened.metadata()?;
    if !metadata.is_file() || metadata.len() > 1024 {
        return Err("invalid signing seed file".into());
    }
    let mut seed_wire = Zeroizing::new(Vec::new());
    opened.take(1025).read_to_end(&mut seed_wire)?;
    if seed_wire.len() > 1024 {
        return Err("signing seed grew beyond limit".into());
    }
    let text = std::str::from_utf8(&seed_wire)
        .map_err(|_| "invalid signing seed encoding")?
        .trim();
    let decoded = Zeroizing::new(
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .map_err(|_| "invalid signing seed encoding")?,
    );
    let canonical = Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(&*decoded));
    if decoded.len() != 32 || canonical.as_str() != text {
        return Err("invalid signing seed length/encoding".into());
    }
    let mut seed = Zeroizing::new([0u8; 32]);
    seed.copy_from_slice(&decoded);
    let bytes = read_bounded(image, 24 * 1024 * 1024)?;
    let (attestation, public_key) = ImageAttestation::sign(&bytes, key_id.to_owned(), &seed)?;
    let parent = output.parent().ok_or("missing output parent")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(temp.as_file_mut(), &attestation)?;
    temp.flush()?;
    temp.as_file().sync_all()?;
    nofy_fs::durable::persist_new_file(temp, &output)?;
    nofy_fs::durable::sync_directory(parent)?;
    Ok(serde_json::json!({"key_id": key_id, "public_key": public_key}))
}
