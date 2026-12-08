//! Media field traversal and Unix-socket adapter. Codec policy remains in shim_media.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
const DECODER: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    base64::engine::GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
);
use crate::{error::ApiError, protocol::Api};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
type Result<T> = std::result::Result<T, ApiError>;
const KIMI_SECONDS: u64 = 210;
const DEEPSEEK_INPUT: usize = 128 * 1024 * 1024;
const DEEPSEEK_UPLOAD_SECONDS: u64 = 60;
const DEEPSEEK_RESULT_SECONDS: u64 = 95;
fn error(code: &str, status: u16, path: &str) -> ApiError {
    ApiError {
        status,
        code: code.into(),
        message: code.replace('_', " "),
        param: Some(path.into()),
    }
}
pub fn kind(mode: &str) -> Option<&'static str> {
    match mode {
        "image_url" | "input_image" | "image" => Some("image"),
        "video_url" | "input_video" | "video" => Some("video"),
        _ => None,
    }
}
pub fn url_field(mode: &str) -> &'static str {
    match mode {
        "image" | "video" => "source",
        "image_url" | "input_image" => "image_url",
        _ => "video_url",
    }
}
pub struct Slot {
    pub pointer: String,
    pub location: String,
    pub user: bool,
}
pub fn slots(body: &Value, api: Api) -> Vec<Slot> {
    fn parts(
        content: &Value,
        api: Api,
        nested_in: Option<usize>,
        slot: &impl Fn(usize, Option<usize>) -> Slot,
        out: &mut Vec<Slot>,
    ) {
        let Some(items) = content.as_array() else {
            return;
        };
        for (i, part) in items.iter().enumerate() {
            let mode = part.get("type").and_then(Value::as_str).unwrap_or("");
            let allowed = match api {
                Api::Responses => matches!(mode, "input_image" | "input_video" | "video_url"),
                Api::Messages | Api::CountTokens => matches!(mode, "image" | "video"),
                Api::Chat => matches!(mode, "image_url" | "video_url"),
            };
            if allowed {
                out.push(slot(i, nested_in));
            } else if nested_in.is_none()
                && matches!(api, Api::Messages | Api::CountTokens)
                && mode == "tool_result"
            {
                parts(&part["content"], api, Some(i), slot, out);
            }
        }
    }
    let mut out = Vec::new();
    let root = if api == Api::Responses {
        "input"
    } else {
        "messages"
    };
    let previous = (api == Api::Responses
        && matches!(
            body["model"].as_str(),
            Some("deepseek-v4.1-flash" | "deepseek-v4.1-flash-1017" | "deepseek-4.1-flash")
        ))
    .then_some("previous_input_messages");
    for root in std::iter::once(root).chain(previous) {
        if let Some(nodes) = body[root].as_array() {
            for (i, msg) in nodes.iter().enumerate() {
                let field = if api == Api::Responses && msg["type"] == "function_call_output" {
                    "output"
                } else if api != Api::Responses || msg["type"].is_null() || msg["type"] == "message"
                {
                    "content"
                } else {
                    continue;
                };
                let user = msg["role"] == "user";
                parts(
                    &msg[field],
                    api,
                    None,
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
                    &mut out,
                );
            }
        }
    }
    out
}
fn alias(mime: &str) -> String {
    let lower = mime.to_ascii_lowercase();
    match lower.as_str() {
        "image/jpg" | "image/pjpeg" => "image/jpeg",
        "image/x-png" => "image/png",
        "image/x-ms-bmp" => "image/bmp",
        "video/quicktime" => "video/mov",
        "video/x-msvideo" => "video/avi",
        "video/flv" => "video/x-flv",
        "video/x-ms-wmv" => "video/wmv",
        "video/mkv" => "video/x-matroska",
        _ => &lower,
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
pub fn inline_key(
    kind: &str,
    profile: &str,
    scope: &str,
    mime: &str,
    encoded: &str,
    limit: usize,
) -> Result<String> {
    let failure = || error("invalid_media", 400, "");
    if encoded.len() < 4 || encoded.len() % 4 != 0 || !encoded.is_ascii() {
        return Err(failure());
    }
    let len = encoded.len() / 4 * 3
        - if encoded.ends_with("==") {
            2
        } else if encoded.ends_with('=') {
            1
        } else {
            0
        };
    if len > limit {
        return Err(error("media_too_large", 413, ""));
    }
    let tail = encoded.len() - 4;
    if encoded[..tail].contains('=') {
        return Err(failure());
    }
    let canonical_tail = STANDARD.encode(DECODER.decode(&encoded[tail..]).map_err(|_| failure())?);
    let mut digest = Sha256::new();
    let policy = if profile == "deepseek" {
        "shim-media-ds-v6"
    } else if profile == "kimi-live-v1" && kind == "video" {
        "shim-media-kimi-video-v6"
    } else {
        "shim-media-v5"
    };
    digest.update(format!(
        "{policy}:{kind}:{profile}:{scope}:{mime}\0inline-base64-v1\0"
    ));
    digest.update(&encoded.as_bytes()[..tail]);
    digest.update(canonical_tail);
    Ok(hex::encode(digest.finalize()))
}

// At most one speculative image per process, independent of the worker's global limits.
static EXTRA_IMAGE_LANE: Semaphore = Semaphore::const_new(1);
static EXPANDED_IMAGE_LANES: Semaphore = Semaphore::const_new(4);
struct Candidate {
    slot: Slot,
    mode: String,
    kind: &'static str,
    bare: bool,
    field: &'static str,
    mime: String,
    offset: usize,
    declared: String,
}
impl Candidate {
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
    fn small_jpeg(&self, body: &Value) -> bool {
        self.kind == "image" && self.mime == "image/jpeg" && {
            let encoded = &self.url(body)[self.offset..];
            encoded.len() <= 1024 * 1024 && encoded.starts_with("/9j/")
        }
    }
}
pub struct Adapter {
    client: Option<reqwest::Client>,
    video: bool,
    tokens: Arc<Semaphore>,
    video_tokens: Arc<Semaphore>,
    expanded: bool,
}
impl Adapter {
    pub fn new(enabled: bool, video: bool, socket: &str) -> Result<Self> {
        let client = if enabled {
            Some(
                reqwest::Client::builder()
                    .unix_socket(socket)
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .pool_max_idle_per_host(64)
                    .read_timeout(Duration::from_secs(900))
                    .build()
                    .map_err(|_| error("media_worker_unavailable", 503, ""))?,
            )
        } else {
            None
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
        let tokens = Arc::new(Semaphore::new(if expanded { 64 } else { 30 }));
        let video_tokens = if expanded {
            Arc::new(Semaphore::new(6))
        } else {
            tokens.clone()
        };
        Ok(Self {
            client,
            video,
            tokens,
            video_tokens,
            expanded,
        })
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
    ) -> Result<(String, String, bool)> {
        let status = res.status().as_u16();
        if status == 204 || status == 200 {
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
            if !native(&mime, kind, profile) {
                return Err(error("media_worker_invalid_result", 502, path));
            }
            if status == 204 {
                let prefix = format!("data:{mime};base64,");
                let result = if bare || url[..offset] == prefix {
                    url.to_owned()
                } else {
                    prefix + &url[offset..]
                };
                return Ok((mime, result, false));
            }
            let mut payload = Vec::new();
            while let Some(chunk) = res
                .chunk()
                .await
                .map_err(|_| error("media_worker_unavailable", 503, path))?
            {
                if payload.len() + chunk.len() > 256 * 1024 * 1024 {
                    return Err(error("media_worker_invalid_result", 502, path));
                }
                payload.extend_from_slice(&chunk);
            }
            let text = tokio::task::spawn_blocking(move || STANDARD.encode(payload))
                .await
                .map_err(|_| error("media_worker_unavailable", 503, path))?;
            let text = if bare {
                text
            } else {
                format!("data:{mime};base64,{text}")
            };
            return Ok((mime, text, true));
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
        let code = value["error"]
            .as_str()
            .filter(|s| s.len() <= 80 && s.bytes().all(|c| c.is_ascii_lowercase() || c == b'_'))
            .unwrap_or("media_worker_failed");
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
        profile: &str,
        bare: bool,
    ) -> Result<(String, String, bool)> {
        let client = self
            .client
            .as_ref()
            .ok_or_else(|| error("media_conversion_not_enabled", 400, path))?;
        if kind == "video" && !self.video {
            return Err(error("media_conversion_not_enabled", 400, path));
        }
        let kimi = profile == "kimi-live-v1";
        let deepseek = profile == "deepseek";
        let limit = if kimi && kind == "video" {
            crate::models::kimi::MAX_VIDEO_BYTES
        } else if kimi {
            256 * 1024 * 1024
        } else if deepseek {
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
                .map_err(|_| error("media_queue_full", 429, path))?
        } else {
            tokio::time::timeout(Duration::from_millis(200), tokens.clone().acquire_owned())
                .await
                .map_err(|_| error("media_queue_full", 503, path))?
                .map_err(|_| error("media_worker_unavailable", 503, path))?
        };
        let mut headers = http::HeaderMap::new();
        for (name, value) in [
            ("content-type", mime),
            ("x-media-scope", scope),
            ("x-media-profile", profile),
        ] {
            headers.insert(
                http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                http::HeaderValue::from_str(value)
                    .map_err(|_| error("invalid_media", 400, path))?,
            );
        }
        let base = format!("http://media/{kind}/v1/");
        let query = "?skip_unchanged=1&wait=1";
        let result_request = |url: String, headers: http::HeaderMap| {
            let request = client.get(url).headers(headers);
            if kimi {
                request
            } else {
                request.timeout(Duration::from_secs(if deepseek {
                    DEEPSEEK_RESULT_SECONDS
                } else if kind == "image" {
                    4
                } else {
                    21
                }))
            }
        };
        let transport = |e: reqwest::Error| {
            error(
                if e.is_timeout() {
                    "media_conversion_timeout"
                } else {
                    "media_worker_unavailable"
                },
                if e.is_timeout() { 504 } else { 503 },
                path,
            )
        };
        if url.len() - offset >= 256 * 1024 {
            let (k, p, s, m, data) = (
                kind.to_owned(),
                profile.to_owned(),
                scope.to_owned(),
                mime.to_owned(),
                url[offset..].to_owned(),
            );
            let key = tokio::task::spawn_blocking(move || inline_key(&k, &p, &s, &m, &data, limit))
                .await
                .map_err(|_| error("media_worker_unavailable", 503, path))??;
            let mut lookup = headers.clone();
            lookup.insert("x-media-type", headers["content-type"].clone());
            let res = result_request(format!("{base}lookup/{key}{query}"), lookup)
                .send()
                .await
                .map_err(transport)?;
            if res.status() != 404 {
                return self
                    .read_result(res, url, offset, path, bare, kind, profile)
                    .await;
            }
            headers.insert("x-media-key", http::HeaderValue::from_str(&key).unwrap());
        }
        let encoded = url[offset..].to_owned();
        let invalid = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let invalid_upload = invalid.clone();
        // Streaming upload keeps decoded media out of the forwarding heap.
        let chunks = async_stream::stream! {
            for (i,chunk) in encoded.as_bytes().chunks(65536).enumerate() {
                if (i+1)*65536<encoded.len()&&chunk.contains(&b'='){invalid_upload.store(true,std::sync::atomic::Ordering::Relaxed);yield Err(std::io::Error::new(std::io::ErrorKind::InvalidData,"invalid base64"));return;}
                match DECODER.decode(chunk) {Ok(bytes)=>yield Ok(bytes),Err(_)=>{invalid_upload.store(true,std::sync::atomic::Ordering::Relaxed);yield Err(std::io::Error::new(std::io::ErrorKind::InvalidData,"invalid base64"));return;}}
                tokio::task::yield_now().await;
            }
        };
        let res = client
            .post(format!("{base}jobs"))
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
        let value: Value = res.json().await.map_err(transport)?;
        if status != 202 {
            return Err(error(
                value["error"]
                    .as_str()
                    .filter(|s| {
                        s.len() <= 80 && s.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
                    })
                    .unwrap_or("media_worker_failed"),
                status,
                path,
            ));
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
        self.read_result(res, url, offset, path, bare, kind, profile)
            .await
    }
    pub async fn transform(
        &self,
        body: &mut Value,
        api: Api,
        owner: &str,
        scope: Option<&str>,
    ) -> Result<Vec<String>> {
        // A native legacy binding retains its backend's media capabilities,
        // including URL inputs. Worker-specific restrictions apply only when
        // this service owns preprocessing.
        if owner != "worker" {
            return Ok(vec![]);
        }
        let model = body["model"].as_str().unwrap_or("").to_owned();
        if !matches!(
            model.as_str(),
            "kimi-k3.1-pro"
                | "deepseek-v4.1-flash"
                | "deepseek-v4.1-flash-1017"
                | "deepseek-4.1-flash"
                | "glm-5.3-flash"
        ) {
            return Ok(vec![]);
        }
        let slots = slots(body, api);
        for slot in &slots {
            let part = body.pointer(&slot.pointer).unwrap();
            let field = url_field(part["type"].as_str().unwrap());
            let value = &part[field];
            if field == "source" {
                if value["type"] == "url" {
                    return Err(error(
                        "media_url_not_supported",
                        400,
                        &format!("{}.source.url", slot.location),
                    ));
                }
            } else {
                let url = if value.is_object() {
                    &value["url"]
                } else {
                    value
                };
                if url
                    .as_str()
                    .is_some_and(|s| !s.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("data:")))
                {
                    return Err(error(
                        "media_url_not_supported",
                        400,
                        &format!(
                            "{}.{}{}",
                            slot.location,
                            field,
                            if value.is_object() { ".url" } else { "" }
                        ),
                    ));
                }
            }
        }
        if slots.is_empty() {
            return Ok(vec![]);
        }
        let scope = scope
            .filter(|s| crate::history::is_hex(s, 64))
            .filter(|_| self.client.is_some())
            .ok_or_else(|| error("media_worker_unavailable", 503, ""))?;
        let kimi = model == "kimi-k3.1-pro";
        let glm = model == "glm-5.3-flash";
        let video_supported = glm || kimi && api == Api::Chat;
        let mut videos = 0;
        let mut candidates = Vec::new();
        for slot in slots {
            let part = body.pointer(&slot.pointer).unwrap();
            let mode = part["type"].as_str().unwrap().to_owned();
            let kind = kind(&mode).unwrap();
            let bare = matches!(mode.as_str(), "image" | "video");
            let field = url_field(&mode);
            let media = &part[field];
            let (url, mime, offset, declared) = if bare {
                if !media.is_object() {
                    return Err(error("invalid_media", 400, &slot.location));
                }
                if media["type"] != "base64" {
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
            if url.is_none_or(|u| u.len() == offset) {
                return Err(error("invalid_media", 400, &slot.location));
            }
            if kind == "video" {
                if !video_supported {
                    return Err(error("video_not_supported", 400, &slot.location));
                }
                let allowed = if glm {
                    matches!(
                        mime.as_str(),
                        "video/mp4" | "video/mov" | "video/x-matroska" | "video/webm"
                    )
                } else {
                    matches!(
                        mime.as_str(),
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
                };
                if !allowed || glm && api != Api::Chat && !slot.user {
                    return Err(error("unsupported_media_type", 400, &slot.location));
                }
                videos += 1;
                if videos > 1 {
                    return Err(error("too_many_videos", 400, &slot.location));
                }
            } else if !matches!(
                mime.as_str(),
                "image/jpeg"
                    | "image/png"
                    | "image/webp"
                    | "image/gif"
                    | "image/bmp"
                    | "image/heic"
                    | "image/heif"
            ) {
                return Err(error("unsupported_media_type", 400, &slot.location));
            }
            candidates.push(Candidate {
                slot,
                mode,
                kind,
                bare,
                field,
                mime,
                offset,
                declared,
            });
        }
        let mut rewrites = std::collections::BTreeMap::<(String, String), usize>::new();
        let mut candidates = candidates.into_iter().peekable();
        let mut prefetched = None;
        while let Some(current) = candidates.next() {
            let lane = if prefetched.is_none()
                && self.tokens.available_permits() >= 16
                && current.small_jpeg(body)
                && candidates.peek().is_some_and(|next| next.small_jpeg(body))
            {
                (if self.expanded {
                    &EXPANDED_IMAGE_LANES
                } else {
                    &EXTRA_IMAGE_LANE
                })
                .try_acquire()
                .ok()
            } else {
                None
            };
            let url = current.url(body).to_owned();
            let Candidate {
                slot,
                mode,
                kind,
                bare,
                field,
                mime,
                offset,
                declared,
            } = current;
            let profile = if kimi {
                "kimi-live-v1"
            } else if glm {
                if kind == "image" {
                    "glm-image-v1"
                } else {
                    "glm-video-v1"
                }
            } else if kind == "image" {
                "deepseek"
            } else {
                "default"
            };
            let primary = self.convert(
                kind,
                &mime,
                &url,
                offset,
                scope,
                &slot.location,
                profile,
                bare,
            );
            let result = if let Some(saved) = prefetched.take() {
                // A refused optional upload gets its original, serial turn. Other errors
                // are reported at the original slot and are never retried.
                match saved {
                    Err(ApiError {
                        ref code,
                        status: 429 | 503,
                        ..
                    }) if code == "media_queue_full" => primary.await,
                    result => result,
                }
            } else if let Some(_lane) = lane {
                let next = candidates.peek().unwrap();
                let secondary = self.convert(
                    next.kind,
                    &next.mime,
                    next.url(body),
                    next.offset,
                    scope,
                    &next.slot.location,
                    profile,
                    next.bare,
                );
                // Only the first error may short-circuit. Dropping the parent drops both futures.
                match tokio::try_join!(biased; primary, async { Ok(secondary.await) }) {
                    Ok((first, second)) => {
                        prefetched = Some(second);
                        Ok(first)
                    }
                    Err(e) => Err(e),
                }
            } else {
                primary.await
            };
            let animated = result
                .as_ref()
                .is_err_and(|e| e.code == "media_is_animated")
                && kimi
                && video_supported
                && self.video;
            let (out_mime, out, changed) = if animated {
                videos += 1;
                if videos > 1 {
                    return Err(error("too_many_videos", 400, &slot.location));
                }
                self.convert(
                    "video",
                    &mime,
                    &url,
                    offset,
                    scope,
                    &slot.location,
                    "kimi-live-v1",
                    false,
                )
                .await?
            } else {
                result?
            };
            let rewritten = out != url || declared != out_mime || changed;
            let part = body.pointer_mut(&slot.pointer).unwrap();
            if animated {
                part.as_object_mut().unwrap().remove(field);
                part["type"] = json!("video_url");
                part["video_url"] = json!({"url":out});
            } else if bare {
                part[field]["media_type"] = json!(out_mime);
                part[field]["data"] = json!(out);
            } else if part[field].is_object() {
                part[field]["url"] = json!(out);
            } else if api == Api::Chat && kimi {
                if out == url && !changed {
                    *rewrites
                        .entry((format!("{mode}:string"), "object".into()))
                        .or_default() += 1;
                }
                part[field] = json!({"url":out});
            } else {
                part[field] = json!(out);
            }
            if changed {
                part.as_object_mut().unwrap().remove("uuid");
                if let Some(media) = part.get_mut(field).and_then(Value::as_object_mut) {
                    media.remove("uuid");
                }
            }
            if rewritten {
                *rewrites.entry((declared, out_mime)).or_default() += 1;
            }
        }
        Ok(rewrites
            .into_iter()
            .map(|((a, b), n)| format!("media:{a}->{b}={n}"))
            .collect())
    }
}
