//! Supported source images and effective output contract shared by gateway, Worker and codec.
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

pub const IMAGE_FRAMES: &str = "application/vnd.shim.images+json";
// Native profiles below use prefixes of this list: JPEG/PNG, then WebP, then GIF.
pub const INPUTS: [&str; 10] = [
    "image/jpeg",
    "image/png",
    "image/webp",
    "image/gif",
    "image/bmp",
    "image/avif",
    "image/heic",
    "image/heif",
    "image/tiff",
    "image/vnd.microsoft.icon",
];
// Inspect chunk headers, never marker strings inside EXIF, ICC or text. A short
// probe may run out of data; in that case the codec checks the complete file.
pub fn png_flags(mut read: impl FnMut(usize) -> Option<[u8; 8]>) -> Option<(bool, bool)> {
    let mut pos = 8usize;
    let mut transparent = false;
    loop {
        let h = read(pos)?;
        match &h[4..] {
            b"IDAT" => return Some((false, transparent)),
            b"acTL" => return Some((true, transparent)),
            b"tRNS" => transparent = true,
            _ => (),
        }
        let len = u32::from_be_bytes(h[..4].try_into().unwrap()) as usize;
        pos = pos.checked_add(len)?.checked_add(12)?;
    }
}
pub fn alias(mime: &str) -> &str {
    match mime {
        "image/jpg" | "image/pjpeg" | "image/mpo" => "image/jpeg",
        "image/x-png" | "image/apng" => "image/png",
        "image/x-ms-bmp" | "image/x-bmp" => "image/bmp",
        "image/x-webp" => "image/webp",
        "image/tif" | "image/x-tiff" => "image/tiff",
        "image/ico" | "image/x-icon" | "image/icon" => "image/vnd.microsoft.icon",
        _ => mime,
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ImageOutput {
    pub native_formats: Option<Vec<String>>,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub max_output_bytes: Option<u64>,
}
impl ImageOutput {
    pub fn allows(&self, mime: &str) -> bool {
        self.native_formats
            .as_ref()
            .is_none_or(|v| v.iter().any(|s| s == mime))
    }
    pub fn validate(&self, profile: &str) -> Result<(), &'static str> {
        let formats = match profile {
            "deepseek" => &INPUTS[..4],
            "kimi-live-v1" => &INPUTS[..3],
            "glm-inline-v2" | "remote-glm-v2" | "remote-ds-v2" | "remote-kimi-v2" => &INPUTS[..2],
            _ => return Err("image_output requires a managed image profile"),
        };
        if let Some(list) = &self.native_formats {
            if !self.allows("image/jpeg") && !self.allows("image/png") {
                return Err("image_output needs a JPEG or PNG conversion target");
            }
            if list
                .iter()
                .enumerate()
                .any(|(i, s)| !formats.contains(&s.as_str()) || list[..i].contains(s))
            {
                return Err("unsupported or duplicate native image format");
            }
        }
        if self.max_width == Some(0)
            || self.max_height == Some(0)
            || self
                .max_output_bytes
                .is_some_and(|v| v == 0 || v > ceiling(profile))
        {
            return Err("invalid image_output dimensions or byte budget");
        }
        Ok(())
    }
    // A profile participates in the upload digest, disk index and lookup key. Keep
    // its existing name when the effective policy matches the deployed defaults.
    pub fn wire(&self, base: &'static str) -> Cow<'static, str> {
        let mut effective = self.clone();
        if let Some(list) = &mut effective.native_formats {
            if base.starts_with("remote-") {
                list.retain(|s| matches!(s.as_str(), "image/jpeg" | "image/png"));
            }
            list.sort_unstable();
            let n = match base {
                "deepseek" => 4,
                "kimi-live-v1" => 3,
                _ => 2,
            };
            if list.len() == n && INPUTS[..n].iter().all(|m| list.iter().any(|s| s == m)) {
                effective.native_formats = None;
            }
        }
        if effective
            .max_output_bytes
            .is_some_and(|v| v >= ceiling(base))
        {
            effective.max_output_bytes = None;
        }
        if base != "kimi-live-v1" {
            effective.max_width = effective.max_width.filter(|&v| v < 8192);
            effective.max_height = effective.max_height.filter(|&v| v < 8192);
        }
        if effective == Self::default() {
            return Cow::Borrowed(base);
        }
        Cow::Owned(format!(
            "{base}~{}",
            serde_json::to_string(&effective).unwrap()
        ))
    }
}
fn ceiling(profile: &str) -> u64 {
    if profile == "kimi-live-v1" {
        256 << 20
    } else {
        4 << 20
    }
}
pub fn base(profile: &str) -> &str {
    profile.split('~').next().unwrap()
}
pub fn parse(profile: &str) -> Result<(&str, ImageOutput, bool), &'static str> {
    let sample = profile.ends_with("~sample");
    let profile = profile.strip_suffix("~sample").unwrap_or(profile);
    let (name, options) = match profile.split_once('~') {
        None => (profile, ImageOutput::default()),
        Some((name, s)) => {
            let options: ImageOutput =
                serde_json::from_str(s).map_err(|_| "invalid_media_profile")?;
            options.validate(name)?;
            (name, options)
        }
    };
    if sample
        && !matches!(
            name,
            "kimi-live-v1" | "remote-kimi-v2" | "deepseek" | "remote-ds-v2"
        )
    {
        return Err("invalid_media_profile");
    }
    Ok((name, options, sample))
}
