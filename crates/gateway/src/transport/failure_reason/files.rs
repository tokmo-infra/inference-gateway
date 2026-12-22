//! Private reason-only files. All filesystem work runs on the diagnostic thread.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::PathBuf,
    sync::atomic::Ordering,
    time::{SystemTime, UNIX_EPOCH},
};

pub const RETENTION_SECONDS: u64 = super::super::failure_log::RETENTION.as_secs();
const SEGMENT_BYTES: u64 = 16 * 1024 * 1024;
const SEGMENT_SECONDS: u64 = 60 * 60;

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

struct Active {
    path: PathBuf,
    file: File,
    created: u64,
    bytes: u64,
}

pub struct Writer {
    directory: PathBuf,
    _lock: File,
    active: Option<Active>,
    max_bytes: u64,
    segment_bytes: u64,
    bytes: Option<u64>,
    next_expiry: u64,
}

fn private_error() -> io::Error {
    io::Error::other("failure reason directory must be private and contain regular files")
}

fn created(name: &str) -> Option<u64> {
    let (time, nonce) = name
        .strip_prefix("failure-")?
        .strip_suffix(".jsonl")?
        .split_once('-')?;
    if nonce.len() != 32 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    time.parse().ok()
}

impl Writer {
    pub fn new(directory: PathBuf, max_bytes: u64) -> io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)?;
        let metadata = fs::symlink_metadata(&directory)?;
        if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(private_error());
        }
        let lock_path = directory.join(".writer.lock");
        if fs::symlink_metadata(&lock_path).is_ok_and(|m| !m.is_file()) {
            return Err(private_error());
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(lock_path)?;
        lock.try_lock()
            .map_err(|_| io::Error::other("failure reason directory already has a writer"))?;
        let mut writer = Self {
            directory,
            _lock: lock,
            active: None,
            max_bytes,
            segment_bytes: SEGMENT_BYTES.min(max_bytes),
            bytes: None,
            next_expiry: u64::MAX,
        };
        writer.prune(now(), 0)?;
        Ok(writer)
    }

    pub fn prune(&mut self, timestamp: u64, reserve: u64) -> io::Result<()> {
        self.bytes = None;
        let mut entries = Vec::new();
        let mut bytes: u64 = 0;
        for entry in fs::read_dir(&self.directory)? {
            let entry = entry?;
            let metadata = fs::symlink_metadata(entry.path())?;
            if !metadata.is_file() {
                return Err(private_error());
            }
            bytes = bytes.saturating_add(metadata.len());
            if let Some(time) = entry.file_name().to_str().and_then(created) {
                let expires = time.saturating_add(RETENTION_SECONDS);
                let modified = metadata.modified()?;
                let used = metadata.accessed().unwrap_or(modified).max(modified);
                entries.push((
                    expires > timestamp,
                    used,
                    expires,
                    entry.path(),
                    metadata.len(),
                ));
            }
        }
        // A lowered budget must not silently delete data from an existing store.
        // Evict segments only to make room for a new record in a compliant store.
        if bytes > self.max_bytes {
            return Err(io::Error::other(
                "existing failure reason files exceed the configured budget; archive or remove them first",
            ));
        }
        let mut target = self.max_bytes;
        if bytes.saturating_add(reserve) > self.max_bytes {
            // Expired files first, then least recently used. Count expiry toward the batch.
            entries.sort_unstable();
            target = bytes
                .saturating_sub(self.max_bytes.div_ceil(5))
                .min(self.max_bytes.saturating_sub(reserve));
        }
        self.next_expiry = u64::MAX;
        for (live, _, expires, path, length) in entries {
            if live && bytes <= target {
                self.next_expiry = self.next_expiry.min(expires);
                continue;
            }
            if self.active.as_ref().is_some_and(|a| a.path == path) {
                self.active.take();
            }
            fs::remove_file(path)?;
            bytes = bytes.saturating_sub(length);
            super::PRUNED_FILES.fetch_add(1, Ordering::Relaxed);
            super::PRUNED_BYTES.fetch_add(length, Ordering::Relaxed);
        }
        if bytes.saturating_add(reserve) > self.max_bytes {
            return Err(io::Error::other("failure reason disk budget unavailable"));
        }
        self.bytes = Some(bytes);
        Ok(())
    }

    pub fn append(&mut self, line: &[u8], timestamp: u64) -> io::Result<()> {
        let length = line.len() as u64;
        if length > self.max_bytes {
            return Err(io::Error::other(
                "failure reason record exceeds disk budget",
            ));
        }
        if timestamp >= self.next_expiry || self.bytes.is_none_or(|n| n > self.max_bytes - length) {
            self.prune(timestamp, length)?;
        }
        // The lock gives us exclusive accounting. Re-scan after any create/write error.
        let bytes = self.bytes.take().unwrap();
        let rotate = self.active.as_ref().is_none_or(|a| {
            timestamp.saturating_sub(a.created) >= SEGMENT_SECONDS
                || a.bytes.saturating_add(length) > self.segment_bytes
        });
        if rotate {
            self.active.take();
            let path = self.directory.join(format!(
                "failure-{timestamp}-{}.jsonl",
                uuid::Uuid::new_v4().simple()
            ));
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            self.next_expiry = self
                .next_expiry
                .min(timestamp.saturating_add(RETENTION_SECONDS));
            self.active = Some(Active {
                path,
                file,
                created: timestamp,
                bytes: 0,
            });
        }
        let active = self.active.as_mut().unwrap();
        if let Err(error) = active.file.write_all(line) {
            // Retire the file even if rolling back a partial tail fails.
            let _ = active.file.set_len(active.bytes);
            self.active.take();
            return Err(error);
        }
        active.bytes += length;
        self.bytes = Some(bytes + length);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    fn directory() -> PathBuf {
        std::env::temp_dir().join(format!("shim-reasons-{}", uuid::Uuid::new_v4()))
    }
    fn logs(path: &Path) -> Vec<PathBuf> {
        fs::read_dir(path)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .collect()
    }
    #[test]
    fn expires_after_seven_days_even_without_new_records_and_survives_restart() {
        assert_eq!(RETENTION_SECONDS, 604800);
        let dir = directory();
        let mut writer = Writer::new(dir.clone(), super::super::MAX_BYTES).unwrap();
        let time = now();
        writer.append(b"{\"case\":1}\n", time).unwrap();
        writer.prune(time + RETENTION_SECONDS - 1, 0).unwrap();
        assert_eq!(logs(&dir).len(), 1);
        drop(writer);
        let mut writer = Writer::new(dir.clone(), super::super::MAX_BYTES).unwrap();
        assert_eq!(logs(&dir).len(), 1);
        writer.prune(time + RETENTION_SECONDS, 0).unwrap();
        assert!(logs(&dir).is_empty());
        drop(writer);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn rotates_and_evicts_oldest_before_reaching_disk_limit() {
        let dir = directory();
        let mut writer = Writer::new(dir.clone(), 60).unwrap();
        writer.segment_bytes = 20;
        let time = now();
        for i in 0..10 {
            writer.append(&[b'a' + i; 20], time + u64::from(i)).unwrap();
        }
        let files = logs(&dir);
        assert_eq!(files.len(), 3);
        assert_eq!(
            files
                .iter()
                .map(|p| fs::metadata(p).unwrap().len())
                .sum::<u64>(),
            60
        );
        assert!(files.iter().all(|p| fs::read(p).unwrap()[0] >= b'h'));
        assert!(
            files
                .iter()
                .all(|p| fs::metadata(p).unwrap().permissions().mode() & 0o777 == 0o600)
        );
        writer.prune(time + RETENTION_SECONDS + 9, 0).unwrap();
        assert!(logs(&dir).is_empty());
        writer
            .append(b"next\n", time + RETENTION_SECONDS + 10)
            .unwrap();
        assert_eq!(logs(&dir).len(), 1);
        drop(writer);
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn reclaims_a_fifth_by_recent_use_but_expires_by_creation() {
        let dir = directory();
        let mut writer = Writer::new(dir.clone(), 20).unwrap();
        writer.segment_bytes = 2;
        let start = now() - 100;
        let mut paths = Vec::new();
        for i in 0..10 {
            writer.append(b"0\n", start + i).unwrap();
            let active = writer.active.as_ref().unwrap();
            let first = UNIX_EPOCH + std::time::Duration::from_secs(start + i);
            let used = if i == 0 { SystemTime::now() } else { first };
            active
                .file
                .set_times(fs::FileTimes::new().set_modified(first).set_accessed(used))
                .unwrap();
            paths.push(active.path.clone());
        }
        writer.append(b"1\n", start + 10).unwrap();
        assert_eq!(logs(&dir).len(), 9);
        assert!(paths[0].exists() && !paths[1].exists() && !paths[2].exists());
        writer.append(b"2\n", start + RETENTION_SECONDS).unwrap();
        assert!(!paths[0].exists() && paths[3].exists());
        drop(writer);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refuses_shared_writers_and_nonprivate_directories() {
        let dir = directory();
        let writer = Writer::new(dir.clone(), super::super::MAX_BYTES).unwrap();
        assert!(Writer::new(dir.clone(), super::super::MAX_BYTES).is_err());
        drop(writer);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(Writer::new(dir.clone(), super::super::MAX_BYTES).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
