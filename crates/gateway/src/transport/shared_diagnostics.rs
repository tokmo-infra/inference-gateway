//! Local filesystem only. Each transaction holds the same flock across discovery,
//! retention, rotation and append. No writer keeps a segment descriptor between calls.
use fs2::FileExt;
use std::{
    cell::RefCell,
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
type Tail = (u64, PathBuf, u64);

// Each log thread owns a snapshot. While holding pool.lock only the two current
// tails can grow without changing either directory, even during a rolling update.
#[derive(Clone)]
struct Inventory {
    directories: [SystemTime; 2],
    until: u64,
    sealed: u64,
    tails: [Option<Tail>; 2],
}
fn segment_meta(path: &Path) -> io::Result<fs::Metadata> {
    let m = path.symlink_metadata()?;
    if !m.is_file() || m.nlink() != 1 || m.mode() & 0o777 != 0o600
        || m.uid() != unsafe { libc::geteuid() }
    {
        return Err(invalid());
    }
    Ok(m)
}

#[derive(Clone)]
pub struct Pool {
    root: PathBuf,
    kind: &'static str,
    cap: u64,
    inventory: RefCell<Option<Inventory>>,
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
            inventory: RefCell::new(None),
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
        if add > self.cap || line.is_some_and(|l| l.last() != Some(&b'\n')) {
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
                    .filter(|v| *v > 0 && *v >= add)
                    .ok_or_else(invalid)?
            }
            Err(e) => return Err(e),
        };
        TRANSACTIONS.fetch_add(1, Ordering::Relaxed);
        let (total, last) = self.room(now, add, cap)?;
        if let Some(line) = line {
            let p = if let Some((_, p, _)) = last.filter(|(t, _, sz)| {
                now.saturating_sub(*t) < 3600_000_000_000 && sz.saturating_add(add) <= self.seg
            }) {
                p
            } else {
                self.inventory.replace(None);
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
    fn room(&self, now: u64, add: u64, cap: u64) -> io::Result<(u64, Option<Tail>)> {
        let dirs = [self.root.join("raw"), self.root.join("reasons")];
        let stamps = [dirs[0].symlink_metadata()?.modified()?, dirs[1].symlink_metadata()?.modified()?];
        let slot = usize::from(self.kind == "reasons");
        if let Some(index) = self.inventory.borrow_mut().as_mut()
            && index.directories == stamps && now < index.until
        {
            let mut bytes = index.sealed;
            for (_, path, size) in index.tails.iter_mut().flatten() {
                *size = segment_meta(path)?.len();
                bytes = bytes.checked_add(*size).ok_or_else(invalid)?;
            }
            if bytes <= cap - add {
                return Ok((bytes, index.tails[slot].clone()));
            }
        }
        self.inventory.replace(None);
        let mut entries = Vec::new();
        let mut total = 0u64;
        for (k, dir) in dirs.iter().enumerate() {
            for e in fs::read_dir(dir)? {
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
                let m = segment_meta(&p)?;
                // Reads may improve recency, but never extend the segment deadline.
                let used = m.accessed().ok().filter(|a| m.modified().is_ok_and(|w| *a > w))
                    .and_then(|a| a.duration_since(UNIX_EPOCH).ok())
                    .map_or(t, |a| t.max(a.as_nanos() as u64));
                total = total.checked_add(m.len()).ok_or_else(invalid)?;
                entries.push((now.saturating_sub(t) < WEEK, used, t, p, k, m.len(), imported));
            }
        }
        let goal = if total > cap - add {
            entries.sort_unstable(); // Expired first, then least recently accessed.
            (cap - cap.div_ceil(5)).saturating_sub(add)
        } else { total };
        let mut index = Inventory {
            directories: stamps, until: now.saturating_add(30_000_000_000),
            sealed: 0, tails: [None, None],
        };
        for (live, _, t, p, k, size, imported) in entries {
            if !live || total > goal {
                fs::remove_file(&p)?;
                total -= size;
                continue;
            }
            index.until = index.until.min(t.saturating_add(WEEK));
            if !imported && index.tails[k].as_ref().is_none_or(|(stamp, path, _)| (t, &p) > (*stamp, path)) {
                index.tails[k] = Some((t, p, size));
            }
        }
        index.sealed = total - index.tails.iter().flatten().map(|x| x.2).sum::<u64>();
        let last = index.tails[slot].clone();
        // A directory can change twice in one filesystem clock tick. Keep only a
        // settled snapshot; the next writer rescans after rotation or deletion.
        if stamps.iter().all(|t| t.elapsed().is_ok_and(|age| age.as_millis() >= 20))
            && dirs[0].metadata()?.modified()? == stamps[0]
            && dirs[1].metadata()?.modified()? == stamps[1]
        {
            self.inventory.replace(Some(index));
        }
        Ok((total, last))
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
        assert_eq!(fs::read_dir(&archives).unwrap().count(), 25);
        for n in 0..32 {
            assert_eq!(
                archives
                    .join(format!("archive-{}-{:032x}.jsonl", now - 100 + n, n))
                    .exists(),
                n >= 7
            );
        }
    }
    #[test]
    fn evicts_oldest_across_streams_and_repairs_tail() {
        let d = root();
        let mut p = Pool::open(d.path().into(), "reasons").unwrap();
        p.cap = 40;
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
    fn reads_protect_cold_segments_only_until_their_retention_deadline() {
        let d = root();
        let mut pool = Pool::open(d.path().into(), "raw").unwrap();
        pool.cap = 100;
        pool.seg = 10;
        let start = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64;
        let path = |i| d.path().join("raw").join(format!("archive-{}-{i:032x}.jsonl", start + i));
        for i in 0..10_u64 { file(&path(i), true).unwrap().set_len(10).unwrap(); }
        let recent = SystemTime::now() + std::time::Duration::from_secs(1);
        file(&path(0), false).unwrap().set_times(fs::FileTimes::new().set_accessed(recent)).unwrap();
        pool.transaction(Some(b"123456789\n"), start+100).unwrap();
        assert!(path(0).exists());
        assert!(!path(1).exists() && !path(2).exists() && !path(3).exists());
        assert!(path(4).exists());
        pool.transaction(None, start + WEEK).unwrap();
        assert!(!path(0).exists() && path(4).exists());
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
