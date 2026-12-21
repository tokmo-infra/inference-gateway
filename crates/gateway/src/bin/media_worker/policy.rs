use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;

const ANIM: &str = "remote-kimi-animation-v2";
pub fn valid_key(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|c| matches!(c,b'0'..=b'9'|b'a'..=b'f'))
}
pub fn header<'a>(h: &'a HeaderMap, name: &str, default: &'a str) -> &'a str {
    h.get(name).map_or(default, |v| v.to_str().unwrap_or(""))
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Context {
    pub kind: &'static str,
    pub profile: String,
    pub mime: String,
    pub scope: String,
}
impl Context {
    pub fn image(&self) -> bool {
        self.kind == "image"
    }
    pub fn profile(&self) -> &str {
        tokmo_gateway::image_policy::base(&self.profile)
    }
    pub fn remote(&self) -> bool {
        matches!(
            self.profile(),
            "remote-image-v1" | "remote-ds-v2" | "remote-kimi-v2" | "remote-glm-v2"
        )
    }
    fn frames(&self) -> bool {
        matches!(
            self.profile(),
            "remote-video-frames-v1" | "video-frames-v1" | "remote-kimi-video-v1"
        )
    }
    pub fn kimi(&self) -> bool {
        self.profile() == "kimi-live-v1" || self.frames()
    }
    pub fn ds(&self) -> bool {
        self.remote() || matches!(self.profile(), "deepseek" | "glm-inline-v2")
    }
    pub fn policy(&self) -> &'static str {
        match self.profile() {
            "deepseek" => "shim-media-ds-v6",
            "remote-image-v1" => "shim-media-http-image-v1",
            "kimi-live-v1" if !self.image() => "shim-media-kimi-video-v6",
            _ => "shim-media-v5",
        }
    }
    pub fn parse(s: &Service, h: &HeaderMap, lookup: bool) -> Result<Self, Error> {
        let ctx = Self {
            kind: s.limits.kind,
            profile: header(h, "x-media-profile", if lookup { "" } else { "default" }).into(),
            mime: if lookup {
                header(h, "x-media-type", "").into()
            } else {
                header(h, "content-type", "").to_ascii_lowercase()
            },
            scope: header(h, "x-media-scope", "").into(),
        };
        if ctx.profile.contains('~')
            && (!ctx.image() || tokmo_gateway::image_policy::parse(&ctx.profile).is_err())
        {
            return Err(Error(400, "invalid_media_profile"));
        }
        let p = ctx.profile();
        let m = ctx.mime.as_str();
        if ctx.remote() && !(s.remote && ctx.image())
            || matches!(p, ANIM | "remote-kimi-video-v1" | "remote-video-frames-v1")
                && !(s.remote && !ctx.image())
        {
            return Err(Error(503, "media_url_requires_isolated_worker"));
        }
        if lookup {
            if !valid_key(&ctx.scope) {
                return Err(MISS);
            }
            return Ok(ctx);
        }
        let profile_ok = matches!(p, "default" | "kimi-live-v1")
            || if ctx.image() {
                ctx.ds() || matches!(p, "kimi" | "glm-image-v1")
            } else {
                ctx.frames() || matches!(p, ANIM | "glm-video-v1")
            };
        if !profile_ok {
            return Err(Error(400, "invalid_media_profile"));
        }
        let video = matches!(
            m,
            "video/mp4"
                | "video/mpeg"
                | "video/mpg"
                | "video/mov"
                | "video/avi"
                | "video/x-flv"
                | "video/webm"
                | "video/wmv"
                | "video/3gpp"
                | "video/x-matroska"
        );
        let anim = matches!(m, "image/gif" | "image/webp");
        let supported = if ctx.image() {
            tokmo_gateway::image_policy::INPUTS.contains(&m)
        } else if p == ANIM {
            anim
        } else {
            video || !ctx.frames() && anim
        };
        if !supported {
            return Err(Error(400, "unsupported_media_type"));
        }
        if !valid_key(&ctx.scope) {
            return Err(Error(400, "invalid_media_scope"));
        }
        if header(h, "content-encoding", "identity") != "identity" {
            return Err(Error(400, "unsupported_media_encoding"));
        }
        Ok(ctx)
    }
    pub fn process_secs(&self) -> u64 {
        if self.kimi() {
            210
        } else if self.ds() {
            60
        } else if self.image() {
            6
        } else {
            30
        }
    }
    pub fn queue_secs(&self) -> Option<u64> {
        if self.kimi() {
            self.image().then_some(210)
        } else if self.ds() {
            Some(30)
        } else {
            Some(1)
        }
    }
    pub fn input(&self) -> u64 {
        MIB * if self.ds() || self.profile == ANIM {
            128
        } else if !self.image() {
            150
        } else if self.kimi() {
            256
        } else {
            40
        }
    }
    pub fn reservation(&self, n: u64) -> u64 {
        if self.kimi() {
            if self.image() { n } else { GIB }
        } else if self.ds() {
            n + 8 * MIB
        } else if self.image() {
            88 * MIB
        } else {
            448 * MIB
        }
    }
    pub fn budgets(&self, data: &Upload, budget: u64, reserved: u64) -> Result<(u64, u64), Error> {
        let h = &data.prefix;
        let decode = if self.remote() {
            // Do not run format parsers in the worker for remote inputs. The codec enforces this ceiling.
            let cap = match self.profile() {
                "remote-image-v1" => 24_000_000,
                "remote-ds-v2" => 100_000_000,
                _ => 178_956_970,
            };
            let pixels = match self.mime.as_str() {
                "image/png" if h.get(12..16) == Some(b"IHDR") && h.len() >= 24 => {
                    be(&h[16..]) * be(&h[20..])
                }
                "image/gif" if h.len() >= 10 => le(&h[6..]) * le(&h[8..]),
                _ => cap,
            };
            pixels.min(cap).min((budget - 64 * MIB) / 16) * 16 + 64 * MIB
        } else if self.frames() || self.profile == ANIM {
            budget
        } else if !self.image() {
            0
        } else if self.kimi() {
            let native = matches!(
                self.mime.as_str(),
                "image/jpeg" | "image/png" | "image/webp"
            ) && !data.mpf
                && (!self.profile.contains('~')
                    || tokmo_gateway::image_policy::parse(&self.profile).is_ok_and(
                        |(_, rule, sample)| {
                            !sample
                                && rule.allows(&self.mime)
                                && rule.max_width.is_none()
                                && rule.max_height.is_none()
                                && rule.max_output_bytes.is_none_or(|max| data.size <= max)
                        },
                    ))
                && (self.mime != "image/png"
                    || !h.starts_with(b"\x89PNG\r\n\x1a\n")
                    || tokmo_gateway::image_policy::png_flags(|i| {
                        h.get(i..i + 8)?.try_into().ok()
                    })
                    .is_some_and(|(animated, _)| !animated));
            return Ok((
                if native { data.size } else { GIB },
                if native && data.size <= 40 * MIB {
                    512 * MIB
                } else {
                    2 * GIB
                },
            ));
        } else if self.mime == "image/avif" {
            2 * GIB
        } else {
            match dimensions(&self.mime, h) {
                Some(n) if n > 100_000_000 && self.ds() => {
                    return Err(Error(413, "media_source_pixels_exceeded"));
                }
                Some(n @ 1..=100_000_000) => 64 * MIB + n * 16,
                Some(0) if self.ds() => return Err(Error(400, "invalid_media")),
                _ if self.ds() && !can_defer_probe(&self.mime, h) => {
                    return Err(Error(400, "invalid_media"));
                }
                _ if self.ds() => 2 * GIB,
                _ => 256 * MIB,
            }
        };
        Ok((reserved, decode))
    }
}

impl Upload {
    pub fn discard_probe(&mut self) {
        self.prefix = Vec::new();
    }
}
pub struct Upload {
    pub size: u64,
    pub content: String,
    pub wire: String,
    pub digest: String,
    prefix: Vec<u8>,
    mpf: bool,
}
pub async fn upload(
    s: &Service,
    ctx: &Context,
    body: Body,
    path: &Path,
    limit: u64,
    known: bool,
) -> Result<Upload, Error> {
    let mut src = tokio::fs::File::create_new(path).await?;
    let mut raw = Sha256::new();
    raw.update(format!(
        "{}:{}:{}:{}:{}\0",
        ctx.policy(),
        ctx.kind,
        ctx.profile,
        ctx.scope,
        ctx.mime
    ));
    let mut wire = raw.clone();
    wire.update(b"inline-base64-v1\0");
    let mut digest = Sha256::new();
    let mut carry = Vec::with_capacity(65538);
    let mut encoded = String::with_capacity(88000);
    let mut prefix = Vec::new();
    let mut mpf = false;
    let mut tail = Vec::new();
    let mut size = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| Error(400, "invalid_media"))?;
        for part in chunk.chunks(65536) {
            size += part.len() as u64;
            s.upload_bytes.fetch_add(part.len() as u64, Relaxed);
            if size > limit {
                return Err(LARGE);
            }
            if ctx.image() && (!ctx.kimi() || ctx.mime == "image/png") {
                let bound = if ctx.remote() {
                    24
                } else if ctx.kimi() {
                    256
                } else {
                    262144
                };
                prefix.extend_from_slice(&part[..part.len().min(bound - prefix.len())]);
            }
            if ctx.image() && ctx.kimi() && ctx.mime == "image/jpeg" && !mpf {
                tail.extend_from_slice(part);
                mpf = tail.windows(4).any(|b| b == b"MPF\0");
                tail.drain(..tail.len().saturating_sub(3));
            }
            raw.update(part);
            digest.update(part);
            carry.extend_from_slice(part);
            let full = carry.len() / 3 * 3;
            encoded.clear();
            STANDARD.encode_string(&carry[..full], &mut encoded);
            wire.update(encoded.as_bytes());
            carry.drain(..full);
            src.write_all(part).await?;
        }
    }
    src.flush().await?;
    if size == 0 || known && size != limit {
        return Err(Error(400, "invalid_media"));
    }
    wire.update(STANDARD.encode(carry));
    Ok(Upload {
        size,
        content: hex::encode(raw.finalize()),
        wire: hex::encode(wire.finalize()),
        digest: hex::encode(digest.finalize()),
        prefix,
        mpf,
    })
}

fn be(b: &[u8]) -> u64 {
    u32::from_be_bytes(b[..4].try_into().unwrap()) as u64
}
fn le(b: &[u8]) -> u64 {
    u16::from_le_bytes(b[..2].try_into().unwrap()) as u64
}
// Only inline headers are inspected. Large metadata or a container format
// can defer a valid probe to the codec; reserve the full pool in that case.
fn can_defer_probe(mime: &str, h: &[u8]) -> bool {
    match mime {
        "image/tiff" => h.starts_with(b"II*\0") || h.starts_with(b"MM\0*"),
        "image/vnd.microsoft.icon" => h.starts_with(&[0, 0, 1, 0]),
        "image/heic" | "image/heif" => h.get(4..8) == Some(b"ftyp"),
        "image/jpeg" => h.len() == 262144 && h.starts_with(b"\xff\xd8\xff"),
        "image/bmp" => h.len() >= 26 && h.starts_with(b"BM"),
        "image/webp" => h.len() >= 20 && h.starts_with(b"RIFF") && h.get(8..12) == Some(b"WEBP"),
        _ => false,
    }
}

fn dimensions(mime: &str, h: &[u8]) -> Option<u64> {
    let pair = |b: &[u8]| u16::from_be_bytes([b[0], b[1]]) as u64;
    match mime {
        "image/png"
            if h.starts_with(b"\x89PNG\r\n\x1a\n") && h.len() >= 24 && &h[12..16] == b"IHDR" =>
        {
            Some(be(&h[16..]) * be(&h[20..]))
        }
        "image/gif" if (h.starts_with(b"GIF87a") || h.starts_with(b"GIF89a")) && h.len() >= 10 => {
            Some(le(&h[6..]) * le(&h[8..]))
        }
        "image/bmp"
            if h.starts_with(b"BM") && h.len() >= 26 && h[14..18] == 12u32.to_le_bytes() =>
        {
            Some(le(&h[18..]) * le(&h[20..]))
        }
        "image/bmp" if h.starts_with(b"BM") && h.len() >= 26 && h[14] >= 40 => {
            let side =
                |i| i32::from_le_bytes(h[i..i + 4].try_into().unwrap()).unsigned_abs() as u64;
            Some(side(18) * side(22))
        }
        "image/webp" if h.starts_with(b"RIFF") && h.len() >= 30 && &h[8..12] == b"WEBP" => {
            match &h[12..16] {
                b"VP8X" => {
                    let side = |i: usize| 1 + le(&h[i..]) + ((h[i + 2] as u64) << 16);
                    Some(side(24) * side(27))
                }
                b"VP8 " => Some((le(&h[26..]) & 16383) * (le(&h[28..]) & 16383)),
                b"VP8L" => {
                    let n = u32::from_le_bytes(h[21..25].try_into().ok()?) as u64;
                    Some((1 + (n & 16383)) * (1 + ((n >> 14) & 16383)))
                }
                _ => None,
            }
        }
        "image/jpeg" if h.starts_with(&[255, 216]) => {
            let mut b = &h[2..];
            while b.first() == Some(&255) {
                b = &b[1..];
                while b.first() == Some(&255) {
                    b = &b[1..]
                }
                let marker = *b.first()?;
                b = &b[1..];
                let len = pair(b.get(..2)?) as usize;
                if len < 2 {
                    return None;
                }
                if matches!(marker,0xc0..=0xc3|0xc5..=0xc7|0xc9..=0xcb|0xcd..=0xcf) {
                    return Some(pair(b.get(3..5)?) * pair(b.get(5..7)?));
                }
                b = b.get(len..)?;
            }
            None
        }
        _ => None,
    }
}
