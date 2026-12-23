//! Extra tokens beyond the single text placeholder, on DS Flash 1017/1214.
//! Match the normalized image sent to Dynamo, without decoding its pixels.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;

const MAX_IMAGE: usize = 1024;
const MAX_REQUEST: usize = 1_048_576;

fn size(bytes: &[u8]) -> Option<(u32, u32)> {
    let be = |b: &[u8]| u32::from(u16::from_be_bytes([b[0], b[1]]));
    let le = |b: &[u8]| u32::from(u16::from_le_bytes([b[0], b[1]]));
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.get(12..16)? == b"IHDR" {
        return Some((
            u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?),
            u32::from_be_bytes(bytes.get(20..24)?.try_into().ok()?),
        ));
    }
    if bytes.starts_with(b"\xff\xd8") {
        let mut b = &bytes[2..];
        while b.first() == Some(&255) {
            while b.first() == Some(&255) {
                b = &b[1..];
            }
            let (&marker, rest) = b.split_first()?;
            let len = be(rest.get(..2)?) as usize;
            if len < 2 || matches!(marker, 0xd9 | 0xda) {
                return None;
            }
            if matches!(marker,0xc0..=0xc3|0xc5..=0xc7|0xc9..=0xcb|0xcd..=0xcf) {
                if len < 8 {
                    return None;
                }
                return Some((be(rest.get(5..7)?), be(rest.get(3..5)?)));
            }
            b = rest.get(len..)?;
        }
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12)? == b"WEBP" {
        return match bytes.get(12..16)? {
            b"VP8X" => {
                let side = |b: &[u8]| 1 + le(b) + (u32::from(b[2]) << 16);
                Some((side(bytes.get(24..27)?), side(bytes.get(27..30)?)))
            }
            b"VP8 " => Some((
                le(bytes.get(26..28)?) & 16383,
                le(bytes.get(28..30)?) & 16383,
            )),
            b"VP8L" => {
                let n = u32::from_le_bytes(bytes.get(21..25)?.try_into().ok()?);
                Some((1 + (n & 16383), 1 + ((n >> 14) & 16383)))
            }
            _ => None,
        };
    }
    None
}

fn span(w: u32, h: u32) -> Option<usize> {
    if w == 0 || h == 0 {
        return None;
    }
    // 14 pixel patches, 3x spatial reduction, a delimiter on each
    // row and two image delimiters. The original placeholder already
    // contributes one token. Above the resize limit use the safe cap.
    let scale = (295936.0 / (f64::from(w) * f64::from(h))).sqrt().max(1.0);
    let cells = |v: u32| ((f64::from(v) * scale) as u64).div_ceil(42);
    Some((cells(h) * (cells(w) + 1) + 1).min((MAX_IMAGE - 1) as u64) as usize)
}

fn cost(part: &Value) -> Option<usize> {
    let image = &part["image_url"];
    let data = if let Some(url) = image.as_str().or_else(|| image["url"].as_str()) {
        let (prefix, _) = url.get(..url.len().min(128))?.split_once(',')?;
        if !prefix.starts_with("data:image/") || !prefix.ends_with(";base64") {
            return None;
        }
        url.get(prefix.len() + 1..)?
    } else {
        part["source"]["data"].as_str()?
    };
    // Bounded even for a large JPEG with EXIF data or an invalid header.
    let mut buf = [0; 3072];
    let n = STANDARD
        .decode_slice(&data.as_bytes()[..data.len().min(4096)], &mut buf)
        .ok()?;
    let (w, h) = size(&buf[..n])?;
    span(w, h)
}

pub(super) fn extra(body: &Value, api: crate::protocol::Api) -> usize {
    let slots = crate::media::slots(body, api);
    if slots.is_empty() {
        return MAX_IMAGE;
    }
    slots
        .iter()
        .fold(0usize, |n, s| {
            n.saturating_add(body.pointer(&s.pointer).and_then(cost).unwrap_or(MAX_IMAGE))
        })
        .min(MAX_REQUEST)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn size_cap_and_placeholder() {
        assert_eq!(span(256, 256), Some(183));
        assert_eq!(span(1008, 672), Some(401));
        assert_eq!(span(u32::MAX, u32::MAX), Some(1023));
        assert_eq!(span(0, 42), None);
        assert_eq!(
            size(&[255, 216, 255, 224, 0, 3, 1, 255, 192, 0, 10, 8, 2, 0, 3, 0]),
            Some((768, 512))
        );
        assert_eq!(size(&[255, 216, 255, 224, 0, 0]), None);
        assert_eq!(size(b"\x89PNG"), None);
    }
    #[test]
    fn header_only_chat_messages_and_responses() {
        use crate::protocol::Api;
        let mut raw = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x01\0\0\0\x01\0".to_vec();
        raw.resize(4097, 0);
        let data = STANDARD.encode(raw);
        let url = format!("data:image/png;base64,{data}");
        let img = json!({"type":"image_url","image_url":{"url":url}});
        let chat = json!({"model":"deepseek-v4.1-flash-1017","messages":[{"role":"user","content":[img,img]}]});
        assert_eq!(extra(&chat, Api::Chat), 366);
        let messages = json!({"messages":[{"content":[{"type":"image","source":{"type":"base64","data":data}}]}]});
        assert_eq!(extra(&messages, Api::Messages), 183);
        let responses = json!({"input":[{"content":[{"type":"input_image","image_url":url}]}]});
        assert_eq!(extra(&responses, Api::Responses), 183);
        assert_eq!(
            cost(&json!({"image_url":"https://example.invalid/a.jpg"})),
            None
        );
        assert_eq!(cost(&json!({"image_url":"data:image/png;base64,!"})), None);
    }
}
