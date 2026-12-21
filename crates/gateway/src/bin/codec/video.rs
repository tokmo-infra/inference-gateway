use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
struct Info {
    w: u64,
    h: u64,
    fps: f64,
    duration: f64,
    frames: u64,
    h264: bool,
}
fn number(v: &Value) -> Result<f64> {
    v.as_f64()
        .or_else(|| v.as_str()?.parse().ok())
        .filter(|x| x.is_finite() && *x > 0.)
        .ok_or(VIDEO)
}
pub(super) fn source(c: &mut Command, fmt: &str, path: &Path) {
    c.args(["-protocol_whitelist", "file,pipe", "-f", fmt]);
    if fmt == "mov" {
        c.args(["-enable_drefs", "0", "-use_absolute_path", "0"]);
    }
    c.arg("-i").arg(path);
}
fn probe(fmt: &str, path: &Path) -> Result<Info> {
    let mut c = cmd("SHIM_MEDIA_FFPROBE", "ffprobe");
    c.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=width,height,avg_frame_rate,duration,nb_frames,codec_name:format=duration",
        "-of",
        "json",
    ]);
    source(&mut c, fmt, path);
    let data = capture(&mut c, 65536, VIDEO)?;
    let j: Value = serde_json::from_slice(&data).map_err(|_| VIDEO)?;
    let s = &j["streams"][0];
    let w = number(&s["width"])? as u64;
    let h = number(&s["height"])? as u64;
    let (a, b) = s["avg_frame_rate"]
        .as_str()
        .and_then(|s| s.split_once('/'))
        .ok_or(VIDEO)?;
    let fps = a.parse::<f64>().map_err(|_| VIDEO)? / b.parse::<f64>().map_err(|_| VIDEO)?;
    let duration = number(&s["duration"]).or_else(|_| number(&j["format"]["duration"]))?;
    if !fps.is_finite() || fps <= 0. || w.saturating_mul(h) > 178_956_970 {
        return Err(VIDEO);
    }
    let frames = number(&s["nb_frames"])
        .unwrap_or_else(|_| (duration * fps).round_ties_even().max(1.)) as u64;
    Ok(Info {
        w,
        h,
        fps,
        duration,
        frames,
        h264: s["codec_name"] == "h264",
    })
}
fn format(j: &Job) -> Result<&'static str> {
    Ok(match j.mime.as_str() {
        "video/mp4" | "video/mov" | "video/3gpp" => "mov",
        "video/avi" => "avi",
        "video/x-flv" => "flv",
        "video/webm" | "video/x-matroska" => "matroska",
        "video/wmv" => "asf",
        "video/mpeg" | "video/mpg" => {
            let mut b = [0u8; 772];
            let n = fs::File::open(&j.src)
                .and_then(|mut f| f.read(&mut b))
                .map_err(|_| VIDEO)?;
            if [(0, 188), (4, 192), (0, 204)].iter().any(|&(start, step)| {
                n > start + 4 * step && (0..5).all(|i| b[start + i * step] == 0x47)
            }) {
                "mpegts"
            } else if b.starts_with(&[0, 0, 1, 179]) || b.starts_with(&[0, 0, 1, 184]) {
                "mpegvideo"
            } else {
                "mpeg"
            }
        }
        _ => return Err("unsupported_media_type"),
    })
}
fn frames(j: &Job, path: &Path, count: u64) -> Conversion {
    let n = count.min(8);
    let selected = (0..n)
        .map(|i| {
            format!(
                "eq(n\\,{})",
                (i as f64 * (count - 1) as f64 / (n - 1).max(1) as f64).round_ties_even() as u64
            )
        })
        .collect::<Vec<_>>()
        .join("+");
    let mut c = cmd("SHIM_MEDIA_FFMPEG", "ffmpeg");
    c.args([
        "-nostdin",
        "-v",
        "error",
        "-threads",
        "1",
        "-filter_threads",
        "1",
    ]);
    source(&mut c, "mov", path);
    c.args(["-an","-vf",&format!("select={selected},scale='min(768,iw)':'min(768,ih)':force_original_aspect_ratio=decrease"),"-fps_mode","passthrough","-q:v","3","-threads:v","1","-frames:v",&n.to_string(),"-f","image2"]).arg(j.scratch.join("frame%02d.jpg"));
    capture(&mut c, 512, VIDEO)?;
    let mut out = fs::File::create(&j.dst).map_err(|_| VIDEO)?;
    out.write_all(b"[").map_err(|_| VIDEO)?;
    for i in 1..=n {
        let bytes = fs::read(j.scratch.join(format!("frame{i:02}.jpg"))).map_err(|_| VIDEO)?;
        if !bytes.starts_with(&[255, 216]) {
            return Err(VIDEO);
        }
        write!(
            out,
            "{}\"{}\"",
            if i == 1 { "" } else { "," },
            STANDARD.encode(bytes)
        )
        .map_err(|_| VIDEO)?;
    }
    out.write_all(b"]").map_err(|_| VIDEO)?;
    Ok(("application/vnd.shim.frames+json", true))
}
fn native_kimi(info: &Info) -> bool {
    let Info {
        w, h, fps, frames, ..
    } = *info;
    let scale = 1.0f64
        .min((16384. / ((w / 14).max(1) * (h / 14).max(1)) as f64).sqrt())
        .min(7168. / w as f64)
        .min(7168. / h as f64);
    let per = cells(
        ((w as f64 * scale) as u64).max(1),
        ((h as f64 * scale) as u64).max(1),
    );
    let n = frames
        .min(
            (frames as f64 * fps.min(8.) / fps)
                .round_ties_even()
                .max(1.) as u64,
        )
        .min(768)
        .min(655360 / (4 * per))
        .min(4 * (40960 / per));
    n.div_ceil(4) * per <= 8192
        && n * w * h * 3 <= 256 * MIB
        && w.max(h) <= 1920
        && w.min(h) <= 1080
}
pub fn moving(j: &Job) -> Conversion {
    let profile = j.profile.as_str();
    fs::create_dir(&j.scratch).map_err(|_| VIDEO)?;
    if matches!(j.mime.as_str(), "image/gif" | "image/webp") {
        return animation(j);
    }
    let fmt = format(j)?;
    let info = probe(fmt, &j.src)?;
    let Info {
        w,
        h,
        fps,
        frames: total,
        duration,
        ..
    } = info;
    let sample = matches!(profile, "video-frames-v1" | "remote-video-frames-v1");
    let kimi = sample || matches!(profile, "kimi-live-v1" | "remote-kimi-video-v1");
    let glm = profile == "glm-video-v1";
    let limit = if kimi {
        100 * MIB
    } else if glm {
        32 * MIB
    } else {
        100_000_000
    };
    if length(&j.src)? > 150 * MIB {
        return Err(VIDEO);
    }
    let (long, short, decoded) = if glm {
        (1280, 720, 128 * MIB)
    } else {
        (1920, 1080, 256 * MIB)
    };
    let fits = |x: u64, y: u64, n: u64| {
        x.max(y) <= long
            && x.min(y) <= short
            && n.saturating_mul(x * y * 3) <= decoded
            && (glm || n.div_ceil(4) * cells(x, y) <= 8192)
    };
    if !kimi && (w * h > 3840 * 2160 || duration > 600.) {
        return Err(LARGE);
    }
    let n = duration * fps.min(8.);
    let sampled = n.round_ties_even().max(1.) as u64;
    if j.mime == "video/mp4"
        && length(&j.src)? <= limit
        && if kimi {
            profile == "kimi-live-v1" && native_kimi(&info)
        } else {
            let n = if glm { total } else { sampled };
            info.h264 && n <= 96 && (!glm || fps <= 8.) && fits(w, h, n)
        }
    {
        return native(j, "video/mp4");
    }
    let count = if kimi {
        sampled.min(total)
    } else if glm {
        ((n + 1e-6).floor() as u64).max(1)
    } else {
        sampled
    }
    .min(96);
    let (x, y) = if kimi {
        fit(
            w,
            h,
            2,
            1f64.min(1920. / w.max(h) as f64)
                .min(1080. / w.min(h) as f64),
            |x, y| cells(x, y) <= 8192 / count.div_ceil(4),
        )
    } else {
        fit(w, h, 2, 1., |x, y| fits(x, y, count))
    };
    let normalized = j.scratch.join("normalized.mp4");
    let dst = if sample { &normalized } else { &j.dst };
    for q in [if glm { "24" } else { "23" }, "32"] {
        let mut c = cmd("SHIM_MEDIA_FFMPEG", "ffmpeg");
        c.args([
            "-v",
            "error",
            "-nostdin",
            "-y",
            "-threads",
            "2",
            "-filter_threads",
            "1",
        ]);
        source(&mut c, fmt, &j.src);
        c.args(["-map", "0:v:0"]);
        if kimi || glm {
            c.arg("-an");
        } else {
            c.args(["-map", "0:a:0?", "-c:a", "aac"]);
        }
        c.args(["-sn","-dn","-map_metadata","-1","-map_chapters","-1","-vf",&format!("setpts=PTS-STARTPTS,fps={:.10},scale={x}:{y}:force_original_aspect_ratio=decrease:force_divisible_by=2,setsar=1",count as f64/duration),"-c:v","libx264","-preset","veryfast","-crf",q,"-pix_fmt","yuv420p","-threads:v",if kimi{"1"}else{"2"},"-movflags","+faststart","-fs",&(limit+MIB).to_string(),"-f","mp4"]).arg(dst);
        if capture(&mut c, 256, VIDEO).is_err() || length(dst)? > limit {
            continue;
        }
        let out = probe("mov", dst)?;
        if out.frames > 96
            || (out.duration - duration).abs() > (1. / out.fps).max(if kimi { 0.001 } else { 0.11 })
            || !fits(out.w, out.h, out.frames)
            || kimi && out.frames != count
        {
            continue;
        }
        if sample {
            return frames(j, dst, out.frames);
        }
        return Ok(("video/mp4", true));
    }
    Err(VIDEO)
}
fn animation(j: &Job) -> Conversion {
    let live = j.profile == "kimi-live-v1";
    let remote = j.profile == "remote-kimi-animation-v2";
    let gif = j.mime == "image/gif";
    let input = || {
        let mut c = cmd("SHIM_MEDIA_FFMPEG", "ffmpeg");
        c.args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-threads",
            "1",
            "-filter_threads",
            "1",
            "-ignore_loop",
            "1",
            "-min_delay",
            "1",
        ]);
        source(&mut c, if gif { "gif" } else { "webp_anim" }, &j.src);
        c.args(["-map", "0:v:0", "-an", "-map_metadata", "-1"]);
        c
    };
    // Inspect compressed packets, not decoded frames. Inline Kimi only needs
    // proof of animation; elsewhere packet 97 already exceeds the frame limit.
    let packets = capture(
        input().args([
            "-c:v",
            "copy",
            "-frames:v",
            if live { "2" } else { "97" },
            "-f",
            "framecrc",
            "pipe:1",
        ]),
        16384,
        VIDEO,
    )?;
    let meta = std::str::from_utf8(&packets).map_err(|_| VIDEO)?;
    let (w, h) = meta
        .lines()
        .find_map(|l| l.strip_prefix("#dimensions 0: "))
        .and_then(|s| s.split_once('x'))
        .ok_or(VIDEO)?;
    let parse = |s: &str| s.trim().parse::<u64>().map_err(|_| VIDEO);
    let pixels = parse(w)?.saturating_mul(parse(h)?);
    let mut count = 0;
    let mut duration = 0;
    for row in meta.lines().filter(|l| l.starts_with("0,")) {
        count += 1;
        let delay = parse(row.split(',').nth(3).ok_or(VIDEO)?)?;
        duration += delay * if gif { 10 } else { 1 };
    }
    if count < 2 {
        return Err("unsupported_animation");
    }
    let canvas_limit = if live || remote {
        178_956_970
    } else {
        12_000_000
    };
    if pixels > canvas_limit
        || !live && (count > 96 || duration > 60_000)
        || remote && pixels * count > 240_000_000
    {
        return Err(LARGE);
    }
    // Composite one canvas at a time. Reuse the input timestamps for the
    // white background so the final frame is held for its declared duration.
    let filter = concat!(
        "fps=25:round=up,scale='min(iw,1920)':'min(ih,1080)':",
        "force_original_aspect_ratio=decrease:force_divisible_by=2,format=rgba,split[fg][mask];",
        "[mask]drawbox=c=white:t=fill:replace=1[bg];[bg][fg]overlay=format=rgb:shortest=1"
    );
    capture(
        input()
            .args([
                "-vf",
                filter,
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                "23",
                "-pix_fmt",
                "yuv420p",
                "-threads:v",
                "2",
                "-movflags",
                "+faststart",
                "-fs",
                "101000000",
                "-f",
                "mp4",
            ])
            .arg(&j.dst),
        512,
        VIDEO,
    )?;
    if length(&j.dst)? > 100_000_000 {
        return Err(LARGE);
    }
    if live || remote {
        let input = j.scratch.join("anim.mp4");
        fs::rename(&j.dst, &input).map_err(|_| VIDEO)?;
        moving(&Job {
            src: input,
            dst: j.dst.clone(),
            scratch: j.scratch.join("normalize"),
            profile: "kimi-live-v1".into(),
            mime: "video/mp4".into(),
            pixels: None,
        })?;
    }
    Ok(("video/mp4", true))
}
