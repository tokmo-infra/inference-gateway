use super::*;
fn span(w: u64, h: u64) -> u64 {
    let scale = (295936. / (w * h) as f64).sqrt().max(1.);
    let cols = (w as f64 * scale) as u64;
    let rows = (h as f64 * scale) as u64;
    rows.div_ceil(42) * (cols.div_ceil(42) + 1) + 2
}
fn ds_size(w: u64, h: u64) -> (u64, u64) {
    let fits = |x: u64, y: u64| span(x, y) <= 1024 && x.max(y) <= 8192;
    if fits(w, h) {
        return (w, h);
    }
    let ratio = h as f64 / w as f64;
    let cols = (1022. / ratio + 0.25).sqrt() - 0.5;
    let rows = cols * ratio;
    if cols >= 1. && rows >= 1. {
        let s = 1f64
            .min(cols.floor() * 42. / w as f64)
            .min(rows.floor() * 42. / h as f64);
        let edge = |n: u64| n.min((((n as f64 * s) as u64 / 14) * 14).max(14));
        let (x, y) = (edge(w), edge(h));
        if fits(x, y) {
            return (x, y);
        }
    }
    if h >= w {
        (42, h.min(8190))
    } else {
        (w.min(8190), 42)
    }
}
fn input(j: &Job, video_animation: bool) -> Result<(&'static str, &'static str)> {
    let mut buf = [0u8; 32];
    let mut f = fs::File::open(&j.src).map_err(|_| INVALID)?;
    let n = f.read(&mut buf).map_err(|_| INVALID)?;
    let b = &buf[..n];
    let t = match j.mime.as_str() {
        "image/jpeg" if b.starts_with(b"\xff\xd8\xff") => ("JPEG", "image/jpeg"),
        "image/png" if b.starts_with(b"\x89PNG\r\n\x1a\n") => ("PNG", "image/png"),
        "image/webp" if b.starts_with(b"RIFF") && b.get(8..12) == Some(b"WEBP") => {
            // ImageMagick may decode every animation frame even for a [0] ping.
            // A pair of ANMF chunks selects the video path, which validates the bitstream.
            if video_animation
                && b.len() >= 30
                && &b[12..16] == b"VP8X"
                && b[20] & 2 != 0
                && has_webp_frames(f, b)
            {
                let edge = |i| 1 + u32::from_le_bytes([b[i], b[i + 1], b[i + 2], 0]) as u64;
                if edge(24) * edge(27) > 178_956_970.min(j.pixels.unwrap_or(u64::MAX)) {
                    return Err(LARGE);
                }
                return Err("media_is_animated");
            }
            ("WEBP", "image/webp")
        }
        "image/gif" if b.starts_with(b"GIF8") => ("GIF", "image/gif"),
        "image/tiff" if b.starts_with(b"II*\0") || b.starts_with(b"MM\0*") => {
            ("TIFF", "image/tiff")
        }
        "image/vnd.microsoft.icon"
            if b.starts_with(&[0, 0, 1, 0]) && n >= 6 && b[4..6] != [0, 0] =>
        {
            ("ICO", "image/vnd.microsoft.icon")
        }
        "image/bmp" if b.starts_with(b"BM") => ("BMP", "image/bmp"),
        "image/avif"
            if b.get(4..8) == Some(b"ftyp") && matches!(b.get(8..12), Some(b"avif" | b"avis")) =>
        {
            ("HEIC", "image/avif")
        }
        "image/heic" | "image/heif"
            if b.get(4..8) == Some(b"ftyp") && !matches!(b.get(8..12), Some(b"avif" | b"avis")) =>
        {
            ("HEIC", "image/heif")
        }
        _ => return Err(INVALID),
    };
    Ok(t)
}
fn has_webp_frames(mut file: fs::File, head: &[u8]) -> bool {
    use std::io::{Seek, SeekFrom};
    let end = 8 + u32::from_le_bytes(head[4..8].try_into().unwrap()) as u64;
    let mut pos = 12;
    let mut found = false;
    let mut chunk = [0; 8];
    while pos + 8 <= end {
        if file
            .seek(SeekFrom::Start(pos))
            .and_then(|_| file.read_exact(&mut chunk))
            .is_err()
        {
            break;
        }
        let size = u32::from_le_bytes(chunk[4..].try_into().unwrap()) as u64;
        pos += 8 + size + size % 2;
        if &chunk[..4] == b"ANMF" && size >= 16 && pos <= end {
            if found {
                return true;
            }
            found = true;
        }
    }
    false
}
fn scene(j: &Job, fmt: &str) -> Result<String> {
    let mut best = 0;
    if fmt == "ICO" {
        let mut f = std::io::BufReader::new(fs::File::open(&j.src).map_err(|_| INVALID)?);
        let mut header = [0; 6];
        f.read_exact(&mut header).map_err(|_| INVALID)?;
        let mut area = 0;
        for index in 0..u16::from_le_bytes([header[4], header[5]]) {
            let mut entry = [0; 16];
            f.read_exact(&mut entry).map_err(|_| INVALID)?;
            let side = |b: u8| if b == 0 { 256 } else { u32::from(b) };
            let pixels = side(entry[0]) * side(entry[1]);
            if pixels > area {
                area = pixels;
                best = index;
            }
        }
    }
    Ok(format!("{fmt}:{}[{best}]", j.src.display()))
}
fn header(j: &Job, fmt: &str) -> Result<(u64, u64, bool, bool)> {
    let mut apng = false;
    if fmt == "PNG" {
        use std::io::{Seek, SeekFrom};
        let mut f = fs::File::open(&j.src).map_err(|_| INVALID)?;
        let mut b = [0; 33];
        f.read_exact(&mut b).map_err(|_| INVALID)?;
        if &b[12..16] != b"IHDR" {
            return Err(INVALID);
        }
        let w = u32::from_be_bytes(b[16..20].try_into().unwrap()) as u64;
        let h = u32::from_be_bytes(b[20..24].try_into().unwrap()) as u64;
        if w == 0 || h == 0 {
            return Err(INVALID);
        }
        let (animated, transparent) = tokmo_gateway::image_policy::png_flags(|offset| {
            let mut header = [0; 8];
            f.seek(SeekFrom::Start(offset as u64)).ok()?;
            f.read_exact(&mut header).ok()?;
            Some(header)
        })
        .ok_or(INVALID)?;
        apng = animated;
        if w.max(h) > 16000 || w * h > 16_000_000 {
            return Ok((w, h, matches!(b[25], 4 | 6) || transparent, apng));
        }
    }
    let input = scene(j, fmt)?;
    let data = capture(
        cmd("SHIM_MEDIA_IDENTIFY", "identify").args([
            "-ping",
            "-format",
            "%w %h %r %[orientation]",
            &input,
        ]),
        512,
        INVALID,
    )?;
    let text = std::str::from_utf8(&data).map_err(|_| INVALID)?;
    let mut it = text.split_whitespace();
    let mut edge = || {
        it.next()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| (1..=200_000_000).contains(n))
            .ok_or(INVALID)
    };
    let (mut w, mut h) = (edge()?, edge()?);
    if ["LeftTop", "RightTop", "RightBottom", "LeftBottom"]
        .iter()
        .any(|s| text.contains(s))
    {
        std::mem::swap(&mut w, &mut h)
    }
    let alpha = text.contains("Alpha") || text.contains("Matte");
    let anim = match fmt {
        "GIF" | "WEBP" => {
            capture(
                cmd("SHIM_MEDIA_IDENTIFY", "identify").args([
                    "-ping",
                    "-format",
                    "%n",
                    &format!("{fmt}:{}[0-1]", j.src.display()),
                ]),
                128,
                INVALID,
            )? != b"1"
        }
        "HEIC" => j.mime == "image/avif" && prefix(j)?.get(8..12) == Some(b"avis"),
        "PNG" => apng,
        _ => false,
    };
    Ok((w, h, alpha, anim))
}
fn prefix(j: &Job) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    fs::File::open(&j.src)
        .and_then(|f| f.take(MIB).read_to_end(&mut buf))
        .map_err(|_| INVALID)?;
    Ok(buf)
}

pub fn still(j: &Job) -> Conversion {
    let (profile, output, sample) =
        tokmo_gateway::image_policy::parse(&j.profile).map_err(|_| INVALID)?;
    let video_animation = !sample && matches!(profile, "kimi-live-v1" | "remote-kimi-v2");
    let (fmt, mime) = input(j, video_animation)?;
    // BMP decoders disagree about trailing data. Only decode the declared image extent.
    if fmt == "BMP" {
        let mut src = fs::File::open(&j.src).map_err(|_| INVALID)?;
        let mut head = [0; 14];
        src.read_exact(&mut head).map_err(|_| INVALID)?;
        let bytes = u32::from_le_bytes(head[2..6].try_into().unwrap()) as u64;
        if bytes >= 26 && bytes < length(&j.src)? {
            fs::create_dir(&j.scratch).map_err(|_| INVALID)?;
            let clean = j.scratch.join("image.bmp");
            let mut file = fs::File::create(&clean).map_err(|_| INVALID)?;
            file.write_all(&head)
                .and_then(|_| std::io::copy(&mut src.take(bytes - 14), &mut file))
                .map_err(|_| INVALID)?;
            return still(&Job {
                src: clean,
                dst: j.dst.clone(),
                scratch: j.scratch.join("convert"),
                mime: j.mime.clone(),
                profile: j.profile.clone(),
                pixels: j.pixels,
            });
        }
    }
    let remote = profile.starts_with("remote-");
    let ds = remote || matches!(profile, "deepseek" | "glm-inline-v2");
    let kimi = profile == "kimi-live-v1";
    let cap = match profile {
        "remote-image-v1" => 24_000_000,
        "deepseek" | "glm-inline-v2" | "remote-ds-v2" => 100_000_000,
        "kimi-live-v1" | "remote-kimi-v2" | "remote-glm-v2" => 178_956_970,
        "default" | "kimi" | "glm-image-v1" => 12_000_000,
        _ => return Err(INVALID),
    };
    let (w, h, alpha, anim) = header(j, fmt)?;
    if w * h > cap.min(j.pixels.unwrap_or(cap)) {
        return Err(LARGE);
    }
    if anim && video_animation && matches!(fmt, "GIF" | "WEBP") {
        return Err("media_is_animated");
    }
    let gain = fmt == "JPEG" && prefix(j)?.windows(4).any(|w| w == b"MPF\0");
    if gain {
        let data = fs::read(&j.src).map_err(|_| INVALID)?;
        if !data.windows(13).any(|b| b == b"hdrgm:Version")
            || !data
                .windows(27)
                .any(|b| b == b"http://ns.adobe.com/hdr-gain"[..27].as_ref())
        {
            return Err(INVALID);
        }
    }
    let mut target = if ds {
        ds_size(w, h)
    } else if profile == "kimi" {
        fit(w, h, 1, 1., |x, y| cells(x, y) <= 4096)
    } else {
        (w, h)
    };
    let bounds = |(x, y): (u64, u64)| {
        let scale = (output.max_width.unwrap_or(u32::MAX) as f64 / x as f64)
            .min(output.max_height.unwrap_or(u32::MAX) as f64 / y as f64)
            .min(1.);
        (
            ((x as f64 * scale) as u64).max(1),
            ((y as f64 * scale) as u64).max(1),
        )
    };
    target = bounds(target);
    let limit = output.max_output_bytes.unwrap_or(match profile {
        "default" => 48 * MIB,
        "kimi-live-v1" => 256 * MIB,
        _ => 4 * MIB,
    });
    if anim {
        return animation::sample(j, fmt, &output, target, limit);
    }
    let native_fmt = matches!(fmt, "JPEG" | "PNG")
        || profile != "glm-inline-v2" && (fmt == "WEBP" || ds && fmt == "GIF");
    let mut src = scene(j, fmt)?;
    // Downsample before constructing a high-bit-depth pixel cache. Never change host limits.
    if ds
        && (w * h > 16_000_000 || w.max(h) > 16000)
        && matches!(fmt, "PNG" | "JPEG" | "BMP" | "WEBP")
    {
        let decoder = match fmt {
            "JPEG" => "mjpeg",
            "PNG" => "png",
            "BMP" => "bmp",
            _ => "webp",
        };
        let s = (target.0 as f64 / w as f64).min(target.1 as f64 / h as f64);
        let (x, y) = (
            ((w as f64 * s).round_ties_even() as u64).max(1),
            ((h as f64 * s).round_ties_even() as u64).max(1),
        );
        fs::create_dir(&j.scratch).map_err(|_| INVALID)?;
        let temp = j.scratch.join("scaled.png");
        let mut c = cmd("SHIM_MEDIA_FFMPEG", "ffmpeg");
        c.args([
            "-nostdin",
            "-v",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-threads",
            "1",
            "-filter_threads",
            "1",
            "-f",
            "image2pipe",
            "-c:v",
            decoder,
            "-i",
        ])
        .arg(&j.src)
        .args([
            "-frames:v",
            "1",
            "-vf",
            &format!("scale={x}:{y}:flags=lanczos"),
            "-pix_fmt",
            if alpha { "rgba" } else { "rgb24" },
            "-threads:v",
            "1",
            "-c:v",
            "png",
            "-f",
            "image2",
            "-update",
            "1",
        ])
        .arg(&temp);
        capture(&mut c, 256, INVALID)?;
        src = format!("PNG:{}", temp.display());
    }
    if !remote
        && !gain
        && native_fmt
        && output.allows(mime)
        && target == (w, h)
        && length(&j.src)? <= limit
    {
        if !kimi || fmt == "PNG" {
            capture(
                cmd("SHIM_MEDIA_CONVERT", "convert").args(["-regard-warnings", &src, "null:"]),
                128,
                INVALID,
            )?;
        }
        return native(j, mime);
    }
    let png_first =
        matches!(profile, "default" | "kimi-live-v1") || profile == "glm-image-v1" && !native_fmt;
    for pass in 0..12 {
        let jpeg = !output.allows("image/png")
            || output.allows("image/jpeg")
                && !(alpha || png_first && pass == 0)
                && (ds || fmt == "JPEG" || profile == "glm-image-v1" && fmt != "PNG");
        let mut c = cmd("SHIM_MEDIA_CONVERT", "convert");
        c.args([&src, "-auto-orient", "-colorspace", "sRGB", "-depth", "8"]);
        if !png_first || remote {
            c.arg("-strip");
        }
        if target != (w, h) {
            let size = format!("{}x{}", target.0, target.1);
            c.args(["-filter", "Lanczos", "-resize", &size]);
            if ds {
                c.args([
                    "-gravity",
                    "center",
                    "-background",
                    if alpha { "none" } else { "#7f7f7f" },
                    "-extent",
                    &size,
                ]);
            }
        }
        if jpeg {
            if alpha {
                c.args(["-background", "white", "-alpha", "remove", "-alpha", "off"]);
            }
            c.args(["-sampling-factor", "4:4:4", "-quality", "88"])
                .arg(format!("JPEG:{}", j.dst.display()));
        } else {
            c.args([
                "-define",
                "png:exclude-chunk=date,time",
                "-define",
                if png_first || profile == "glm-image-v1" {
                    "png:compression-level=1"
                } else {
                    "png:compression-level=6"
                },
            ])
            .arg(format!("PNG:{}", j.dst.display()));
        }
        capture(&mut c, 128, INVALID)?;
        let n = length(&j.dst)?;
        if n > 0 && n <= limit {
            return Ok((if jpeg { "image/jpeg" } else { "image/png" }, true));
        }
        if (kimi && output.max_output_bytes.is_none()) || profile == "default" {
            break;
        }
        if png_first && pass == 0 && !kimi {
            continue;
        }
        let factor = match profile {
            "kimi" => 0.8,
            "glm-image-v1" => 0.875f64.min(0.95 * (limit as f64 / n as f64).sqrt()),
            _ => 0.875,
        };
        let shrink = |x: u64| ((x as f64 * factor) as u64).max(1);
        target = (shrink(target.0), shrink(target.1));
        if ds {
            target = bounds(ds_size(target.0, target.1))
        }
    }
    Err(LARGE)
}
