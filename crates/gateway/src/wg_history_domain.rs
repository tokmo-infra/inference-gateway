//! Opt-in fresh history generation. Never initialize a marker in any existing directory.
use crate::{Error, env};
use fs2::FileExt;
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::PathBuf,
};

pub struct Domain {
    dir: PathBuf,
    owner: String,
}
impl Domain {
    pub fn from_env(unified: bool) -> Result<Option<Self>, Error> {
        match env("SHIM_WG_HISTORY_ENABLE", "0").as_str() {
            "0" => return Ok(None),
            "1" => (),
            _ => return Err("invalid SHIM_WG_HISTORY_ENABLE".into()),
        }
        let dir = PathBuf::from(
            std::env::var_os("SHIM_HISTORY_DIR")
                .ok_or("explicit fresh SHIM_HISTORY_DIR required")?,
        );
        let owner = std::env::var("SHIM_HISTORY_NODE")?;
        if !unified
            || env("SHIM_HISTORY_ENABLE", "0") != "1"
            || env("SHIM_HISTORY_PLACEMENT", "strict-local") != "strict-local"
            || std::env::var_os("SHIM_HISTORY_PEER_NODE").is_some()
            || std::env::var_os("SHIM_HISTORY_PEER_URL").is_some()
            || !dir.is_absolute()
            || !owner.starts_with("wgnew")
            || !tokmo_gateway::history::valid_node(&owner)
        {
            return Err("WG history requires unified strict-local history, an absolute new directory, wgnew owner, and no peer".into());
        }
        let d = Self { dir, owner };
        d.check()?;
        Ok(Some(d))
    }
    // Preflight is read-only; a pre-existing Python/other store is never opened by SQLite.
    fn check(&self) -> Result<(), Error> {
        match fs::symlink_metadata(&self.dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
            Ok(m)
                if m.is_dir()
                    && m.uid() == unsafe { libc::geteuid() }
                    && m.permissions().mode() & 0o077 == 0 =>
            {
                self.marker(false)?;
                Ok(())
            }
            _ => Err("unsafe WG history directory".into()),
        }
    }
    fn marker(&self, new: bool) -> Result<File, Error> {
        let mut f = OpenOptions::new()
            .read(true)
            .write(new)
            .create_new(new)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .mode(0o600)
            .open(self.dir.join(".wg-channel-history-v1"))
            .map_err(|_| "refusing an unmarked or unavailable WG history directory")?;
        let m = f.metadata()?;
        if !m.is_file()
            || m.uid() != unsafe { libc::geteuid() }
            || m.nlink() != 1
            || m.mode() & 0o077 != 0
        {
            return Err("unsafe WG history marker".into());
        }
        let expected = format!("wg-channel-history-v1:{}\n", self.owner);
        if new {
            f.write_all(expected.as_bytes())?;
            f.sync_all()?;
            File::open(&self.dir)?.sync_all()?;
        } else {
            let mut got = Vec::new();
            (&mut f).take(128).read_to_end(&mut got)?;
            if got != expected.as_bytes() {
                return Err("WG history owner/generation mismatch".into());
            }
        }
        Ok(f)
    }
    pub fn lock(&self) -> Result<File, Error> {
        let fresh = match fs::DirBuilder::new().mode(0o700).create(&self.dir) {
            Ok(()) => true,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                self.check()?;
                false
            }
            Err(e) => return Err(e.into()),
        };
        let marker = self.marker(fresh)?;
        FileExt::try_lock_exclusive(&marker).map_err(|_| "WG history writer already active")?;
        Ok(marker)
    }
}
