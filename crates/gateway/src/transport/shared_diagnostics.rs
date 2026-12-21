//! Local filesystem only. Each transaction holds the same flock across discovery,
//! retention, rotation and append. No writer keeps a segment descriptor between calls.
use fs2::FileExt;
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
pub const CAP: u64 = 32 << 30;
use std::sync::atomic::{AtomicU64, Ordering};
static EFFECTIVE: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
static TRANSACTIONS: AtomicU64 = AtomicU64::new(0);
pub(super) fn metrics() -> String {
    if std::env::var_os("SHIM_SHARED_DIAGNOSTIC_DIR").is_none() {
        return String::new();
    }
    let usable = EFFECTIVE.load(Ordering::Relaxed);
    let mut output = format!(
        "shim_diagnostic_pool_cap_bytes {CAP}\nshim_diagnostic_pool_transactions_total {}\n",
        TRANSACTIONS.load(Ordering::Relaxed)
    );
    if usable != 0 {
        output.push_str(&format!("shim_diagnostic_pool_reserved_bytes {}\nshim_diagnostic_pool_effective_bytes {usable}\nshim_diagnostic_pool_used_bytes {}\n",CAP-usable,BYTES.load(Ordering::Relaxed)));
    }
    output
}
// Drain only ready records. A large raw line is written alone without another copy.
#[derive(Default)]
pub(super) struct Batch {
    bytes: Vec<u8>,
    records: u64,
}
impl Batch {
    pub fn push(&mut self, line: Vec<u8>) {
        if self.bytes.is_empty() {
            self.bytes = line;
        } else {
            self.bytes.extend(line);
        }
        self.records += 1;
    }
    pub fn len(&self) -> u64 {
        self.records
    }
    pub fn large(line: &[u8]) -> bool {
        line.len() >= 512 * 1024
    }
    pub fn full(&self) -> bool {
        self.records >= 32 || self.bytes.len() >= 512 * 1024
    }
    pub fn flush(&mut self, pool: &Pool, ok: &AtomicU64, errors: &AtomicU64) -> bool {
        if self.records == 0 {
            return true;
        }
        let success = pool.write(Some(&self.bytes)).is_ok();
        (if success { ok } else { errors }).fetch_add(self.records, Ordering::Relaxed);
        *self = Self::default();
        success
    }
}
const CHUNK: u64 = 4 << 30;
const SEG: u64 = 64 << 20;
const WEEK: u64 = 7 * 86400 * 1_000_000_000;
fn invalid() -> io::Error {
    io::Error::other("unexpected entry in shared diagnostic store")
}
fn dir(p: &Path) -> io::Result<()> {
    let m = p.symlink_metadata()?;
    if !p.is_absolute()
        || !m.is_dir()
        || m.mode() & 0o777 != 0o700
        || m.uid() != unsafe { libc::geteuid() }
    {
        return Err(invalid());
    }
    Ok(())
}
fn file(p: &Path, create: bool) -> io::Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .append(true)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(p)?;
    let m = f.metadata()?;
    if !m.is_file()
        || m.mode() & 0o777 != 0o600
        || m.uid() != unsafe { libc::geteuid() }
        || m.nlink() != 1
    {
        return Err(invalid());
    }
    Ok(f)
}
#[derive(Clone)]
pub struct Pool {
    root: PathBuf,
    kind: &'static str,
    cap: u64,
    batch: u64,
    seg: u64,
}
impl Pool {
    pub fn configured(kind: &'static str) -> io::Result<Option<Self>> {
        std::env::var_os("SHIM_SHARED_DIAGNOSTIC_DIR")
            .map(|p| Self::open(p.into(), kind))
            .transpose()
    }
    pub fn open(root: PathBuf, kind: &'static str) -> io::Result<Self> {
        let m = root.symlink_metadata()?;
        let admin = if cfg!(test) {
            unsafe { libc::geteuid() }
        } else {
            0
        };
        if !root.is_absolute() || !m.is_dir() || m.uid() != admin || m.mode() & 0o022 != 0 {
            return Err(invalid());
        }
        for k in ["raw", "reasons"] {
            dir(&root.join(k))?
        }
        let pool = Self {
            root,
            kind,
            cap: CAP,
            batch: CHUNK,
            seg: SEG,
        };
        pool.write(None)?;
        Ok(pool)
    }
    pub fn write(&self, line: Option<&[u8]>) -> io::Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos() as u64;
        self.transaction(line, now)
    }
    fn transaction(&self, line: Option<&[u8]>, now: u64) -> io::Result<()> {
        let add = line.map_or(0, |l| l.len() as u64);
        if add > self.cap - self.batch || line.is_some_and(|l| l.last() != Some(&b'\n')) {
            return Err(invalid());
        }
        let lock = file(&self.root.join("pool.lock"), false)?;
        FileExt::lock_exclusive(&lock)?;
        let cap = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.root.join("legacy-reserved-bytes"))
        {
            Ok(f) => {
                let m = f.metadata()?;
                if !m.is_file()
                    || m.nlink() != 1
                    || m.len() > 24
                    || m.mode() & 0o022 != 0
                    || m.uid() != self.root.symlink_metadata()?.uid()
                {
                    return Err(invalid());
                }
                let mut s = String::new();
                f.take(25).read_to_string(&mut s)?;
                let n = s.trim().parse::<u64>().map_err(|_| invalid())?;
                self.cap
                    .checked_sub(n)
                    .filter(|v| *v > self.batch + add)
                    .ok_or_else(invalid)?
            }
            Err(e) => return Err(e),
        };
        let mut entries = Vec::new();
        let mut total = 0u64;
        for k in ["raw", "reasons"] {
            for e in fs::read_dir(self.root.join(k))? {
                let e = e?;
                let p = e.path();
                let name = e.file_name();
                let s = name.to_str().ok_or_else(invalid)?;
                let imported = s.starts_with("archive-");
                let (stamp, id) = s
                    .strip_prefix("archive-")
                    .or_else(|| s.strip_prefix("failure-"))
                    .and_then(|s| s.strip_suffix(".jsonl"))
                    .and_then(|s| s.split_once('-'))
                    .ok_or_else(invalid)?;
                let t: u64 = stamp.parse().map_err(|_| invalid())?;
                if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(invalid());
                }
                let m = p.symlink_metadata()?;
                if !m.is_file()
                    || m.nlink() != 1
                    || m.mode() & 0o777 != 0o600
                    || m.uid() != unsafe { libc::geteuid() }
                {
                    return Err(invalid());
                }
                total = total.checked_add(m.len()).ok_or_else(invalid)?;
                entries.push((t, p, k, m.len(), imported));
            }
        }
        TRANSACTIONS.fetch_add(1, Ordering::Relaxed);
        if total.saturating_add(add) > cap {
            entries.sort_unstable();
        }
        let goal = if total.saturating_add(add) > cap {
            total.saturating_sub(self.batch).min(cap - add)
        } else {
            total
        };
        let mut last = None;
        for (t, p, k, size, imported) in entries {
            if now.saturating_sub(t) >= WEEK || total > goal {
                fs::remove_file(&p)?;
                total -= size;
            } else if !imported
                && k == self.kind
                && last
                    .as_ref()
                    .is_none_or(|(stamp, path, _): &(u64, PathBuf, u64)| (t, &p) > (*stamp, path))
            {
                last = Some((t, p, size));
            }
        }
        if let Some(line) = line {
            let p = if let Some((_, p, _)) = last.filter(|(t, _, sz)| {
                now.saturating_sub(*t) < 3600_000_000_000 && sz.saturating_add(add) <= self.seg
            }) {
                p
            } else {
                self.root.join(self.kind).join(format!(
                    "failure-{now}-{}.jsonl",
                    uuid::Uuid::new_v4().simple()
                ))
            };
            let mut f = file(&p, true)?;
            let mut end = f.metadata()?.len();
            // Recover a torn final record after a killed writer, under the same lock.
            if end > 0 {
                f.seek(SeekFrom::Start(end - 1))?;
                let mut b = [0];
                f.read_exact(&mut b)?;
                if b[0] != b'\n' {
                    let mut buf = [0; 8192];
                    while end > 0 {
                        let n = end.min(buf.len() as u64) as usize;
                        f.seek(SeekFrom::Start(end - n as u64))?;
                        f.read_exact(&mut buf[..n])?;
                        if let Some(i) = buf[..n].iter().rposition(|b| *b == b'\n') {
                            end = end - n as u64 + i as u64 + 1;
                            break;
                        }
                        end -= n as u64;
                    }
                    f.set_len(end)?;
                }
            }
            if let Err(e) = f.write_all(line) {
                f.set_len(end)?;
                return Err(e);
            }
        }
        EFFECTIVE.store(cap, Ordering::Relaxed);
        BYTES.store(total + add, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeSet, os::unix::fs::PermissionsExt, process::Command};
    fn root() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for p in [
            d.path().to_owned(),
            d.path().join("raw"),
            d.path().join("reasons"),
        ] {
            fs::create_dir_all(&p).unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap();
        }
        file(&d.path().join("pool.lock"), true).unwrap();
        fs::write(d.path().join("legacy-reserved-bytes"), b"0").unwrap();
        d
    }
    #[test]
    fn process_writer() {
        let Some(root) = std::env::var_os("SHIM_POOL_TEST_ROOT") else {
            return;
        };
        let pool = Pool::open(root.into(), "raw").unwrap();
        for n in 0..80 {
            pool.write(Some(format!("[{},{}]\n", std::process::id(), n).as_bytes()))
                .unwrap();
        }
    }
    #[test]
    fn two_processes_share_one_file() {
        let d = root();
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        for n in 0..32 {
            let path = d.path().join("reasons").join(format!(
                "archive-{}-{:032x}.jsonl",
                now - 100 + n,
                n
            ));
            file(&path, true).unwrap().set_len(1 << 30).unwrap();
        }
        let mut kids = Vec::new();
        for _ in 0..2 {
            kids.push(
                Command::new(std::env::current_exe().unwrap())
                    .arg("shared_diagnostics::tests::process_writer")
                    .env("SHIM_POOL_TEST_ROOT", d.path())
                    .spawn()
                    .unwrap(),
            );
        }
        for mut k in kids {
            assert!(k.wait().unwrap().success())
        }
        let paths = fs::read_dir(d.path().join("raw"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(paths.len(), 1);
        let content = fs::read_to_string(paths[0].path()).unwrap();
        let items: BTreeSet<(u32, u32)> = content
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(items.len(), 160);
        assert_eq!(content.lines().count(), 160);
        let archives = d.path().join("reasons");
        assert_eq!(fs::read_dir(&archives).unwrap().count(), 28);
        for n in 0..32 {
            assert_eq!(
                archives
                    .join(format!("archive-{}-{:032x}.jsonl", now - 100 + n, n))
                    .exists(),
                n >= 4
            );
        }
    }
    #[test]
    fn evicts_oldest_across_streams_and_repairs_tail() {
        let d = root();
        let mut p = Pool::open(d.path().into(), "reasons").unwrap();
        p.cap = 40;
        p.batch = 16;
        p.seg = 8;
        let line = b"1234567\n";
        for n in 1..=5 {
            p.kind = if n < 3 { "reasons" } else { "raw" };
            p.transaction(Some(line), n).unwrap();
        }
        p.transaction(Some(line), 6).unwrap();
        assert_eq!(fs::read_dir(d.path().join("reasons")).unwrap().count(), 0);
        p.seg = 64;
        let last = fs::read_dir(d.path().join("raw"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .max()
            .unwrap();
        file(&last, false).unwrap().write_all(b"bad").unwrap();
        p.transaction(Some(b"1\n"), 7).unwrap();
        assert_eq!(fs::read(last).unwrap(), b"1234567\n1\n");
    }

    #[test]
    fn batch_preserves_json_lines_and_counts_records() {
        let d = root();
        let pool = Pool::open(d.path().into(), "raw").unwrap();
        let mut batch = Batch::default();
        for n in 0..32 {
            batch.push(format!("[{n}]\n").into_bytes());
        }
        let ok = AtomicU64::default();
        let errors = AtomicU64::default();
        assert!(batch.full() && batch.flush(&pool, &ok, &errors));
        assert_eq!(ok.load(Ordering::Relaxed), 32);
        let path = fs::read_dir(d.path().join("raw"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        let lines = fs::read_to_string(path).unwrap();
        assert_eq!(lines.lines().count(), 32);
        assert!(lines.ends_with("[31]\n"));
        fs::write(d.path().join("legacy-reserved-bytes"), "bad").unwrap();
        batch.push(b"[1]\n".to_vec());
        batch.push(b"[2]\n".to_vec());
        assert!(!batch.flush(&pool, &ok, &errors));
        assert_eq!(errors.load(Ordering::Relaxed), 2);
    }
}
