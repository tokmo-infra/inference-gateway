use super::*;
use std::{env, os::unix::fs::DirBuilderExt};

pub struct Config {
    pub socket: PathBuf,
    pub spool: PathBuf,
    pub cache: PathBuf,
    pub capacity: u64,
    pub ttl: i64,
    pub remote: bool,
    pub pools: [Limits; 2],
}
#[derive(Clone, Copy)]
pub struct Limits {
    pub kind: &'static str,
    pub workers: usize,
    pub queue: usize,
    pub spool: u64,
    pub decode: u64,
}

impl Config {
    pub fn parse() -> Result<Self, Box<dyn std::error::Error>> {
        let setting = |k: &str, d: &str| env::var(k).unwrap_or_else(|_| d.into());
        let slots = setting("SHIM_MEDIA_IMAGE_CAPACITY", "16");
        let gib = setting("SHIM_MEDIA_IMAGE_DECODE_GIB", "16");
        let mult = setting("SHIM_MEDIA_QUEUE_MULTIPLIER", "1");
        if !matches!(slots.as_str(), "16" | "64")
            || !matches!(gib.as_str(), "16" | "32" | "64")
            || !matches!(mult.as_str(), "1" | "3" | "6")
            || slots != "64" && (gib != "16" || mult != "1")
        {
            return Err("invalid image capacity, decode pool or queue multiplier".into());
        }
        let slots: usize = slots.parse()?;
        let mult: usize = mult.parse()?;
        let mut flags = HashMap::new();
        let mut remote = false;
        let mut args = env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--allow-remote-images" => remote = true,
                "-h" | "--help" => {
                    println!(
                        "shim-media --socket PATH --spool DIR [--image-workers N] [--image-queue N] [--video-workers N] [--video-queue N] [--allow-remote-images] [--image-cache-dir DIR] [--image-cache-max-bytes N] [--image-cache-ttl-seconds N]"
                    );
                    std::process::exit(0)
                }
                _ => {
                    let (key, value) = if let Some((k, v)) = arg.split_once('=') {
                        (k.to_string(), v.to_string())
                    } else {
                        (arg, args.next().ok_or("missing argument value")?)
                    };
                    flags.insert(key, value);
                }
            }
        }
        let socket = PathBuf::from(flags.remove("--socket").ok_or("missing --socket")?);
        let spool = PathBuf::from(flags.remove("--spool").ok_or("missing --spool")?);
        let mut opt = |name: &str, d: &str| {
            flags
                .remove(&format!("--image-cache-{name}"))
                .unwrap_or_else(|| {
                    setting(
                        &format!(
                            "SHIM_MEDIA_IMAGE_CACHE_{}",
                            name.replace('-', "_").to_ascii_uppercase()
                        ),
                        d,
                    )
                })
        };
        let dir = opt("dir", "");
        let cache = if dir.is_empty() {
            spool.join("image-cache")
        } else {
            dir.into()
        };
        let capacity = opt("max-bytes", "137438953472").parse()?;
        let ttl: i64 = opt("ttl-seconds", "86400").parse()?;
        if capacity > 1 << 60 || !(1..=365 * 86400).contains(&ttl) {
            return Err("invalid cache capacity or TTL".into());
        }
        let mut pools = [
            Limits {
                kind: "image",
                workers: slots,
                queue: slots / 2 * mult,
                spool: 4 * GIB * (slots / 16) as u64,
                decode: if slots == 64 {
                    gib.parse::<u64>()? * GIB
                } else {
                    2 * GIB
                },
            },
            Limits {
                kind: "video",
                workers: 4,
                queue: 2 * mult,
                // Kimi reserves one GiB per admitted video, including queued uploads.
                spool: if mult == 6 { 16 * GIB } else { 8 * GIB },
                decode: 2 * GIB,
            },
        ];
        for pool in &mut pools {
            for (name, n) in [("workers", &mut pool.workers), ("queue", &mut pool.queue)] {
                if let Some(v) = flags.remove(&format!("--{}-{name}", pool.kind)) {
                    let value = v.parse()?;
                    if !(1..=*n).contains(&value) {
                        return Err("worker or queue limit exceeds the validated design cap".into());
                    }
                    *n = value;
                }
            }
        }
        if !flags.is_empty() {
            return Err("unknown argument".into());
        }
        if remote && slots == 64 {
            verify_sandbox()?;
        }
        Ok(Self {
            socket,
            spool,
            cache,
            capacity,
            ttl: ttl * 1_000_000_000,
            remote,
            pools,
        })
    }
}

pub fn private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}
pub fn lock(path: &Path) -> io::Result<File> {
    let f = File::options()
        .append(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path.join(".lock"))?;
    fs2::FileExt::try_lock_exclusive(&f)?;
    Ok(f)
}

#[cfg(not(target_os = "linux"))]
fn verify_sandbox() -> io::Result<()> {
    Err(io::Error::other(
        "64-slot remote worker requires Linux sandbox",
    ))
}
#[cfg(target_os = "linux")]
fn verify_sandbox() -> io::Result<()> {
    let fail = || {
        io::Error::other(
            "remote images require a separate unprivileged worker in a read-only sandbox with Unix sockets only",
        )
    };
    let status = fs::read_to_string("/proc/self/status")?;
    let field = |k: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(k))
            .map(str::trim)
    };
    if field("NoNewPrivs:") != Some("1")
        || field("CapEff:").and_then(|v| u64::from_str_radix(v, 16).ok()) != Some(0)
    {
        return Err(fail());
    }
    // Query the effective process identity and filesystem, then test both network families.
    unsafe {
        let uid = libc::geteuid();
        let mut stat = std::mem::zeroed();
        if uid == 0
            || libc::statvfs(c"/".as_ptr(), &mut stat) != 0
            || stat.f_flag & libc::ST_RDONLY == 0
        {
            return Err(fail());
        }
        let mut pwd = std::mem::zeroed();
        let mut result = std::ptr::null_mut();
        let mut buf = [0; 16384];
        if libc::getpwnam_r(
            c"shim".as_ptr(),
            &mut pwd,
            buf.as_mut_ptr(),
            buf.len(),
            &mut result,
        ) != 0
        {
            return Err(fail());
        }
        if !result.is_null()
            && (uid == pwd.pw_uid
                || libc::getegid() == pwd.pw_gid
                || field("Groups:")
                    .ok_or_else(fail)?
                    .split_whitespace()
                    .any(|s| s.parse().ok() == Some(pwd.pw_gid)))
        {
            return Err(fail());
        }
        for family in [libc::AF_INET, libc::AF_INET6] {
            let fd = libc::socket(family, libc::SOCK_STREAM, 0);
            if fd >= 0 {
                libc::close(fd);
                return Err(fail());
            }
            if !matches!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::EPERM | libc::EACCES | libc::EAFNOSUPPORT)
            ) {
                return Err(fail());
            }
        }
    }
    Ok(())
}
