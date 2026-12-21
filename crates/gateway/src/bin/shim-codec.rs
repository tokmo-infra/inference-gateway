//! One isolated local conversion. The worker owns the deadline and kills the process group.
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
#[path = "codec/animation.rs"]
mod animation;
#[path = "codec/image.rs"]
mod image;
#[path = "codec/video.rs"]
mod video;
const MIB: u64 = 1 << 20;
const INVALID: &str = "invalid_media";
const LARGE: &str = "media_too_large";
const VIDEO: &str = "invalid_or_oversized_video";
type Result<T> = std::result::Result<T, &'static str>;
type Conversion = Result<(&'static str, bool)>;
struct Job {
    mime: String,
    src: PathBuf,
    dst: PathBuf,
    scratch: PathBuf,
    profile: String,
    pixels: Option<u64>,
}
fn cmd(variable: &str, fallback: &str) -> Command {
    let mut c = Command::new(env::var_os(variable).unwrap_or_else(|| fallback.into()));
    c.stdin(Stdio::null())
        .stderr(Stdio::null())
        .env("OMP_NUM_THREADS", "1")
        .env("MAGICK_THREAD_LIMIT", "1")
        .env("MAGICK_DISK_LIMIT", "0")
        .env("MAGICK_MAP_LIMIT", "0");
    c
}
fn capture(c: &mut Command, cap: u64, error: &'static str) -> Result<Vec<u8>> {
    let mut child = c
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| "media_codec_unavailable")?;
    let mut out = Vec::new();
    let r = child
        .stdout
        .take()
        .unwrap()
        .take(cap + 1)
        .read_to_end(&mut out);
    let overflow = out.len() as u64 > cap || r.is_err();
    if overflow {
        let _ = child.kill();
    }
    if !child.wait().map_err(|_| error)?.success() || overflow {
        return Err(error);
    }
    Ok(out)
}
fn length(p: &Path) -> Result<u64> {
    fs::metadata(p).map(|m| m.len()).map_err(|_| INVALID)
}
fn native(job: &Job, mime: &'static str) -> Conversion {
    fs::hard_link(&job.src, &job.dst).map_err(|_| INVALID)?;
    Ok((mime, false))
}
fn fit(w: u64, h: u64, unit: u64, mut hi: f64, ok: impl Fn(u64, u64) -> bool) -> (u64, u64) {
    let size = |s: f64| {
        let edge = |n: u64| (((n as f64 * s) as u64 / unit) * unit).max(unit);
        (edge(w), edge(h))
    };
    let (x, y) = size(hi);
    if ok(x, y) {
        return (x, y);
    }
    let mut lo = 0.;
    for _ in 0..32 {
        let mid = (lo + hi) / 2.;
        let (x, y) = size(mid);
        if ok(x, y) { lo = mid } else { hi = mid }
    }
    size(lo)
}
fn cells(w: u64, h: u64) -> u64 {
    w.div_ceil(28) * h.div_ceil(28)
}
fn run() -> Conversion {
    let mut args = env::args().skip(1);
    let kind = args.next().ok_or(INVALID)?;
    let mut job = Job {
        mime: args.next().ok_or(INVALID)?,
        src: args.next().ok_or(INVALID)?.into(),
        dst: args.next().ok_or(INVALID)?.into(),
        scratch: args.next().ok_or(INVALID)?.into(),
        profile: "default".into(),
        pixels: None,
    };
    while let Some(key) = args.next() {
        let v = args.next().ok_or(INVALID)?;
        match key.as_str() {
            "--profile" => job.profile = v,
            "--reserved-pixels" => job.pixels = Some(v.parse().map_err(|_| INVALID)?),
            _ => return Err(INVALID),
        }
    }
    if !job.src.is_file() || job.dst.exists() || length(&job.src)? > 256 * MIB {
        return Err(INVALID);
    }
    match kind.as_str() {
        "image" => image::still(&job),
        "video" => video::moving(&job),
        _ => Err(INVALID),
    }
}
fn main() {
    let result = match run() {
        Ok((mime, changed)) => json!({"mime":mime,"changed":changed}),
        Err(code) => json!({"error":code}),
    };
    println!("{result}");
}
