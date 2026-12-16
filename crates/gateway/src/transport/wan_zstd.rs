//! Inbound, single-frame JSON compression on authenticated backhaul requests.
//! Opt in at build time. No model, protocol, or upstream routing decisions here.
use super::{ApiError, Bytes, Reservation, Result, body_too_large, ingress};
use http::HeaderMap;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

const MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
const CHECK: &str = "x-tokmo-body-sha256";
static WIRE: AtomicU64 = AtomicU64::new(0);
static PLAIN: AtomicU64 = AtomicU64::new(0);
static DECODED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static ELAPSED_US: AtomicU64 = AtomicU64::new(0);

pub(super) fn observe_decode(elapsed: std::time::Duration) {
    ELAPSED_US.fetch_add(elapsed.as_micros() as u64, Relaxed);
}

pub(super) fn metrics() -> String {
    format!(
        "shim_wan_zstd_decoded_total {}\nshim_wan_zstd_invalid_total {}\n\
         shim_wan_zstd_wire_bytes_total {}\nshim_wan_zstd_decoded_bytes_total {}\n\
         shim_wan_zstd_decode_microseconds_total {}\n",
        DECODED.load(Relaxed),
        FAILED.load(Relaxed),
        WIRE.load(Relaxed),
        PLAIN.load(Relaxed),
        ELAPSED_US.load(Relaxed)
    )
}

fn invalid() -> ApiError {
    FAILED.fetch_add(1, Relaxed);
    ApiError::bad_request("invalid_zstd_request", None, "Invalid compressed request.")
}

fn one<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .and_then(|v| v.to_str().ok())
        .ok_or_else(invalid)?;
    if values.next().is_some() {
        return Err(invalid());
    }
    Ok(value)
}

pub(super) struct Frame {
    digest: [u8; 32],
    wire: usize,
}

pub(super) fn classify(
    h: &HeaderMap,
    peer: &str,
    caller: Option<&ingress::VerifiedCaller>,
    cap: usize,
) -> Result<Option<Frame>> {
    // Non-backhaul traffic keeps its previous handling. Never infer trust from XFF.
    if !caller.is_some_and(|c| {
        c.hk_https_backhaul()
            || (matches!(peer, "10.98.0.2" | "10.98.0.3")
                && c.listener == ingress::Listener::Plain
                && c.auth == "plain_source_compat")
    }) {
        return Ok(None);
    }
    if !(h.get_all("content-encoding").iter().any(|v| {
        v.to_str()
            .is_ok_and(|s| s.split(',').any(|e| e.trim().eq_ignore_ascii_case("zstd")))
    }) || h.contains_key(CHECK))
    {
        return Ok(None);
    }
    if !one(h, "content-encoding")?.eq_ignore_ascii_case("zstd")
        || !one(h, "content-type")?
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("application/json")
        || h.contains_key("transfer-encoding")
    {
        return Err(invalid());
    }
    let wire = one(h, "content-length")?
        .parse::<usize>()
        .map_err(|_| invalid())?;
    if wire == 0 || wire > cap {
        return Err(body_too_large());
    }
    let mut digest = [0; 32];
    hex::decode_to_slice(one(h, CHECK)?, &mut digest).map_err(|_| invalid())?;
    Ok(Some(Frame { digest, wire }))
}

// Link against the builder's static libzstd. No runtime library on the Shim hosts.
#[link(name = "zstd", kind = "static")]
unsafe extern "C" {
    fn ZSTD_getFrameContentSize(src: *const u8, len: usize) -> u64;
    fn ZSTD_findFrameCompressedSize(src: *const u8, len: usize) -> usize;
    fn ZSTD_decompress(dst: *mut u8, capacity: usize, src: *const u8, len: usize) -> usize;
}

impl Frame {
    // Read only the fixed-size frame header on the async executor. The full frame
    // scan, digest verification and decompression remain on the CPU pool.
    pub(super) fn expanded_bytes(&self, src: &[u8], cap: usize) -> Result<usize> {
        if src.len() != self.wire || !src.starts_with(&MAGIC) {
            return Err(invalid());
        }
        // SAFETY: the immutable slice covers src.len() initialized bytes.
        let size = unsafe { ZSTD_getFrameContentSize(src.as_ptr(), src.len()) };
        if size == 0 || size >= u64::MAX - 1 {
            return Err(invalid());
        }
        if size > cap.min(src.len().saturating_mul(64)) as u64 {
            return Err(body_too_large());
        }
        Ok(size as usize)
    }

    // Match uncompressed upload admission, including its bounded wait. Charge
    // both buffers before queueing CPU work or allocating the expanded body.
    pub(super) async fn reserve(
        &self,
        reservation: &mut Reservation,
        len: usize,
    ) -> Result<()> {
        let total = Self::charge(len).saturating_add(self.wire.saturating_mul(2));
        reservation.resize_wait(total).await
    }

    fn charge(len: usize) -> usize {
        len.saturating_mul(8).saturating_add(65536)
    }

    pub(super) fn unpack(
        self,
        src: Bytes,
        mut reservation: Reservation,
        len: usize,
    ) -> Result<(Bytes, Reservation)> {
        // SAFETY: read at most src.len() bytes. Reject trailing or joined frames.
        if unsafe { ZSTD_findFrameCompressedSize(src.as_ptr(), src.len()) } != src.len() {
            return Err(invalid());
        }
        let mut out = vec![0u8; len];
        // SAFETY: distinct live buffers with their actual lengths. Require exact output.
        let n = unsafe { ZSTD_decompress(out.as_mut_ptr(), out.len(), src.as_ptr(), src.len()) };
        if n != len || Sha256::digest(&out)[..] != self.digest {
            return Err(invalid());
        }
        drop(src);
        reservation.resize(Self::charge(len))?;
        WIRE.fetch_add(self.wire as u64, Relaxed);
        PLAIN.fetch_add(len as u64, Relaxed);
        DECODED.fetch_add(1, Relaxed);
        Ok((Bytes::from(out), reservation))
    }
}
