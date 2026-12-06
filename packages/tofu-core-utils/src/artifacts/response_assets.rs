//! Verify and recover immutable images from the published response asset v1 envelope.

use std::{borrow::Cow, io::Cursor};

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{CoreUtilsError, CoreUtilsResult};

#[derive(Deserialize)]
struct ResponseAssetEnvelope<'a> {
    version: u8,
    #[serde(borrow)]
    data: Cow<'a, str>,
}

pub struct PublishedImage {
    pub bytes: Vec<u8>,
    pub sha256: String,
}

pub fn decode_published_image(
    row: &Value,
    owner: i64,
    conversation: &str,
    mime: &str,
) -> CoreUtilsResult<PublishedImage> {
    let metadata = &row["meta"]["responseAsset"];
    if owner <= 0
        || conversation.is_empty()
        || row["conv_id"].as_str() != Some(conversation)
        || row["source"] != "response_asset"
        || metadata["version"] != 1
        || metadata["ownerUserId"].as_i64() != Some(owner)
        || metadata["mime"] != mime
    {
        return Err(unavailable());
    }

    let content = row["content"].as_str().ok_or_else(unavailable)?;
    let envelope: ResponseAssetEnvelope<'_> =
        serde_json::from_str(content).map_err(|_| unavailable())?;
    if envelope.version != 1 {
        return Err(unavailable());
    }
    let bytes = STANDARD
        .decode(envelope.data.as_bytes())
        .map_err(|_| unavailable())?;
    let sha256 = hex::encode(Sha256::digest(&bytes));
    if metadata["sizeBytes"].as_u64() != Some(bytes.len() as u64)
        || metadata["sha256"].as_str() != Some(sha256.as_str())
    {
        return Err(unavailable());
    }
    let dimensions = metadata["width"]
        .as_u64()
        .zip(metadata["height"].as_u64())
        .ok_or_else(unavailable)?;
    match mime {
        "image/png" => validate_png(&bytes, dimensions)?,
        "image/jpeg" => validate_jpeg(&bytes, dimensions)?,
        _ => return Err(unavailable()),
    }
    Ok(PublishedImage { bytes, sha256 })
}

fn unavailable() -> CoreUtilsError {
    CoreUtilsError::new("ArtifactNotFoundError", "Response asset unavailable")
}

fn validate_png(bytes: &[u8], dimensions: (u64, u64)) -> CoreUtilsResult<()> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    // Verify the image a row at a time without retaining a decoded frame.
    decoder.set_limits(png::Limits { bytes: usize::MAX });
    let mut png = decoder.read_info().map_err(|_| unavailable())?;
    let info = png.info();
    if (u64::from(info.width), u64::from(info.height)) != dimensions {
        return Err(unavailable());
    }
    let frame_count = info.animation_control.map_or(1, |animation| {
        // IDAT may be a separate default image preceding the declared animation frames.
        animation.num_frames + u32::from(info.frame_control.is_none())
    });
    for frame in 0..frame_count {
        if frame != 0 {
            png.next_frame_info().map_err(|_| unavailable())?;
        }
        while png.next_row().map_err(|_| unavailable())?.is_some() {}
    }
    let last_frame = png.info().frame_control.map(|frame| frame.sequence_number);
    png.finish().map_err(|_| unavailable())?;
    // A new frame control here would indicate undeclared animation frames.
    if png.info().frame_control.map(|frame| frame.sequence_number) != last_frame {
        return Err(unavailable());
    }
    Ok(())
}

fn validate_jpeg(bytes: &[u8], dimensions: (u64, u64)) -> CoreUtilsResult<()> {
    use zune_jpeg::{zune_core::options::DecoderOptions, JpegDecoder};

    let mut reader = Cursor::new(bytes);
    {
        // JPEG frame dimensions are encoded as unsigned 16-bit values.
        let options = DecoderOptions::default()
            .set_max_width(usize::from(u16::MAX))
            .set_max_height(usize::from(u16::MAX))
            .set_strict_mode(true);
        let mut decoder = JpegDecoder::new_with_options(&mut reader, options);
        decoder.decode_headers().map_err(|_| unavailable())?;
        let info = decoder.info().ok_or_else(unavailable)?;
        if (u64::from(info.width), u64::from(info.height)) != dimensions {
            return Err(unavailable());
        }
        decoder.decode().map_err(|_| unavailable())?;
    }
    // Strict decoding alone can succeed without EOI. Verify the consumed
    // codestream reached that marker while preserving any original trailing bytes.
    let consumed = usize::try_from(reader.position()).map_err(|_| unavailable())?;
    if !bytes
        .get(..consumed)
        .is_some_and(|data| data.ends_with(&[0xff, 0xd9]))
    {
        return Err(unavailable());
    }
    Ok(())
}
