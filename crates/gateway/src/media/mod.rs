//! Media field traversal and Unix-socket adapter. Codec policy remains in shim_media.
mod https;
mod pipeline;

tokio::task_local! {
    pub(crate) static FETCH_REQUEST_ID: String;
}

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{borrow::Cow, sync::Arc, time::Duration};
const DECODER: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    base64::engine::GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
);
use crate::{
    config::{MediaInputs, VideoInput},
    error::ApiError,
    protocol::Api,
    transport::{
        bandwidth::Bandwidth,
        budget::{Reservation, overloaded},
    },
};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
type Result<T> = std::result::Result<T, ApiError>;
const KIMI_SECONDS: u64 = 210;
const REMOTE_IMAGE_PROFILE: &str = "remote-ds-v2";
const REMOTE_KIMI: &str = "remote-kimi-v2";
const REMOTE_GLM: &str = "remote-glm-v2";
const REMOTE_VIDEO: &str = "remote-kimi-video-v1";
const FRAMES: &str = "video-frames-v1";
const REMOTE_FRAMES: &str = "remote-video-frames-v1";
const FRAME_MIME: &str = "application/vnd.shim.frames+json";
const FRAME_LIMIT: usize = 12 * 1024 * 1024;
const REMOTE_ANIM: &str = "remote-kimi-animation-v2";
fn needs_output(profile: &str) -> bool {
    remote_still(profile) || matches!(profile, REMOTE_ANIM | REMOTE_VIDEO | FRAMES | REMOTE_FRAMES)
}

fn worker_code(value: &Value) -> &str {
    value["error"]
        .as_str()
        .filter(|s| s.len() <= 80 && s.bytes().all(|c| c.is_ascii_lowercase() || c == b'_'))
        .unwrap_or("media_worker_failed")
}

fn remote_still(profile: &str) -> bool {
    matches!(profile, REMOTE_IMAGE_PROFILE | REMOTE_KIMI | REMOTE_GLM)
}
const GLM_INLINE: &str = "glm-inline-v2";
const VIDEO_INPUT: usize = 150 << 20;
const DEEPSEEK_INPUT: usize = 128 * 1024 * 1024;
const DEEPSEEK_IMAGE_RESULT: usize = 4 * 1024 * 1024;
// Account for base64 plus the MIME prefix and the rewritten JSON fields.
const DEEPSEEK_IMAGE_WIRE: usize = 4 * DEEPSEEK_IMAGE_RESULT.div_ceil(3) + 128;
// Cover the decoded Vec's growth, the temporary encoding, chunks and job acknowledgement.
const DEEPSEEK_RESULT_SCRATCH: usize = 2 * DEEPSEEK_IMAGE_RESULT + DEEPSEEK_IMAGE_WIRE + 256 * 1024;
const OTHER_RESULT_LIMIT: usize = 256 * 1024 * 1024;
const OTHER_RESULT_WIRE: usize = 4 * OTHER_RESULT_LIMIT.div_ceil(3) + 128;
const OTHER_RESULT_SCRATCH: usize = 2 * OTHER_RESULT_LIMIT + OTHER_RESULT_WIRE + 256 * 1024;
const REMOTE_IMAGE_CAPABILITY: &str = "x-media-remote-images";
const JOB_ACK_LIMIT: usize = 64 * 1024;
const DEEPSEEK_UPLOAD_SECONDS: u64 = 60;
const DEEPSEEK_RESULT_SECONDS: u64 = 95;
fn error(code: &str, status: u16, path: &str) -> ApiError {
    ApiError {
        status,
        code: code.into(),
        message: match code {
            "invalid_media" => "The media at this field is missing, malformed, or does not match its declared format. Check the media source and format, then resend it.".into(),
            "media_source_pixels_exceeded" => "The image exceeds the pixel limit. Reduce its dimensions before resending.".into(),
            "media_too_large" => "The media exceeds the size limit. Reduce the file size before resending.".into(),
            "unsupported_media_type" => "The media format is unsupported. Convert the file to a supported format and check its declared media type.".into(),
            "media_url_fetch_failed" => "The media could not be downloaded. Check that the URL is a reachable direct link.".into(),
            "media_queue_full" => "The media processing queue is full. Retry with backoff.".into(),
            "media_queue_timeout" => "The request timed out waiting for media processing to start. Retry with backoff.".into(),
            "media_upload_timeout" => "The media upload timed out before the file was fully received.".into(),
            "media_conversion_timeout" => "Media conversion timed out. Try a smaller file or lower resolution.".into(),
            "media_worker_unavailable" => "Media processing is temporarily unavailable. Retry with backoff.".into(),
            _ => code.replace('_', " "),
        },
        param: Some(path.into()),
    }
}
pub fn kind(mode: &str) -> Option<&'static str> {
    match mode {
        "image_url" | "input_image" | "image" | "computer_screenshot" => Some("image"),
        "video_url" | "input_video" | "video" => Some("video"),
        _ => None,
    }
}
pub fn url_field(mode: &str) -> &'static str {
    match mode {
        "image" | "video" => "source",
        "image_url" | "input_image" | "computer_screenshot" => "image_url",
        _ => "video_url",
    }
}
fn is_data_url(url: &str) -> bool {
    url.get(..5)
        .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
}

// Return the reference and the location suffix for URL forms, including malformed source URLs.
fn remote_reference<'a>(part: &'a Value, field: &str) -> Option<(Option<&'a str>, &'static str)> {
    let value = &part[field];
    if field == "source" {
        (value["type"] == "url").then(|| (value["url"].as_str(), ".url"))
    } else {
        let (url, suffix) = if value.is_object() {
            (value["url"].as_str(), ".url")
        } else {
            (value.as_str(), "")
        };
        url.filter(|url| !is_data_url(url))
            .map(|url| (Some(url), suffix))
    }
}
pub struct Slot {
    pub pointer: String,
    pub location: String,
    pub user: bool,
}
pub fn slots(body: &Value, api: Api) -> Vec<Slot> {
    slots_for(body,api,crate::models::Model::lookup(body["model"].as_str().unwrap_or_default()))
}
pub(crate) fn slots_for(body:&Value,api:Api,contract:&crate::models::Model)->Vec<Slot>{
    let mut out=Vec::new();
    visit(body,api,contract,&mut |_,make| {out.push(make());false});out
}
// Stop at the first match for admission; allocate paths only for the full transform.
fn visit(body:&Value,api:Api,contract:&crate::models::Model,emit:&mut impl FnMut(&Value,&dyn Fn()->Slot)->bool)->bool {
    fn parts(
        content: &Value,
        api: Api,
        nested_in: Option<usize>,
        external_only: bool,
        slot: &impl Fn(usize, Option<usize>) -> Slot,
        emit: &mut impl FnMut(&Value,&dyn Fn()->Slot)->bool,
    ) ->bool {
        let Some(items) = content.as_array() else {
            return false;
        };
        for (i, part) in items.iter().enumerate() {
            let mode = part["type"].as_str().unwrap_or("");
            let allowed = match api {
                Api::Responses => matches!(mode, "input_image" | "input_video" | "video_url"),
                Api::Messages | Api::CountTokens => matches!(mode, "image" | "video"),
                Api::Chat => matches!(mode, "image_url" | "video_url"),
            };
            if allowed {
                if !external_only || remote_reference(part, url_field(mode)).is_some() {
                    if emit(part,&||slot(i,nested_in)){return true;}
                }
            } else if matches!(api, Api::Messages | Api::CountTokens)
                && mode == "document"
                && part["source"]["type"] == "content"
            {
                // A content document contains text/image blocks, including when it is a tool result.
                if let Some(items) = part["source"]["content"].as_array() {
                    for (n, child) in items.iter().enumerate() {
                        if child["type"] == "image" {
                            if emit(child,&||{let Slot {
                                pointer,
                                location,
                                user,
                            } = slot(i, nested_in);
                            Slot {
                                pointer: format!("{pointer}/source/content/{n}"),
                                location: format!("{location}.source.content[{n}]"),
                                user,
                            }}) {return true;}
                        }
                    }
                }
            } else if nested_in.is_none()
                && matches!(api, Api::Messages | Api::CountTokens)
                && mode == "tool_result"
            {
                if parts(&part["content"],api,Some(i),external_only,slot,emit){return true;}
            }
        }
        false
    }
    let root = if api == Api::Responses {
        "input"
    } else {
        "messages"
    };
    let previous = (api == Api::Responses).then_some("previous_input_messages");
    for root in std::iter::once(root).chain(previous) {
        // Preserve the existing inline history scope. External references must
        // still go through URL admission even on other worker bindings.
        let external_only = root == "previous_input_messages"
            && contract.family()!=crate::models::Family::DeepSeek;
        if let Some(nodes) = body[root].as_array() {
            for (i, msg) in nodes.iter().enumerate() {
                if api == Api::Responses
                    && msg["type"] == "computer_call_output"
                    && msg["output"]["type"] == "computer_screenshot"
                    && remote_reference(&msg["output"], "image_url").is_some()
                {
                    // Inline history stays with the history decoder. Route external screenshots
                    // through the same download gate as input_image before dispatch.
                    if emit(&msg["output"],&||Slot {
                        pointer: format!("/{root}/{i}/output"),
                        location: format!("{root}[{i}].output"),
                        user: false,
                    }) {return true;}
                    continue;
                }
                let field = if api == Api::Responses
                    && matches!(
                        msg["type"].as_str(),
                        Some("function_call_output" | "custom_tool_call_output")
                    ) {
                    "output"
                } else if api != Api::Responses || msg["type"].is_null() || msg["type"] == "message"
                {
                    "content"
                } else {
                    continue;
                };
                let user = msg["role"] == "user";
                if parts(
                    &msg[field],
                    api,
                    None,
                    external_only,
                    // Build paths only for media. Text history needs no path allocations.
                    &|part, nested_in| {
                        let (pointer, location) = match nested_in {
                            Some(tool) => (
                                format!("/{root}/{i}/{field}/{tool}/content/{part}"),
                                format!("{root}[{i}].{field}[{tool}].content[{part}]"),
                            ),
                            None => (
                                format!("/{root}/{i}/{field}/{part}"),
                                format!("{root}[{i}].{field}[{part}]"),
                            ),
                        };
                        Slot {
                            pointer,
                            location,
                            user,
                        }
                    },
                    emit,
                ) {return true;}
            }
        }
    }
    false
}
// Historical screenshots are already inline and go straight to Dynamo's bounded
// history decoder. Still apply every HTTP media admission and pacing check.
pub(crate) fn has_payload(contract:&crate::models::Model, body: &Value, api: Api, passive_history: bool) -> bool {
    visit(body,api,contract,&mut |_,_|true) || has_inline_screenshot(body, api, passive_history)
}

// Count inline images against the request body limit and downloads against a separate budget.
#[cfg(test)]
pub(crate) fn has_large_inline_image(body: &Value, api: Api, passive_history: bool) -> bool {
    inline_for(crate::models::Model::lookup(body["model"].as_str().unwrap_or_default()),body,api,passive_history)
}
pub(crate) fn inline_for(contract:&crate::models::Model,body:&Value,api:Api,passive_history:bool)->bool {
    visit(body,api,contract,&mut |part,_| {
        match part["type"].as_str() {
            Some("image") => {
                let source = &part["source"];
                source["type"] == "base64"
                    && source["media_type"].as_str().zip(source["data"].as_str())
                        .is_some_and(|(mime, data)| valid_inline_image(alias(mime), data))
            }
            Some("image_url" | "input_image") => {
                let input = &part["image_url"];
                input
                    .as_str()
                    .or_else(|| input["url"].as_str())
                    .is_some_and(is_inline_image)
            }
            _ => false,
        }
    }) || has_inline_screenshot(body, api, passive_history)
}

fn has_inline_screenshot(body: &Value, api: Api, passive_history: bool) -> bool {
    passive_history
        && api == Api::Responses
        && ["input", "previous_input_messages"].iter().any(|root| {
            body[*root].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    item["type"] == "computer_call_output"
                        && item["output"]["type"] == "computer_screenshot"
                        && item["output"]["image_url"]
                            .as_str()
                            .is_some_and(is_inline_image)
                })
            })
        })
}
fn alias(mime: &str) -> String {
    let lower = mime.to_ascii_lowercase();
    match lower.as_str() {
        "video/quicktime" => "video/mov",
        "video/x-msvideo" => "video/avi",
        "video/flv" => "video/x-flv",
        "video/x-ms-wmv" => "video/wmv",
        "video/mkv" => "video/x-matroska",
        _ => image_policy::alias(&lower),
    }
    .to_owned()
}
fn native(mime: &str, kind: &str, profile: &str) -> bool {
    if kind == "video" {
        mime == "video/mp4"
    } else {
        matches!(mime, "image/jpeg" | "image/png" | "image/webp")
            || profile == "deepseek" && mime == "image/gif"
    }
}
// Resolve the canonical binding once. Protocol/format choices are separate
// from scheduling and never change the model-specific worker cache namespace.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerModel {
    DeepSeek,
    Kimi,
    Glm,
}
impl WorkerModel {
    fn resolve(contract:&crate::models::Model)->Option<Self>{
        use crate::models::Adapter::*;
        match contract.adapter {Deepseek=>Some(Self::DeepSeek),Kimi=>Some(Self::Kimi),GlmVision=>Some(Self::Glm),_=>None}
    }
    fn profile(self, kind: &str, remote: bool, frames: bool, unified: bool) -> &'static str {
        match (kind, remote, self) {
            ("video", true, _) if frames => REMOTE_FRAMES,
            ("video", false, _) if frames => FRAMES,
            ("video", true, _) => REMOTE_VIDEO,
            ("video", false, Self::Glm) => "glm-video-v1",
            ("video", false, Self::DeepSeek) => "default",
            (_, true, Self::Kimi) => REMOTE_KIMI,
            (_, true, Self::Glm) => REMOTE_GLM,
            (_, true, Self::DeepSeek) => REMOTE_IMAGE_PROFILE,
            (_, false, Self::Kimi) => "kimi-live-v1",
            (_, false, Self::Glm) if unified => GLM_INLINE,
            (_, false, Self::Glm) => "glm-image-v1",
            (_, false, Self::DeepSeek) => "deepseek",
        }
    }
}

pub(crate) fn inline_profile(model: &crate::models::Model) -> Option<&'static str> {
    Some(WorkerModel::resolve(model)?.profile("image", false, false, true))
}
fn kimi_video_type(mime: &str) -> bool {
    matches!(
        mime,
        "video/mp4"
            | "video/mpeg"
            | "video/mpg"
            | "video/mov"
            | "video/avi"
            | "video/x-flv"
            | "video/webm"
            | "video/wmv"
            | "video/3gpp"
    )
}
fn frame_parts(api: Api, payload: &str, path: &str, images: bool) -> Result<Vec<Value>> {
    let invalid = || error("media_worker_invalid_result", 502, path);
    let frames: Vec<&str> = serde_json::from_str(payload).map_err(|_| invalid())?;
    if (images && frames.len() != 5) || !(1..=8).contains(&frames.len()) {
        return Err(invalid());
    }
    let mut parts = Vec::with_capacity(frames.len() + 1);
    if !images {
        let note = "Video frames, in chronological order:";
        parts.push(json!({"type": if api == Api::Responses {"input_text"} else {"text"}, "text": note}));
    }
    for frame in frames {
        let (mime,frame) = if images {
            if let Some(s)=frame.strip_prefix("data:image/png;base64,"){("image/png",s)}
            else {("image/jpeg",frame.strip_prefix("data:image/jpeg;base64,").ok_or_else(invalid)?)}
        } else {("image/jpeg",frame)};
        let bytes = STANDARD.decode(frame).map_err(|_| invalid())?;
        if !https::image_signature(mime, &bytes) || mime=="image/jpeg" && !bytes.ends_with(&[0xff, 0xd9]) {
            return Err(invalid());
        }
        let url = || format!("data:{mime};base64,{frame}");
        parts.push(match api {
            Api::Chat => json!({"type":"image_url","image_url":{"url":url()}}),
            Api::Responses => json!({"type":"input_image","image_url":url(),"detail":"auto"}),
            Api::Messages => json!({"type":"image","source":{"type":"base64","media_type":mime,"data":frame}}),
            Api::CountTokens => return Err(invalid()),
        });
    }
    Ok(parts)
}
const OPAQUE_MEDIA: &str = "application/octet-stream";
use crate::image_policy::{self, INPUTS as IMAGE_TYPES, ImageOutput, IMAGE_FRAMES};
fn image_type(mime: &str) -> bool {
    IMAGE_TYPES.contains(&mime)
}
/// CDNs sometimes switch encodings without changing the declared raster MIME.
/// Only select a decoder; the worker still validates the image and animation.
fn raster_mime(declared: String, prefix: &[u8]) -> String {
    if declared == OPAQUE_MEDIA {
        return IMAGE_TYPES.into_iter()
            .find(|mime| https::image_signature(mime, prefix))
            .map(str::to_owned)
            .unwrap_or(declared);
    }
    if matches!(
        declared.as_str(),
        "image/jpeg" | "image/png" | "image/webp" | "image/avif" | "image/heif" | "image/heic"
    ) {
        for mime in ["image/jpeg", "image/png", "image/webp"] {
            if https::image_signature(mime, prefix) {
                return if declared == mime {
                    declared
                } else {
                    mime.to_owned()
                };
            }
        }
        if prefix.get(4..8) == Some(b"ftyp") && matches!(prefix.get(8..12), Some(b"avif" | b"avis"))
        {
            return "image/avif".into();
        }
    }
    declared
}

// Only DeepSeek used to cache a poster for animations. For Kimi we select the
// sampling contract before lookup when this API cannot send a native video.
struct ImageRoute {
    base: Cow<'static, str>,
    sample: Option<String>,
}
impl ImageRoute {
    fn select(&self, mime: &str, data: &str) -> &str {
        let Some(sample) = &self.sample else { return &self.base };
        let ds = matches!(image_policy::base(&self.base), "deepseek" | REMOTE_IMAGE_PROFILE);
        // Read just the headers from base64, even when the file has a large
        // palette or metadata. Inconclusive probes use the fresh cache key.
        let mut probes = 0;
        let mut read = |pos: usize| -> Option<[u8; 8]> {
            probes += 1;
            if probes > 4096 { return None; }
            let start = (pos / 3).checked_mul(4)?;
            let encoded = data.as_bytes().get(start..)?;
            let mut buf = [0; 12];
            let n = DECODER.decode_slice(&encoded[..encoded.len().min(16)], &mut buf).ok()?;
            let i = pos % 3;
            buf[..n].get(i..i+8)?.try_into().ok()
        };
        let animated = match mime {
            "image/gif" => gif_animated(read).unwrap_or(true),
            "image/png" if ds => image_policy::png_flags(read).is_none_or(|(anim, _)| anim),
            "image/webp" => read(13).is_none_or(|b| &b[..3] == b"P8X" && b[7] & 2 != 0),
            "image/avif" if ds => read(8).is_none_or(|b| &b[..4] == b"avis"),
            _ => false,
        };
        if animated { sample } else { &self.base }
    }
}
// GIF87a and GIF89a can both contain multiple images. Skip color tables and
// compressed sub-blocks up to the trailer or the second image descriptor.
fn gif_animated(mut read: impl FnMut(usize) -> Option<[u8; 8]>) -> Option<bool> {
    let palette = |packed: u8| if packed & 128 == 0 { 0 } else { 6usize << (packed & 7) };
    let mut pos = 13 + palette(read(6)?[4]);
    let mut found = false;
    loop {
        // Align reads to finish at the byte of interest, including the trailer.
        match read(pos - 7)?[7] {
            0x3b => return Some(false),
            0x21 => pos += 2,
            0x2c if found => return Some(true),
            0x2c => {
                found = true;
                pos += 11 + palette(read(pos + 2)?[7]);
            }
            _ => return None,
        }
        loop {
            let n = read(pos - 7)?[7] as usize;
            pos += n + 1;
            if n == 0 { break; }
        }
    }
}
fn inline_raster_mime(declared: String, encoded: &str) -> String {
    // Allow for HEIF/AVIF compatible brands. Other labels use the short signature.
    let mut prefix = [0; 96];
    let limit = if declared == OPAQUE_MEDIA { 128 } else { 16 };
    let head = &encoded.as_bytes()[..encoded.len().min(limit)];
    match STANDARD.decode_slice(head, &mut prefix) {
        Ok(n) => raster_mime(declared, &prefix[..n]),
        Err(_) => declared,
    }
}
pub fn data_header(url: &str) -> Option<(String, usize, String)> {
    let comma = url.as_bytes().iter().take(256).position(|b| *b == b',')?;
    if !url.get(..5)?.eq_ignore_ascii_case("data:") {
        return None;
    }
    let parts: Vec<_> = url.get(5..comma)?.split(';').collect();
    if parts.len() < 2 || !parts.last()?.eq_ignore_ascii_case("base64") {
        return None;
    }
    static PARAM: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?i)^[a-z0-9!#$&^_.+\-]+=(?:[a-z0-9!#$&^_.+\-]+|"[^";,]*")$"#).unwrap()
    });
    if parts[1..parts.len() - 1].iter().any(|s| !PARAM.is_match(s)) {
        return None;
    }
    Some((alias(parts[0]), comma + 1, parts[0].to_ascii_lowercase()))
}
// Exact decoded size of a padded base64 payload, assuming valid base64.
fn decoded_base64_len(encoded: &str) -> Option<usize> {
    if encoded.len() < 4 || encoded.len() % 4 != 0 {
        return None;
    }
    let padding = if encoded.ends_with("==") {
        2
    } else if encoded.ends_with('=') {
        1
    } else {
        0
    };
    Some(encoded.len() / 4 * 3 - padding)
}

fn is_inline_image(url: &str) -> bool {
    let Some((mime, offset, _)) = data_header(url) else {
        return false;
    };
    valid_inline_image(mime, &url[offset..])
}

fn valid_inline_image(mime: String, data: &str) -> bool {
    (image_type(&mime) || mime == OPAQUE_MEDIA && image_type(&inline_raster_mime(mime, data)))
        && valid_base64_image_payload(data)
}

fn valid_base64_image_payload(encoded: &str) -> bool {
    let encoded = encoded.as_bytes();
    if encoded.len() < 4 || encoded.len() % 4 != 0 {
        return false;
    }
    // Validate syntax without allocating or decoding the complete image. Only
    // the final quantum can have padding or unused bits.
    let (prefix, tail) = encoded.split_at(encoded.len() - 4);
    STANDARD
        .decode_slice(tail, &mut [0; 3])
        .is_ok_and(|n| n > 0)
        && prefix
            .iter()
            .copied()
            .all(|b| matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/'))
}

pub fn inline_key(
    kind: &str,
    profile: &str,
    scope: &str,
    mime: &str,
    encoded: &str,
    limit: usize,
) -> Result<String> {
    let failure = || error("invalid_media", 400, "");
    let len = decoded_base64_len(encoded)
        .filter(|_| encoded.is_ascii())
        .ok_or_else(failure)?;
    if len > limit {
        return Err(error("media_too_large", 413, ""));
    }
    let tail = encoded.len() - 4;
    if encoded[..tail].contains('=') {
        return Err(failure());
    }
    let canonical_tail = STANDARD.encode(DECODER.decode(&encoded[tail..]).map_err(|_| failure())?);
    let mut digest = Sha256::new();
    let policy = match image_policy::base(profile) {
        "deepseek" => "shim-media-ds-v6",

        "kimi-live-v1" if kind == "video" => "shim-media-kimi-video-v6",
        _ => "shim-media-v5",
    };
    digest.update(format!(
        "{policy}:{kind}:{profile}:{scope}:{mime}\0inline-base64-v1\0"
    ));
    digest.update(&encoded.as_bytes()[..tail]);
    digest.update(canonical_tail);
    Ok(hex::encode(digest.finalize()))
}

struct Candidate {
    slot: Slot,
    mode: String,
    kind: &'static str,
    bare: bool,
    field: &'static str,
    mime: String,
    offset: usize,
    declared: String,
    download: Option<(url::Url, String)>,
}
impl Candidate {
    fn bounded_image_result(&self, deepseek: bool) -> bool {
        self.kind == "image" && (self.download.is_some() || deepseek)
    }

    fn url<'a>(&self, body: &'a Value) -> &'a str {
        let media = &body.pointer(&self.slot.pointer).unwrap()[self.field];
        (if self.bare {
            &media["data"]
        } else if media.is_object() {
            &media["url"]
        } else {
            media
        })
        .as_str()
        .unwrap()
    }
}
struct MediaPlan<'a> {
    model: WorkerModel,
    scope: &'a str,
    candidates: Vec<Candidate>,
    remaining: usize,
    largest_inline: usize,
    remote_video: bool,
    has_remote: bool,
    frames: bool,
    kimi: bool,
    deepseek: bool,
    glm_inline: bool,
    videos: usize,
}

pub struct Adapter {
    client: Option<reqwest::Client>,
    video_pool: Option<(std::path::PathBuf, reqwest::Client)>,
    video: bool,
    tokens: Arc<Semaphore>,
    video_tokens: Arc<Semaphore>,
    image_backlog: usize,
    image_window: usize,
    shared_image_window: usize,
    expanded: bool,
    https: Option<https::Fetcher>,
}
impl Adapter {
    pub fn new(enabled: bool, video: bool, socket: &str, remote_images: bool) -> Result<Self> {
        if remote_images && !enabled {
            return Err(error("media_url_requires_worker", 500, ""));
        }
        let connect = |socket: &str| {
                reqwest::Client::builder()
                    .unix_socket(socket)
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .pool_max_idle_per_host(64)
                    .read_timeout(Duration::from_secs(900))
                    .build()
                    .map_err(|_| error("media_worker_unavailable", 503, ""))
        };
        let client = enabled.then(|| connect(socket)).transpose()?;
        // Only opt-in gateways have a second socket. The root-owned selector is
        // per generation so a rehearsal cannot redirect an existing gateway.
        let video_pool = match std::env::var("SHIM_MEDIA_K31_VIDEO_SOCKET") {
            Err(std::env::VarError::NotPresent) => None,
            Ok(path) if enabled && video && path.starts_with('/') && path != socket => {
                let rules = std::env::var_os("SHIM_RULES_PATH").ok_or_else(|| error("invalid_media_config",500,""))?;
                Some((std::path::Path::new(&rules).with_file_name("video-policy.json"),connect(&path)?))
            }
            _ => return Err(error("invalid_media_config",500,"")),
        };
        let expanded = match std::env::var("SHIM_MEDIA_IMAGE_CAPACITY").as_deref() {
            Ok("64") => true,
            Err(&std::env::VarError::NotPresent) | Ok("16") => false,
            _ => {
                return Err(error(
                    "invalid_media_capacity",
                    500,
                    "SHIM_MEDIA_IMAGE_CAPACITY",
                ));
            }
        };
        // All inline and URL conversions share this pool and the same Unix
        // worker. The health capability is checked before the first download.
        let https = remote_images.then(https::Fetcher::from_env).transpose()?;
        // These permits include queued jobs. The worker still runs at most 64
        // image codecs, subject to its shared decode reservation.
        let image_backlog = match std::env::var("SHIM_MEDIA_QUEUE_MULTIPLIER").as_deref() {
            Err(&std::env::VarError::NotPresent) | Ok("1") => 0,
            Ok("3") if expanded => 96,
            Ok("6") if expanded => 192,
            _ => {
                return Err(error(
                    "invalid_media_capacity",
                    500,
                    "SHIM_MEDIA_QUEUE_MULTIPLIER",
                ));
            }
        };
        let max_window = if expanded { 64 } else { 16 };
        let window = |name: &'static str, default: usize| match std::env::var(name) {
            Err(std::env::VarError::NotPresent) => Ok(default),
            Ok(value) => value
                .parse::<usize>()
                .ok()
                .filter(|n| (1..=max_window).contains(n))
                .ok_or_else(|| error("invalid_media_capacity", 500, name)),
            Err(_) => Err(error("invalid_media_capacity", 500, name)),
        };
        let image_window = window("SHIM_MEDIA_IMAGE_WINDOW", if expanded { 8 } else { 4 })?;
        let shared_image_window = window("SHIM_MEDIA_SHARED_IMAGE_WINDOW", 4)?;
        // The 16-codec installation admits 30 jobs including its queue.
        let image_backlog = if expanded { image_backlog } else { 14 };
        let capacity = if expanded { 64 } else { 16 };
        let tokens = Arc::new(Semaphore::new(capacity + image_backlog));
        let video_tokens = if expanded {
            Arc::new(Semaphore::new(30))
        } else {
            tokens.clone()
        };
        Ok(Self {
            client,
            video_pool,
            video,
            tokens,
            video_tokens,
            image_backlog,
            image_window,
            shared_image_window,
            expanded,
            https,
        })
    }
    pub fn with_bandwidth(mut self, bandwidth: Option<Arc<Bandwidth>>) -> Self {
        if let Some(fetcher) = &mut self.https {
            fetcher.bandwidth = bandwidth;
        }
        self
    }

    async fn select_video(&self) -> Option<&reqwest::Client> {
        let (file, client) = self.video_pool.as_ref()?;
        let bytes = tokio::fs::read(file).await.ok()?;
        if serde_json::from_slice::<Value>(&bytes).ok()? != json!({"kimi_chat":"vllm-v1"}) {
            return None;
        }
        Self::require_remote_worker(client, "", true).await.ok()?;
        Some(client)
    }
    async fn require_remote_worker(client: &reqwest::Client, path: &str, video: bool) -> Result<()> {
        let unavailable = || error("media_worker_unavailable", 503, path);
        let response = client
            .get(if video {
                "http://media/video/health"
            } else {
                "http://media/image/health"
            })
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .map_err(|_| unavailable())?;
        let mut capability = response
            .headers()
            .get_all(if video {
                "x-media-remote-videos"
            } else {
                REMOTE_IMAGE_CAPABILITY
            })
            .iter();
        if response.status() != 200
            || capability.next().is_none_or(|v| v != "1")
            || capability.next().is_some()
        {
            return Err(error("media_url_requires_isolated_worker", 503, path));
        }
        Ok(())
    }

    async fn read_result(
        &self,
        mut res: reqwest::Response,
        url: &str,
        offset: usize,
        path: &str,
        bare: bool,
        kind: &str,
        profile: &str,
        scratch: Option<Arc<Reservation>>,
        mut dynamic: Option<Reservation>,
    ) -> Result<(String, String, bool, Option<Reservation>)> {
        let status = res.status().as_u16();
        if status == 204 || status == 200 {
            let invalid = || error("media_worker_invalid_result", 502, path);
            let deepseek_image = kind == "image"
                && (matches!(profile, "deepseek" | GLM_INLINE) || remote_still(profile));
            let mime = res
                .headers()
                .get(if status == 204 {
                    "x-media-type"
                } else {
                    "content-type"
                })
                .and_then(|s| s.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let frames = matches!(profile, FRAMES | REMOTE_FRAMES);
            let sampled = kind == "image" && status == 200 && mime == IMAGE_FRAMES;
            if !sampled && ((if frames {
                mime != FRAME_MIME
            } else {
                !native(&mime, kind, profile)
            }) || (remote_still(profile) || profile == GLM_INLINE)
                && !matches!(mime.as_str(), "image/png" | "image/jpeg"))
            {
                return Err(invalid());
            }
            if needs_output(profile) {
                let mut changed = res.headers().get_all("x-media-changed").iter();
                if status != 200
                    || changed.next().is_none_or(|v| v != "1")
                    || changed.next().is_some()
                {
                    return Err(invalid());
                }
            }
            if status == 204 {
                // The worker is asking us to forward the input as its result.
                if deepseek_image
                    && decoded_base64_len(&url[offset..])
                        .is_none_or(|size| size > DEEPSEEK_IMAGE_RESULT)
                {
                    return Err(invalid());
                }
                let prefix = format!("data:{mime};base64,");
                let result = if bare || url[..offset] == prefix {
                    url.to_owned()
                } else {
                    prefix + &url[offset..]
                };
                return Ok((mime, result, false, None));
            }
            let limit = if frames {
                FRAME_LIMIT
            } else if profile == REMOTE_VIDEO {
                crate::models::kimi::MAX_VIDEO_BYTES
            } else if deepseek_image {
                DEEPSEEK_IMAGE_RESULT
            } else {
                OTHER_RESULT_LIMIT
            };
            if res.content_length().is_some_and(|len| len > limit as u64) {
                return Err(invalid());
            }
            // Inline Kimi has no worst-case scratch charge. Reserve the decoded
            // buffers and both Base64 strings before reading or growing them.
            let known = res.content_length().map(|n| n as usize);
            let charge = |n: usize| 2 * n + 2 * (4 * n.div_ceil(3) + 128);
            if let (Some(r), Some(n)) = (&mut dynamic, known) {
                r.resize(charge(n))?;
            }
            let mut payload = Vec::with_capacity(if dynamic.is_some() {
                known.unwrap_or(0)
            } else {
                0
            });
            while let Some(chunk) = res
                .chunk()
                .await
                .map_err(|_| error("media_worker_unavailable", 503, path))?
            {
                if chunk.len() > limit - payload.len() {
                    return Err(invalid());
                }
                if let Some(r) = &mut dynamic {
                    let size = payload.len() + chunk.len();
                    if known.is_none_or(|n| n < size) {
                        r.resize(charge(size))?;
                    }
                }
                payload.extend_from_slice(&chunk);
            }
            if frames || sampled {
                return Ok((
                    mime,
                    String::from_utf8(payload).map_err(|_| invalid())?,
                    true,
                    dynamic,
                ));
            }
            let (text, mut dynamic) = tokio::task::spawn_blocking(move || {
                let _scratch = scratch;
                (STANDARD.encode(payload), dynamic)
            })
            .await
            .map_err(|_| error("media_worker_unavailable", 503, path))?;
            let text = if bare {
                text
            } else {
                format!("data:{mime};base64,{text}")
            };
            if let Some(r) = &mut dynamic {
                r.resize(2 * (text.len() + 128))?;
            }
            return Ok((mime, text, true, dynamic));
        }
        if status == 202 {
            return Err(error("media_conversion_timeout", 504, path));
        }
        let mut payload = Vec::new();
        while let Some(chunk) = res
            .chunk()
            .await
            .map_err(|_| error("media_worker_unavailable", 503, path))?
        {
            if payload.len() + chunk.len() > 65536 {
                return Err(error("media_worker_failed", 502, path));
            }
            payload.extend(chunk);
        }
        let value: Value = serde_json::from_slice(&payload)
            .map_err(|_| error("media_worker_failed", 502, path))?;
        let code = worker_code(&value);
        let status = match (status, code) {
            (429, "media_queue_full" | "media_queue_timeout") => 503,
            (400, "media_too_large" | "media_source_pixels_exceeded") => 413,
            _ => status,
        };
        Err(error(code, status, path))
    }
    async fn convert(
        &self,
        kind: &str,
        mime: &str,
        url: &str,
        offset: usize,
        scope: &str,
        path: &str,
        wire_profile: &str,
        bare: bool,
        scratch: Option<&Arc<Reservation>>,
        dynamic: Option<Reservation>,
    ) -> Result<(String, String, bool, Option<Reservation>)> {
        let client = self.client.as_ref().ok_or_else(|| error("media_conversion_not_enabled", 400, path))?;
        self.convert_at(client,kind,mime,url,offset,scope,path,wire_profile,bare,scratch,dynamic).await
    }
    async fn convert_at(
        &self, client: &reqwest::Client, kind: &str, mime: &str, url: &str, offset: usize,
        scope: &str, path: &str, wire_profile: &str, bare: bool, scratch: Option<&Arc<Reservation>>,
        dynamic: Option<Reservation>,
    ) -> Result<(String, String, bool, Option<Reservation>)> {
        if kind == "video" && !self.video {
            return Err(error("media_conversion_not_enabled", 400, path));
        }
        let profile = image_policy::base(wire_profile);
        let kimi = matches!(
            profile,
            "kimi-live-v1" | FRAMES | REMOTE_FRAMES | REMOTE_VIDEO
        );
        let deepseek = matches!(profile, "deepseek" | GLM_INLINE) || remote_still(profile);
        let limit = if kimi && kind == "video" {
            VIDEO_INPUT
        } else if kimi {
            256 * 1024 * 1024
        } else if deepseek || profile == REMOTE_ANIM {
            DEEPSEEK_INPUT
        } else if kind == "image" {
            40 * 1024 * 1024
        } else {
            150 * 1024 * 1024
        };
        if url.len() - offset > ((limit + 2) / 3) * 4 {
            return Err(error("media_too_large", 413, path));
        }
        let tokens = if kind == "video" {
            &self.video_tokens
        } else {
            &self.tokens
        };
        let _permit = if kimi {
            tokens
                .clone()
                .try_acquire_owned()
                .map_err(|_| error("media_queue_full", 503, path))?
        } else {
            tokio::time::timeout(Duration::from_secs(1), tokens.clone().acquire_owned())
                .await
                .map_err(|_| error("media_queue_full", 503, path))?
                .map_err(|_| error("media_worker_unavailable", 503, path))?
        };
        let mut headers = http::HeaderMap::new();
        for (name, value) in [
            ("content-type", mime),
            ("x-media-scope", scope),
            ("x-media-profile", wire_profile),
        ] {
            headers.insert(
                http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                http::HeaderValue::from_str(value)
                    .map_err(|_| error("invalid_media", 400, path))?,
            );
        }
        let base = format!("http://media/{kind}/v1/");
        let query = if needs_output(profile) {
            "?wait=1"
        } else {
            "?skip_unchanged=1&wait=1"
        };
        let result_request = |url: String, headers: http::HeaderMap| {
            let request = client.get(url).headers(headers);
            if kimi {
                request
            } else {
                request.timeout(Duration::from_secs(if deepseek {
                    DEEPSEEK_RESULT_SECONDS
                } else if kind == "image" {
                    9 // 1s queue + 6s conversion + result transfer
                } else {
                    35 // 1s queue + 30s conversion + result transfer
                }))
            }
        };
        let transport = |e: reqwest::Error| {
            if e.is_timeout() {
                error("media_conversion_timeout", 504, path)
            } else {
                error("media_worker_unavailable", 503, path)
            }
        };
        // A cache hit and a freshly finished job obey the same wire and budget rules.
        let read = |res| {
            self.read_result(
                res,
                url,
                offset,
                path,
                bare,
                kind,
                profile,
                scratch.cloned(),
                dynamic,
            )
        };
        if url.len() - offset >= 256 * 1024 {
            let (k, p, s, m, data) = (
                kind.to_owned(),
                wire_profile.to_owned(),
                scope.to_owned(),
                mime.to_owned(),
                url[offset..].to_owned(),
            );
            let key_scratch = scratch.cloned();
            let key = tokio::task::spawn_blocking(move || {
                let _scratch = key_scratch;
                inline_key(&k, &p, &s, &m, &data, limit)
            })
            .await
            .map_err(|_| error("media_worker_unavailable", 503, path))??;
            let mut lookup = headers.clone();
            lookup.insert("x-media-type", headers["content-type"].clone());
            let res = result_request(format!("{base}lookup/{key}{query}"), lookup)
                .send()
                .await
                .map_err(transport)?;
            if res.status() != 404 {
                return read(res).await;
            }
            headers.insert("x-media-key", http::HeaderValue::from_str(&key).unwrap());
        }
        let encoded = url[offset..].to_owned();
        let upload_size = decoded_base64_len(&encoded);
        let invalid = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let invalid_upload = invalid.clone();
        let upload_scratch = scratch.cloned();
        // Streaming upload keeps decoded media out of the forwarding heap.
        let chunks = async_stream::stream! {
            let _scratch = upload_scratch;
            for (i,chunk) in encoded.as_bytes().chunks(65536).enumerate() {
                if (i+1)*65536<encoded.len()&&chunk.contains(&b'='){invalid_upload.store(true,std::sync::atomic::Ordering::Relaxed);yield Err(std::io::Error::new(std::io::ErrorKind::InvalidData,"invalid base64"));return;}
                match DECODER.decode(chunk) {Ok(bytes)=>yield Ok(bytes),Err(_)=>{invalid_upload.store(true,std::sync::atomic::Ordering::Relaxed);yield Err(std::io::Error::new(std::io::ErrorKind::InvalidData,"invalid base64"));return;}}
                tokio::task::yield_now().await;
            }
        };
        let mut upload = client.post(format!("{base}jobs"));
        if let Some(size) = upload_size {
            upload = upload.header(http::header::CONTENT_LENGTH, size);
        }
        let mut res = upload
            .headers(headers.clone())
            .timeout(Duration::from_secs(if kimi {
                KIMI_SECONDS
            } else if deepseek {
                DEEPSEEK_UPLOAD_SECONDS
            } else {
                10
            }))
            .body(reqwest::Body::wrap_stream(chunks))
            .send()
            .await
            .map_err(|e| {
                if invalid.load(std::sync::atomic::Ordering::Relaxed) {
                    error("invalid_media", 400, path)
                } else {
                    transport(e)
                }
            })?;
        let status = res.status().as_u16();
        let value: Value = if deepseek {
            let invalid = || error("media_worker_invalid_result", 502, path);
            if res
                .content_length()
                .is_some_and(|len| len > JOB_ACK_LIMIT as u64)
            {
                return Err(invalid());
            }
            let mut ack = Vec::new();
            while let Some(chunk) = res.chunk().await.map_err(transport)? {
                if chunk.len() > JOB_ACK_LIMIT - ack.len() {
                    return Err(invalid());
                }
                ack.extend_from_slice(&chunk);
            }
            serde_json::from_slice(&ack)
                .map_err(|_| error("media_worker_unavailable", 503, path))?
        } else {
            res.json().await.map_err(transport)?
        };
        if status != 202 {
            return Err(error(worker_code(&value), status, path));
        }
        let id = value["id"]
            .as_str()
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 128
                    && s.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            })
            .ok_or_else(|| error("media_worker_invalid_result", 502, path))?;
        let res = result_request(format!("{base}jobs/{id}{query}"), headers)
            .send()
            .await
            .map_err(transport)?;
        if res.status() == 404 {
            return Err(error("media_worker_unavailable", 503, path));
        }
        read(res).await
    }
    pub async fn transform(
        &self,
        body: &mut Value,
        api: Api,
        owner: &str,
        scope: Option<&str>,
        reservation: &mut Reservation,
    ) -> Result<Vec<String>> {
        self.transform_with_policy(body, api, owner, None, scope, reservation)
            .await
    }

    fn plan_media<'a>(
        &self,contract:&crate::models::Model,
        body: &Value,
        api: Api,
        owner: &str,
        policy: Option<MediaInputs>,
        scope: Option<&'a str>,
    ) -> Result<Option<MediaPlan<'a>>> {
        let remote_only = owner == "remote-images-worker";
        if owner != "worker" && !remote_only {
            return Ok(None);
        }
        let model=WorkerModel::resolve(contract);
        let mut slots=slots_for(body,api,contract);
        let limits = policy.and_then(|inputs| inputs.limits);
        let mut remaining = limits.map_or(usize::MAX, |l| l.total_mib << 20);
        if let Some(inputs) = policy {
            let mut images = 0;
            let mut videos = 0;
            for slot in &slots {
                let part = body.pointer(&slot.pointer).unwrap();
                let mode = part["type"].as_str().unwrap();
                let remote = remote_reference(part, url_field(mode)).is_some();
                if kind(mode) == Some("video") {
                    videos += 1;
                    if limits.is_some_and(|l| videos > l.max_videos) {
                        return Err(error("too_many_videos", 400, &slot.location));
                    }
                    let method = if remote {
                        inputs.video_url
                    } else {
                        inputs.video_inline
                    };
                    if method == VideoInput::Off || !self.video || !slot.user {
                        return Err(error("video_not_supported", 400, &slot.location));
                    }
                    if mode == "video"
                        && !matches!(part["source"]["type"].as_str(), Some("url" | "base64"))
                    {
                        return Err(error("invalid_media", 400, &slot.location));
                    }
                } else {
                    images += 1;
                    if limits.is_some_and(|l| images > l.max_images) {
                        return Err(error("too_many_images", 413, &slot.location));
                    }
                    if (remote && !inputs.image_url) || (!remote && !inputs.image_inline) {
                        return Err(error("image_not_supported", 400, &slot.location));
                    }
                }
            }
        }
        let glm = model == Some(WorkerModel::Glm);
        let glm_inline = glm && limits.is_some();
        if remote_only && !glm_inline {
            // Keep native inline images, video and their limits on this binding.
            slots.retain(|slot| {
                let part = body.pointer(&slot.pointer).unwrap();
                let mode = part["type"].as_str().unwrap();
                (kind(mode) == Some("image") && remote_reference(part, url_field(mode)).is_some())
                    || (kind(mode) == Some("video") && policy.is_some())
            });
        }
        let kimi = model == Some(WorkerModel::Kimi);
        let deepseek = model == Some(WorkerModel::DeepSeek);
        // Remote images use exactly the same worker input capability as inline images.
        let fetcher = (model.is_some() && api != Api::CountTokens)
            .then_some(self.https.as_ref())
            .flatten();
        let mut remote = std::collections::BTreeMap::new();
        let mut remote_video = false;
        for (index, slot) in slots.iter().enumerate() {
            let part = body.pointer(&slot.pointer).unwrap();
            let mode = part["type"].as_str().unwrap();
            let field = url_field(mode);
            let Some((url, suffix)) = remote_reference(part, field) else {
                continue;
            };
            let path = format!("{}.{field}{suffix}", slot.location);
            let video = kind(mode) == Some("video");
            if fetcher.is_none() || (video && policy.is_none()) {
                return Err(error("media_url_not_supported", 400, &path));
            }
            if video && remote_video {
                return Err(error("too_many_videos", 400, &slot.location));
            }
            if limits.is_none()
                && !video
                && remote.len() - usize::from(remote_video) == https::MAX_IMAGES
            {
                return Err(error("too_many_media_urls", 413, &path));
            }
            let url = url.ok_or_else(|| error("invalid_media", 400, &path))?;
            remote_video |= video;
            remote.insert(index, (https::target(url, None, &path)?, path));
        }
        let Some(model) = model.filter(|_| !slots.is_empty()) else {
            return Ok(None);
        };
        let scope = scope
            .filter(|s| crate::history::is_hex(s, 64))
            .filter(|_| self.client.is_some())
            .ok_or_else(|| error("media_worker_unavailable", 503, ""))?;
        let video_supported = glm || kimi && api == Api::Chat;
        let method = policy.map(|p| {
            if remote_video {
                p.video_url
            } else {
                p.video_inline
            }
        });
        let frames = method == Some(VideoInput::Frames);
        let mut videos = usize::from(remote_video);
        let mut candidates = Vec::new();
        let mut largest_inline = 0;
        let has_remote = !remote.is_empty();
        for (index, slot) in slots.into_iter().enumerate() {
            let part = body.pointer(&slot.pointer).unwrap();
            let mode = part["type"].as_str().unwrap().to_owned();
            let kind = kind(&mode).unwrap();
            let bare = matches!(mode.as_str(), "image" | "video");
            let field = url_field(&mode);
            let media = &part[field];
            if let Some(download) = remote.remove(&index) {
                candidates.push(Candidate {
                    slot,
                    mode,
                    kind,
                    bare,
                    field,
                    mime: String::new(),
                    offset: 0,
                    declared: "https".into(),
                    download: Some(download),
                });
                continue;
            }
            let (url, mime, offset, declared) = if bare {
                if !media.is_object() {
                    return Err(error("invalid_media", 400, &slot.location));
                }
                if media["type"] != "base64" {
                    if limits.is_some() {
                        return Err(error("invalid_media", 400, &slot.location));
                    }
                    continue;
                }
                let declared = media["media_type"].as_str().unwrap_or("");
                (
                    media["data"].as_str(),
                    alias(declared),
                    0,
                    declared.to_owned(),
                )
            } else {
                let url = if media.is_object() {
                    media["url"].as_str()
                } else {
                    media.as_str()
                };
                let (mime, off, declared) = url
                    .and_then(data_header)
                    .ok_or_else(|| error("invalid_media", 400, &slot.location))?;
                (url, mime, off, declared)
            };
            let url = url
                .filter(|u| u.len() != offset)
                .ok_or_else(|| error("invalid_media", 400, &slot.location))?;
            if kind == "video" {
                if !video_supported && !frames {
                    return Err(error("video_not_supported", 400, &slot.location));
                }
                let allowed = if glm && !frames {
                    matches!(
                        mime.as_str(),
                        "video/mp4" | "video/mov" | "video/x-matroska" | "video/webm"
                    )
                } else {
                    kimi_video_type(&mime)
                };
                if !allowed || glm && api != Api::Chat && !slot.user {
                    return Err(error("unsupported_media_type", 400, &slot.location));
                }
                videos += 1;
                if videos > 1 {
                    return Err(error("too_many_videos", 400, &slot.location));
                }
            }
            let mime = if kind == "image" {
                let actual = inline_raster_mime(mime, &url[offset..]);
                if !image_type(&actual) {
                    return Err(error("unsupported_media_type", 400, &slot.location));
                }
                actual
            } else {
                mime
            };
            let encoded = url.len() - offset;
            if let Some(l) = limits {
                let size = decoded_base64_len(&url[offset..])
                    .ok_or_else(|| error("invalid_media", 400, &slot.location))?;
                let single = if kind == "video" {
                    l.video_mib
                } else {
                    l.image_mib
                } << 20;
                if size > remaining.min(single) {
                    return Err(error("media_too_large", 413, &slot.location));
                }
                remaining -= size;
            } else if kind == "video"
                && kimi
                && decoded_base64_len(&url[offset..])
                    .is_some_and(|n| n > crate::models::kimi::MAX_VIDEO_BYTES)
            {
                return Err(error("media_too_large", 413, &slot.location));
            }
            if deepseek && encoded > 4 * DEEPSEEK_INPUT.div_ceil(3) {
                return Err(error("media_too_large", 413, &slot.location));
            }
            largest_inline = largest_inline.max(encoded);
            candidates.push(Candidate {
                slot,
                mode,
                kind,
                bare,
                field,
                mime,
                offset,
                declared,
                download: None,
            });
        }
        Ok(Some(MediaPlan {
            model,
            scope,
            candidates,
            remaining,
            largest_inline,
            remote_video,
            has_remote,
            frames,
            kimi,
            deepseek,
            glm_inline,
            videos,
        }))
    }
    pub async fn transform_with_policy(
        &self,
        body: &mut Value,
        api: Api,
        owner: &str,
        policy: Option<MediaInputs>,
        scope: Option<&str>,
        reservation: &mut Reservation,
    ) -> Result<Vec<String>> {
        let contract=crate::models::Model::lookup(body["model"].as_str().unwrap_or_default());
        self.transform_resolved(contract,body,api,owner,None,policy,scope,reservation).await
    }
    pub(crate) async fn transform_resolved(&self,contract:&crate::models::Model,body:&mut Value,api:Api,owner:&str,output:Option<&ImageOutput>,policy:Option<MediaInputs>,scope:Option<&str>,reservation:&mut Reservation)->Result<Vec<String>>{
        // A native legacy binding retains its backend's media capabilities,
        // including URL inputs. Worker-specific restrictions apply only when
        // this service owns preprocessing.
        let Some(plan) = self.plan_media(contract,body, api, owner, policy, scope)? else {
            return Ok(vec![]);
        };
        let fetcher = self.https.as_ref();
        let limits = policy.and_then(|inputs| inputs.limits);
        let MediaPlan {
            model,
            scope,
            candidates,
            mut remaining,
            largest_inline,
            remote_video,
            has_remote,
            frames,
            kimi,
            deepseek,
            glm_inline,
            mut videos,
        } = plan;
        let image_cap = limits.map_or(https::MAX_BYTES, |l| l.image_mib << 20);
        let video_cap = limits.map_or(https::MAX_VIDEO_BYTES, |l| l.video_mib << 20);
        let bounded = deepseek || glm_inline;
        // Native K31 images use the ingress reservation. Reserving the full 256 MiB
        // conversion allowance per small JPEG would exhaust the shared budget.
        let scratch =
            if (bounded && !candidates.is_empty()) || has_remote || (frames && videos != 0) {
                let input_scratch = if has_remote && limits.is_some() {
                    let raw = remaining.min(if remote_video {
                        image_cap.max(video_cap)
                    } else {
                        image_cap
                    });
                    largest_inline.max(2 * raw + 4 * raw.div_ceil(3))
                } else if remote_video {
                    largest_inline.max(https::VIDEO_SCRATCH)
                } else if has_remote {
                    largest_inline.max(https::REQUEST_SCRATCH)
                } else {
                    largest_inline
                };
                // Reserve the worst-case output and wire copy for each actual conversion.
                // Kimi inline images may retry as video; account for the full worker result limit.
                let mut max_result_scratch = DEEPSEEK_RESULT_SCRATCH;
                let mut outputs = 0usize;
                for candidate in &candidates {
                    let wire = if candidate.kind == "video" && frames {
                        max_result_scratch = max_result_scratch.max(4 * FRAME_LIMIT);
                        FRAME_LIMIT + 4096
                    } else if candidate.bounded_image_result(bounded) {
                        DEEPSEEK_IMAGE_WIRE
                    } else {
                        max_result_scratch = OTHER_RESULT_SCRATCH;
                        OTHER_RESULT_WIRE
                    };
                    outputs = outputs.checked_add(2 * wire).ok_or_else(overloaded)?;
                }
                let scratch = input_scratch
                    .checked_add(max_result_scratch)
                    .ok_or_else(overloaded)?;
                // Unified requests charge actual retained results, not 600 worst-case
                // buffers. Scratch still covers the active codec result and encoding.
                if limits.is_some() {
                    outputs = 0;
                }
                let charge = outputs.checked_add(scratch).ok_or_else(overloaded)?;
                if deepseek && limits.is_some() && has_remote && !remote_video && candidates.len() == 1 {
                    reservation.grow_remote_image(charge).await?;
                } else {
                    reservation.grow(charge)?;
                }
                Some(Arc::new(reservation.split_off(scratch)))
            } else {
                None
            };
        // Pin one pool before any download. The worker owns all video jobs,
        // including legacy frames and animations, even if a client disconnects.
        let active_video = if kimi && candidates.iter().any(|c| c.kind == "video") {
            self.select_video().await
        } else { None };
        for kind in ["image", "video"] {
            if kind == "video" && active_video.is_some() { continue; }
            if let Some((_, path)) = candidates
                .iter()
                .filter(|c| c.kind == kind)
                .find_map(|c| c.download.as_ref())
            {
                Self::require_remote_worker(self.client.as_ref().ok_or_else(|| error("media_worker_unavailable",503,path))?,path,kind == "video").await?;
            }
        }
        let mut replacements = Vec::new();
        let mut rewrites = std::collections::BTreeMap::<(String, String), usize>::new();
        let multiple = self.image_window > 1 && candidates.windows(2).any(|pair| {
            pair.iter().all(|c| c.kind == "image" && c.download.is_none())
        });
        let output_profile = |remote| {
            let name = model.profile("image", remote, false, limits.is_some());
            let base = output.map_or(Cow::Borrowed(name), |rule| rule.wire(name));
            let native_video = api == Api::Chat && self.video && policy.is_none_or(|p| {
                (if remote { p.video_url } else { p.video_inline }) == VideoInput::Native
            });
            let sample = (deepseek || (kimi && !native_video)).then(|| format!("{base}~sample"));
            ImageRoute { base, sample }
        };
        let inline = output_profile(false);
        let remote = output_profile(true);
        let mut window = pipeline::Window::new(
            self, scope, multiple, limits.is_some(), scratch.is_some(),
        );
        let mut downloaded = None;
        let mut candidates = candidates.into_iter();
        while let Some(mut current) = candidates.next() {
            let url = if let Some((target, path)) = &current.download {
                let fetcher = fetcher.unwrap();
                let video = current.kind == "video";
                let cap = remaining.min(if video { video_cap } else { image_cap });
                let (mime, bytes) = match downloaded.take() {
                    Some((result, _lease)) => result?,
                    None => fetcher.fetch_bounded(target.clone(), path, video, cap).await?,
                };
                remaining -= bytes.len();
                let prefix = if current.bare {
                    String::new()
                } else {
                    format!("data:{mime};base64,")
                };
                current.mime = mime;
                current.offset = prefix.len();
                let mut inline =
                    String::with_capacity(current.offset + 4 * bytes.len().div_ceil(3));
                inline.push_str(&prefix);
                STANDARD.encode_string(bytes, &mut inline);
                Cow::Owned(inline)
            } else {
                Cow::Borrowed(current.url(body))
            };
            let Candidate {
                slot,
                mode,
                kind,
                bare,
                field,
                mime,
                offset,
                declared,
                download,
            } = current;
            let path = download
                .as_ref()
                .map_or(slot.location.as_str(), |(_, path)| path.as_str());
            let profile = if kind == "video" {
                model.profile(kind, download.is_some(), frames, limits.is_some())
            } else {
                let route = if download.is_some() { &remote } else { &inline };
                route.select(&mime, &url[offset..])
            };
            let result = if let Some(client) = active_video.filter(|_| kind == "video") {
                let versioned = hex::encode(Sha256::digest(format!("k31-video-vllm-v1\0{scope}")));
                let started = std::time::Instant::now();
                let result = self.convert_at(client, kind, &mime, &url, offset, &versioned, path, profile, bare,
                    scratch.as_ref(), scratch.is_none().then(|| reservation.sibling())).await;
                // An explicit terminal codec rejection can use the original converter.
                // A transport error is ambiguous: do not duplicate an in-flight job.
                if api == Api::Chat && !frames && started.elapsed() < Duration::from_secs(60)
                    && result.as_ref().is_err_and(|e| e.code == "invalid_or_oversized_video") {
                    self.convert(kind, &mime, &url, offset, scope, path, profile, bare, scratch.as_ref(),
                        scratch.is_none().then(|| reservation.sibling())).await
                } else { result }
            } else {
                let primary = self.convert(
                    kind,
                    &mime,
                    &url,
                    offset,
                    scope,
                    path,
                    profile,
                    bare,
                    scratch.as_ref(),
                    (scratch.is_none() && kimi).then(|| reservation.sibling()),
                );
                if kind == "image" && download.is_none() {
                    window.next(primary, candidates.as_slice(), body, &inline, bounded, reservation).await
                } else if kind == "image" && self.image_window > 1 && limits.is_some() && remaining > 0
                    && let Some(next) = candidates.as_slice().first()
                    && next.kind == "image"
                    && let Some((target, next_path)) = &next.download
                    && let Some(lease) = reservation.try_speculative(2 * remaining.min(image_cap))
                {
                    // One GET per request at a time. Overlap it with the current
                    // conversion only. A later URL error must not mask this image.
                    let fetch = fetcher.unwrap().fetch_bounded(
                        target.clone(), next_path, false, remaining.min(image_cap),
                    );
                    let convert = async {
                        match primary.await {
                            Err(e) if e.code != "media_is_animated" => Err(e),
                            result => Ok(result),
                        }
                    };
                    match tokio::try_join!(biased; convert, async { Ok(fetch.await) }) {
                        Ok((first, second)) => {
                            downloaded = Some((second, lease));
                            first
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    primary.await
                }
            };
            let animated = kimi && kind == "image"
                && (if download.is_some() { &remote } else { &inline }).sample.is_none()
                && result.as_ref().is_err_and(|e| e.code == "media_is_animated");
            let (out_mime, out, changed, retained) = if animated {
                videos += 1;
                if videos > limits.map_or(1, |l| l.max_videos) {
                    return Err(error("too_many_videos", 400, &slot.location));
                }
                // Only reserve a video-sized response once the codec actually detects animation.
                let animation_scratch = if download.is_some() {
                    reservation.grow(2 * OTHER_RESULT_WIRE + OTHER_RESULT_SCRATCH)?;
                    Some(Arc::new(reservation.split_off(OTHER_RESULT_SCRATCH)))
                } else {
                    None
                };
                let video_client = self.select_video().await.or(self.client.as_ref())
                    .ok_or_else(|| error("media_worker_unavailable",503,&slot.location))?;
                self.convert_at(video_client,
                    "video",
                    &mime,
                    &url,
                    offset,
                    scope,
                    &slot.location,
                    if download.is_some() {
                        REMOTE_ANIM
                    } else {
                        "kimi-live-v1"
                    },
                    false,
                    animation_scratch.as_ref().or(scratch.as_ref()),
                    (animation_scratch.is_none() && scratch.is_none())
                        .then(|| reservation.sibling()),
                )
                .await?
            } else {
                result?
            };
            if let Some(retained) = retained {
                reservation.absorb(retained);
            } else if limits.is_some() && (download.is_some() || changed || out_mime == FRAME_MIME)
            {
                reservation.grow(2 * (out.len() + 128))?;
            }
            if out_mime == FRAME_MIME || out_mime == IMAGE_FRAMES {
                let parts = frame_parts(api, &out, path, out_mime == IMAGE_FRAMES)?;
                replacements.push((slot.pointer.clone(), parts));
                *rewrites
                    .entry((declared, "ordered_frames".into()))
                    .or_default() += 1;
                continue;
            }
            let unchanged = out.as_str() == &*url && !changed;
            drop(url);
            let rewritten = !unchanged || declared != out_mime;
            let part = body.pointer_mut(&slot.pointer).unwrap();
            if animated {
                part.as_object_mut().unwrap().remove(field);
                part["type"] = json!("video_url");
                part["video_url"] = json!({"url":out});
            } else if bare && download.is_some() {
                part[field] = json!({"type":"base64", "media_type":out_mime, "data":out});
            } else if bare {
                part[field]["media_type"] = json!(out_mime);
                part[field]["data"] = json!(out);
            } else if part[field].is_object() {
                part[field]["url"] = json!(out);
            } else if api == Api::Chat && kimi {
                if unchanged {
                    *rewrites
                        .entry((format!("{mode}:string"), "object".into()))
                        .or_default() += 1;
                }
                part[field] = json!({"url":out});
            } else {
                part[field] = json!(out);
            }
            if changed || download.is_some() {
                part.as_object_mut().unwrap().remove("uuid");
                if let Some(media) = part.get_mut(field).and_then(Value::as_object_mut) {
                    media.remove("uuid");
                }
            }
            if rewritten {
                *rewrites.entry((declared, out_mime)).or_default() += 1;
            }
        }
        // Expand last so later parts keep their original JSON pointers during conversion.
        for (pointer, parts) in replacements.into_iter().rev() {
            let (parent, index) = pointer.rsplit_once('/').ok_or_else(ApiError::backend)?;
            let index: usize = index.parse().map_err(|_| ApiError::backend())?;
            let content = body
                .pointer_mut(parent)
                .and_then(Value::as_array_mut)
                .ok_or_else(ApiError::backend)?;
            content.splice(index..=index, parts);
        }
        Ok(rewrites
            .into_iter()
            .map(|((a, b), n)| format!("media:{a}->{b}={n}"))
            .collect())
    }
}
