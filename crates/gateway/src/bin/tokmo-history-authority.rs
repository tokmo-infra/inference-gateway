//! Service entrypoint for the local single-writer Responses history authority.
use std::{
    env,
    fs::OpenOptions,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::PathBuf,
    process::ExitCode,
};
use tokio::signal::unix::{SignalKind, signal};
use tokmo_gateway::history::DEFAULT_CAPACITY;
use tokmo_gateway::history::unix::{Authority, Config, Init};

type Error = Box<dyn std::error::Error + Send + Sync>;
const USAGE: &str = "usage: tokmo-history-authority {init|serve}\n\
  init   create a fresh history directory once; exit after durable initialization\n\
  serve  require an existing initialized directory; drain on SIGTERM or SIGINT\n\
  environment: SHIM_HISTORY_AUTHORITY_SOCKET, SHIM_HISTORY_DIR, SHIM_HISTORY_NODE,\n\
  SHIM_HISTORY_CLUSTER_KEY_FILE, SHIM_HISTORY_IDENTITY (default signed),\n\
  SHIM_HISTORY_IDENTITY_KEY_FILE (required for signed),\n\
  SHIM_HISTORY_AUTHORITY_CAPACITY_BYTES (optional, default 36 GiB)";

fn path(name: &str) -> Result<PathBuf, Error> {
    let path = PathBuf::from(env::var_os(name).ok_or_else(|| format!("missing {name}"))?);
    if !path.is_absolute() {
        return Err(format!("{name} must be absolute").into());
    }
    Ok(path)
}
fn key(name: &str) -> Result<Vec<u8>, Error> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path(name)?)
        .map_err(|e| format!("cannot open {name}: {e}"))?;
    let m = file.metadata()?;
    if !m.is_file()
        || m.nlink() != 1
        || m.mode() & 0o077 != 0
        || !(m.uid() == 0 || m.uid() == unsafe { libc::geteuid() })
    {
        return Err(format!(
            "{name} must be a private regular file owned by root or the service UID"
        )
        .into());
    }
    let mut bytes = Vec::new();
    file.take(4097).read_to_end(&mut bytes)?;
    if !(32..=4096).contains(&bytes.len()) {
        return Err(format!("invalid {name} size").into());
    }
    Ok(bytes)
}
fn config(init: Init) -> Result<Config, Error> {
    let identity_key = match env::var("SHIM_HISTORY_IDENTITY") {
        Ok(s) if s == "bearer" || s == "tenant-bearer" => None,
        Ok(s) if s == "signed" => Some(key("SHIM_HISTORY_IDENTITY_KEY_FILE")?),
        Err(env::VarError::NotPresent) => Some(key("SHIM_HISTORY_IDENTITY_KEY_FILE")?),
        _ => return Err("invalid SHIM_HISTORY_IDENTITY".into()),
    };
    let capacity = match env::var("SHIM_HISTORY_AUTHORITY_CAPACITY_BYTES") {
        Ok(s) => s
            .parse()
            .map_err(|_| "invalid SHIM_HISTORY_AUTHORITY_CAPACITY_BYTES")?,
        Err(env::VarError::NotPresent) => DEFAULT_CAPACITY,
        Err(e) => return Err(e.into()),
    };
    Ok(Config {
        socket: path("SHIM_HISTORY_AUTHORITY_SOCKET")?,
        directory: path("SHIM_HISTORY_DIR")?,
        owner: env::var("SHIM_HISTORY_NODE").map_err(|_| "missing or invalid SHIM_HISTORY_NODE")?,
        key: key("SHIM_HISTORY_CLUSTER_KEY_FILE")?,
        identity_key,
        capacity,
        init,
    })
}

async fn run() -> Result<(), Error> {
    let mode = env::args_os().nth(1);
    if env::args_os().count() != 2 {
        return Err(USAGE.into());
    }
    match mode.as_deref().and_then(|s| s.to_str()) {
        Some("--help" | "-h") => println!("{USAGE}"),
        Some("init") => Authority::initialize(config(Init::CreateNew)?).await?,
        Some("serve") => {
            let mut term = signal(SignalKind::terminate())?;
            let mut int = signal(SignalKind::interrupt())?;
            let authority = Authority::bind(config(Init::Existing)?).await?;
            authority
                .serve_until(async move {
                    tokio::select! { _ = term.recv() => (), _ = int.recv() => () }
                })
                .await?;
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tokmo-history-authority: {e}");
            ExitCode::FAILURE
        }
    }
}
