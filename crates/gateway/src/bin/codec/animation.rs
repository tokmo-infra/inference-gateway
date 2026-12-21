use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use tokmo_gateway::image_policy::{IMAGE_FRAMES, ImageOutput};

// Count compressed packets first, then decode in presentation order. No seeks on
// delta frames, frame-rate resampling, or allocation proportional to frame count.
pub(super) fn sample(
    j: &Job,
    fmt: &str,
    output: &ImageOutput,
    size: (u64, u64),
    limit: u64,
) -> Conversion {
    let format = match fmt {
        "GIF" => "gif",
        "WEBP" => "webp_anim",
        "PNG" => "apng",
        "HEIC" => "mov",
        _ => return Err(INVALID),
    };
    let source = |stream: &str| {
        let mut c = cmd("SHIM_MEDIA_FFMPEG", "ffmpeg");
        c.args([
            "-v",
            "error",
            "-nostdin",
            "-xerror",
            "-threads",
            "1",
            "-filter_threads",
            "1",
        ]);
        if format != "mov" {
            c.args(["-ignore_loop", "1"]);
        }
        video::source(&mut c, format, &j.src);
        c.args(["-map", stream, "-an", "-sn", "-dn", "-map_metadata", "-1"]);
        c
    };
    let count = |stream| {
        let raw = capture(
            source(stream).args([
                "-c:v",
                "copy",
                "-stats_period",
                "3600",
                "-progress",
                "pipe:1",
                "-f",
                "null",
                "-",
            ]),
            4096,
            INVALID,
        )?;
        std::str::from_utf8(&raw)
            .map_err(|_| INVALID)?
            .lines()
            .rev()
            .find_map(|s| s.strip_prefix("frame="))
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&n| n > 0)
            .ok_or(INVALID)
    };
    // An AVIF poster can precede the animation track.
    let (track, n) = if format == "mov"
        && let Ok(n) = count("0:v:1")
    {
        ("0:v:1", n)
    } else {
        ("0:v:0", count("0:v:0")?)
    };
    let take = if n > 5 { 5 } else { 1 };
    let select = (0..take)
        .map(|i| format!("eq(n\\,{})", ((n - 1) * i + 2) / 4))
        .collect::<Vec<_>>()
        .join("+");
    let png = output.allows("image/png") && !output.allows("image/jpeg");
    let (extension, mime) = if png {
        ("png", "image/png")
    } else {
        ("jpg", "image/jpeg")
    };
    fs::create_dir(&j.scratch).map_err(|_| INVALID)?;
    let (mut w, mut h) = size;
    let bundle = if tokmo_gateway::image_policy::base(&j.profile) == "kimi-live-v1" {
        256 * MIB
    } else {
        4 * MIB
    };
    let per = if take == 1 {
        limit
    } else {
        limit.min((bundle - 512) * 3 / 4 / take)
    };
    for _ in 0..12 {
        let filter = format!(
            "select={select},scale={w}:{h}:force_original_aspect_ratio=decrease:flags=lanczos,setsar=1"
        );
        let mut c = source(track);
        c.args([
            "-y",
            "-vf",
            &filter,
            "-fps_mode",
            "passthrough",
            "-frames:v",
            &take.to_string(),
            "-threads:v",
            "1",
        ]);
        if png {
            c.args(["-c:v", "png", "-compression_level", "3"]);
        } else {
            c.args(["-c:v", "mjpeg", "-q:v", "3"]);
        }
        c.args(["-f", "image2"])
            .arg(j.scratch.join(format!("part%d.{extension}")));
        capture(&mut c, 512, INVALID)?;
        let path = |i| j.scratch.join(format!("part{i}.{extension}"));
        let mut largest = 0;
        for i in 1..=take {
            largest = largest.max(length(&path(i))?);
        }
        if largest <= per {
            if take == 1 {
                fs::rename(path(1), &j.dst).map_err(|_| INVALID)?;
                return Ok((mime, true));
            }
            let mut out = fs::File::create(&j.dst).map_err(|_| INVALID)?;
            for i in 1..=take {
                let bytes = fs::read(path(i)).map_err(|_| INVALID)?;
                write!(
                    out,
                    "{}\"data:{mime};base64,{}\"",
                    if i == 1 { "[" } else { "," },
                    STANDARD.encode(bytes)
                )
                .map_err(|_| INVALID)?;
            }
            out.write_all(b"]").map_err(|_| INVALID)?;
            return Ok((IMAGE_FRAMES, true));
        }
        if w == 1 && h == 1 {
            break;
        }
        let shrink = 0.9 * (per as f64 / largest as f64).sqrt();
        w = ((w as f64 * shrink) as u64).max(1);
        h = ((h as f64 * shrink) as u64).max(1);
    }
    Err(LARGE)
}
