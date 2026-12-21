use super::*;

#[derive(Default)]
pub struct Spool {
    pub root: PathBuf,
    pub bytes: AtomicU64,
    pending: Mutex<Vec<(PathBuf, u64)>>,
}
impl Spool {
    pub fn pending(&self) -> usize {
        self.pending.lock().unwrap().len()
    }
    pub fn retry(&self) {
        let jobs = std::mem::take(&mut *self.pending.lock().unwrap());
        for (dir, n) in jobs {
            self.release(dir, n)
        }
    }
    fn release(&self, dir: PathBuf, n: u64) {
        if let Err(e) = fs::remove_dir_all(&dir)
            && e.kind() != io::ErrorKind::NotFound
        {
            self.pending.lock().unwrap().push((dir, n));
            return;
        }
        self.bytes.fetch_sub(n, Relaxed);
    }
    pub fn allocate(self: &Arc<Self>, n: u64) -> io::Result<Allocation> {
        let path = self.root.join(format!("job-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        self.bytes.fetch_add(n, Relaxed);
        Ok(Allocation {
            path,
            spool: self.clone(),
            bytes: AtomicU64::new(n),
        })
    }
}
// Ownership follows the last reader, including an asynchronous cache publication.
pub struct Allocation {
    pub path: PathBuf,
    spool: Arc<Spool>,
    bytes: AtomicU64,
}
impl Drop for Allocation {
    fn drop(&mut self) {
        self.spool
            .release(std::mem::take(&mut self.path), self.size())
    }
}
impl Allocation {
    pub fn size(&self) -> u64 {
        self.bytes.load(Relaxed)
    }
    pub fn resize(&self, n: u64) {
        let old = self.bytes.swap(n, Relaxed);
        if n > old {
            self.spool.bytes.fetch_add(n - old, Relaxed);
        } else {
            self.spool.bytes.fetch_sub(old - n, Relaxed);
        }
    }
    pub fn settle(&self, success: bool) -> io::Result<u64> {
        let size = if success {
            let out = self.path.join("out");
            let m = out.symlink_metadata()?;
            if !m.is_file() || m.len() == 0 || m.len() > self.size() {
                return Err(io::Error::other("invalid codec output"));
            }
            for e in fs::read_dir(&self.path)? {
                let e = e?;
                if e.path() != out {
                    if e.file_type()?.is_dir() {
                        fs::remove_dir_all(e.path())?
                    } else {
                        fs::remove_file(e.path())?
                    }
                }
            }
            m.len()
        } else {
            fs::remove_dir_all(&self.path)?;
            0
        };
        self.resize(size);
        Ok(size)
    }
}

pub fn open_checked(path: &Path, size: u64) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    if !m.is_file() || size == 0 || m.len() != size {
        return Err(io::Error::other("invalid result"));
    }
    Ok(file)
}
#[derive(PartialEq, Eq)]
pub struct Stamp {
    dev: u64,
    ino: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    sample: [u8; 32],
}
impl Stamp {
    pub fn read(f: &File, size: u64) -> io::Result<Self> {
        let m = f.metadata()?;
        if m.len() != size {
            return Err(io::Error::other("size changed"));
        }
        let mut buf = [0; 8192];
        let first = size.min(4096) as usize;
        let total = size.min(8192) as usize;
        f.read_exact_at(&mut buf[..first], 0)?;
        if total > first {
            f.read_exact_at(&mut buf[first..total], size - (total - first) as u64)?;
        }
        Ok(Self {
            dev: m.dev(),
            ino: m.ino(),
            mtime: (m.mtime(), m.mtime_nsec()),
            ctime: (m.ctime(), m.ctime_nsec()),
            sample: Sha256::digest(&buf[..total]).into(),
        })
    }
}
