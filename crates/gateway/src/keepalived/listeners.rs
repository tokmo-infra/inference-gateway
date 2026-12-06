//! Read only Linux's listener tables. Never bind a business port to test eligibility.
use std::{
    io::{self, BufRead},
    net::{IpAddr, SocketAddr},
};

fn conflict(table: impl BufRead, wanted: &[SocketAddr]) -> io::Result<Option<SocketAddr>> {
    for line in table.lines().skip(1) {
        let line = line?;
        let mut fields = line.split_whitespace();
        let local = fields.nth(1);
        if fields.nth(1) != Some("0A") {
            continue;
        }
        let invalid = || io::Error::other("invalid Linux TCP listener row");
        let (hex, port) = local.and_then(|s| s.split_once(':')).ok_or_else(invalid)?;
        let port = u16::from_str_radix(port, 16).map_err(|_| invalid())?;
        if !wanted.iter().any(|w| w.port() == port) {
            continue;
        }
        let mut bytes = Vec::new();
        for word in hex.as_bytes().chunks_exact(8) {
            let word = std::str::from_utf8(word).map_err(|_| invalid())?;
            bytes.extend(
                u32::from_str_radix(word, 16)
                    .map_err(|_| invalid())?
                    .to_ne_bytes(),
            );
        }
        let ip: IpAddr = match hex.len() {
            8 => <[u8; 4]>::try_from(bytes).map_err(|_| invalid())?.into(),
            32 => <[u8; 16]>::try_from(bytes).map_err(|_| invalid())?.into(),
            _ => return Err(invalid()),
        };
        if wanted.iter().any(|w| {
            w.port() == port
                && (w.ip() == ip.to_canonical()
                    || (ip.is_unspecified() && (ip.is_ipv6() || w.is_ipv4())))
        }) {
            return Ok(Some(SocketAddr::new(ip, port)));
        }
    }
    Ok(None)
}

#[cfg(target_os = "linux")]
pub(super) async fn available(wanted: Vec<SocketAddr>) -> Result<(), crate::Error> {
    tokio::task::spawn_blocking(move || -> io::Result<()> {
        for p in ["/proc/self/net/tcp", "/proc/self/net/tcp6"] {
            let f = match std::fs::File::open(p) {
                Err(e)
                    if p.ends_with("tcp6")
                        && e.kind() == io::ErrorKind::NotFound
                        && wanted.iter().all(SocketAddr::is_ipv4) =>
                {
                    continue;
                }
                other => other?,
            };
            if let Some(addr) = conflict(io::BufReader::new(f), &wanted)? {
                return Err(io::Error::other(format!(
                    "standby port occupied by TCP listener {addr}"
                )));
            }
        }
        Ok(())
    })
    .await??;
    Ok(())
}

#[cfg(test)]
#[test]
fn occupied_and_closed_ports_are_distinguished() {
    let row = |status| format!("header\n0: 00000000:1F90 00000000:0000 {status}\n");
    let wanted = ["127.0.0.1:8080".parse().unwrap()];
    assert!(conflict(row("0A").as_bytes(), &wanted).unwrap().is_some());
    assert!(conflict(row("06").as_bytes(), &wanted).unwrap().is_none());
    assert!(
        conflict(row("0A").as_bytes(), &["127.0.0.1:18443".parse().unwrap()])
            .unwrap()
            .is_none()
    );
}
