//! Evidence for the opt-in legacy readiness surface, independent of model traffic.
use axum_server::tls_rustls::RustlsConfig;
use der::{
    Decode, Reader, SliceReader, Tag, TagNumber, Tagged,
    asn1::{AnyRef, GeneralizedTime, UtcTime},
};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use sha2::{Digest, Sha256};
use std::{
    io,
    path::Path,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tokmo_gateway::transport::{App, tls::ListenerCount};

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
#[derive(Debug, Clone)]
pub struct Leaf {
    before: u64,
    after: u64,
    fingerprint: String,
}
impl Leaf {
    fn parse(pem: &[u8]) -> Result<Self, super::Error> {
        let leaf = CertificateDer::from_pem_slice(pem).map_err(|_| "unreadable leaf PEM")?;
        // Rustls validates the chain/key pair. Read only the validity SEQUENCE of
        // the very same leaf bytes, with a length-checked DER reader (RFC 5280).
        let seq = |v: AnyRef| {
            if v.tag() == Tag::Sequence {
                Ok(())
            } else {
                Err("expected X.509 sequence")
            }
        };
        let cert = AnyRef::from_der(leaf.as_ref())?;
        seq(cert)?;
        let mut cert = SliceReader::new(cert.value())?;
        let tbs = AnyRef::decode(&mut cert)?;
        seq(tbs)?;
        let mut r = SliceReader::new(tbs.value())?;
        if r.peek_tag()?
            == (Tag::ContextSpecific {
                constructed: true,
                number: TagNumber::N0,
            })
        {
            AnyRef::decode(&mut r)?;
        }
        let serial = AnyRef::decode(&mut r)?;
        if serial.tag() != Tag::Integer {
            return Err("expected X.509 serial".into());
        }
        seq(AnyRef::decode(&mut r)?)?;
        seq(AnyRef::decode(&mut r)?)?;
        fn seconds(v: AnyRef) -> der::Result<u64> {
            Ok(match v.tag() {
                Tag::UtcTime => v.decode_as::<UtcTime>()?.to_unix_duration(),
                Tag::GeneralizedTime => v.decode_as::<GeneralizedTime>()?.to_unix_duration(),
                t => return Err(t.value_error()),
            }
            .as_secs())
        }
        let (before, after) = AnyRef::decode(&mut r)?
            .sequence(|r| Ok((seconds(AnyRef::decode(r)?)?, seconds(AnyRef::decode(r)?)?)))?;
        Ok(Self {
            before,
            after,
            fingerprint: hex::encode(Sha256::digest(leaf.as_ref())),
        })
    }
    fn usable(&self, now: u64) -> bool {
        self.before <= now.saturating_add(300) && now < self.after
    }
}
pub async fn load_files(
    cert: &Path,
    key: &Path,
    verify_dates: bool,
) -> Result<(RustlsConfig, Option<Leaf>), super::Error> {
    let pem = tokio::fs::read(cert).await?;
    let key = tokio::fs::read(key).await?;
    let leaf = if verify_dates {
        let v = Leaf::parse(&pem)?;
        if !v.usable(now()) {
            return Err(io::Error::other("TLS leaf is expired or not yet valid").into());
        }
        Some(v)
    } else {
        None
    };
    let config = RustlsConfig::from_pem(pem, key).await?;
    let mut inner = (*config.get_inner()).clone();
    inner.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok((RustlsConfig::from_config(Arc::new(inner)), leaf))
}
#[derive(Default)]
struct CertState {
    leaf: Option<Leaf>,
    loads: u64,
    errors: u64,
    pending: bool,
}
#[derive(Default)]
pub struct Health {
    cert: Mutex<CertState>,
    pub listening: ListenerCount,
}
impl Health {
    pub fn install(&self, leaf: Leaf, swap: impl FnOnce()) {
        let mut c = self.cert.lock().unwrap();
        swap();
        c.leaf = Some(leaf);
        c.loads += 1;
        c.pending = false;
    }
    pub fn reject(&self) {
        let mut c = self.cert.lock().unwrap();
        c.errors += 1;
        c.pending = true;
    }
    pub fn snapshot(&self, app: &App, expected: usize, closing: bool) -> serde_json::Value {
        let c = self.cert.lock().unwrap();
        let leaf = c.leaf.as_ref();
        let cert_ok = leaf.is_some_and(|l| l.usable(now()));
        let listening = self.listening.all_up(expected);
        let callers = app.callers.as_ref().map(|r| r.load().caller_count());
        let rules_ok = !app.rules.load().model_routes.is_empty();
        let mut why = vec![];
        if callers.is_none_or(|n| n == 0) {
            why.push("callers_unavailable")
        }
        if !rules_ok {
            why.push("rules_unavailable")
        }
        if leaf.is_none() {
            why.push("tls_cert_unavailable")
        } else if !cert_ok {
            why.push("tls_cert_expired_or_not_yet_valid")
        }
        if !listening {
            why.push("tls_not_listening")
        }
        if closing {
            why.push("stopping")
        }
        serde_json::json!({"ok":why.is_empty(),"why":why,"callers_ok":callers.is_some_and(|n|n>0),"callers_n":callers,"rules_ok":rules_ok,"tls":{"cert_ok":cert_ok,"not_after":leaf.map(|l|l.after),"sha256":leaf.map(|l|&l.fingerprint),"listening":listening,"reload_pending":c.pending,"loads":c.loads,"reload_errors":c.errors}})
    }
}
