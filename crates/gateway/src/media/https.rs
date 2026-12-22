//! Bounded, public HTTPS media retrieval.
use super::{Result, alias, error};
use crate::error::ApiError;
use crate::transport::bandwidth::Bandwidth;
use http::{StatusCode, header};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::{
    net::{IpAddr, SocketAddr, ToSocketAddrs},
    sync::Arc,
    time::Duration,
};
use tokio::sync::Semaphore;
use url::{Host, Url};

pub(super) const MAX_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_VIDEO_BYTES: usize = 128 * 1024 * 1024;
pub(super) const VIDEO_SCRATCH: usize = 2 * MAX_VIDEO_BYTES + 4 * MAX_VIDEO_BYTES.div_ceil(3);
const MAX_REDIRECTS: usize = 2;
const DEADLINE: Duration = Duration::from_secs(8);
const PARALLEL_DOWNLOADS: usize = 8;
// Preserve three attempts and the 9 s connect budget. Move one second from
// the first IP to the last attempt so a slow TLS handshake can complete.
const IMAGE_CONNECT_SECONDS: [u64; 3] = [2, 3, 4];
pub(super) const MAX_IMAGES: usize = 8;
// Only one download is processed at a time per request. Cover the raw
// buffer's growth and the base64 input (also used for the worker upload).
pub(super) const REQUEST_SCRATCH: usize = 2 * MAX_BYTES + 4 * MAX_BYTES.div_ceil(3);

fn blocked(path: &str) -> crate::error::ApiError {
    error("media_url_not_supported", 400, path)
}

pub(super) fn target(raw: &str, from: Option<&Url>, path: &str) -> Result<Url> {
    let authority = raw.strip_prefix("//").or_else(|| {
        raw.get(..8)
            .filter(|prefix| prefix.eq_ignore_ascii_case("https://"))
            .map(|_| &raw[8..])
    });
    if raw.len() > 8192
        || raw
            .bytes()
            .any(|b| b.is_ascii_control() || matches!(b, b' ' | 0x5c))
        || (from.is_none() && authority.is_none())
        || authority.is_some_and(|a| {
            let a = a.split(['/', '?', '#']).next().unwrap();
            a.is_empty() || a.contains('@')
        })
    {
        return Err(blocked(path));
    }
    let url = from
        .map_or_else(|| Url::parse(raw), |base| base.join(raw))
        .map_err(|_| blocked(path))?;
    let Some(Host::Domain(host)) = url.host() else {
        return Err(blocked(path)); // IP literals can bypass the connector's DNS hook.
    };
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.as_str().len() > 8192
        || host.len() > 253
        || !host.contains('.')
        || host.split('.').any(|label| {
            label.is_empty()
                || label.len() > 63
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        || [".localhost", ".local", ".internal", ".home.arpa", ".onion"]
            .iter()
            .any(|suffix| host.ends_with(suffix))
    {
        return Err(blocked(path));
    }
    Ok(url)
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !matches!(
            ip.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
        ),
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            // Only global unicast. Exclude special assignments, documentation,
            // and 6to4; mapped IPv4, NAT64 well-known prefixes, ULA and link-local
            // are already outside this range.
            (0x2000..0x4000).contains(&a)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x01ff | 0x0db8) | (0x2002, _) | (0x3fff, 0..=0x0fff)
                )
        }
    }
}

fn validate_addresses(addresses: &[SocketAddr], path: &str) -> Result<()> {
    if addresses.is_empty() {
        return Err(error("media_url_fetch_failed", 502, path));
    }
    if addresses.iter().any(|addr| !public_ip(addr.ip())) {
        return Err(blocked(path));
    }
    Ok(())
}

struct PinnedDns(String, Vec<SocketAddr>);

impl Resolve for PinnedDns {
    fn resolve(&self, name: Name) -> Resolving {
        let result = if name.as_str() == self.0 {
            Ok(Box::new(self.1.clone().into_iter()) as Addrs)
        } else {
            Err(std::io::Error::other("unexpected DNS name").into())
        };
        Box::pin(std::future::ready(result))
    }
}

pub(super) struct Fetcher {
    denied: Vec<ipnet::IpNet>,
    downloads: Semaphore,
    dns: Arc<Semaphore>,
    pub(super) bandwidth: Option<Arc<Bandwidth>>,
    #[cfg(test)]
    fixture: Option<tests::Origin>,
}

impl Fetcher {
    pub(super) fn new() -> Self {
        Self {
            denied: Vec::new(),
            downloads: Semaphore::new(PARALLEL_DOWNLOADS),
            dns: Arc::new(Semaphore::new(PARALLEL_DOWNLOADS)),
            bandwidth: None,
            #[cfg(test)]
            fixture: None,
        }
    }

    pub(super) fn from_env() -> Result<Self> {
        let mut f = Self::new();
        if let Some(raw) = std::env::var_os("SHIM_MEDIA_REMOTE_DENY_CIDRS") {
            let invalid = || error("invalid_remote_deny_cidrs", 500, "SHIM_MEDIA_REMOTE_DENY_CIDRS");
            let raw = raw.to_str().ok_or_else(invalid)?;
            for net in raw.split(',') {
                f.denied.push(net.trim().parse().map_err(|_| invalid())?);
            }
        }
        Ok(f)
    }

    async fn resolve(&self, host: &str, path: &str) -> Result<Vec<SocketAddr>> {
        let permit = self
            .dns
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| error("media_url_busy", 503, path))?;
        // The absolute DNS name avoids search-domain expansion. getaddrinfo
        // itself cannot be cancelled; keep its slot until it has really exited.
        let host = format!("{host}.");
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            (host.as_str(), 443).to_socket_addrs().map(|a| a.collect())
        })
        .await
        .ok()
        .and_then(std::result::Result::ok)
        .ok_or_else(|| error("media_url_fetch_failed", 502, path))
    }

    #[cfg(test)]
    pub(super) async fn fetch(&self, url: Url, path: &str) -> Result<(String, Vec<u8>)> {
        self.fetch_kind(url, path, false).await
    }

    #[cfg(test)]
    pub(super) async fn fetch_kind(&self, url: Url, path: &str, video: bool) -> Result<(String, Vec<u8>)> {
        self.fetch_bounded(url, path, video, if video { MAX_VIDEO_BYTES } else { MAX_BYTES }).await
    }

    pub(super) async fn fetch_bounded(&self, url: Url, path: &str, video: bool, cap: usize) -> Result<(String, Vec<u8>)> {
        if cap == 0 { return Err(error("media_too_large", 413, path)); }
        let limits = (if video || cap > MAX_BYTES { Duration::from_secs(45) } else { DEADLINE }, cap);
        #[cfg(test)]
        let (deadline, max_bytes) = self
            .fixture
            .as_ref()
            .map_or(limits, |f| (f.deadline, f.max_bytes.min(cap)));
        #[cfg(not(test))]
        let (deadline, max_bytes) = limits;
        // Queueing, DNS, redirects, backoff and all attempts share one deadline.
        let mut phase = "waiting for a download slot";
        let start = tokio::time::Instant::now();
        let mut retry = Retry::default();
        let result = tokio::time::timeout(deadline, async {
            let _permit = self.downloads.acquire().await.map_err(|_| error("media_url_busy", 503, path))?;
            retry.queue = start.elapsed();
            loop {
                retry.transient = false;
                let result = self.download(url.clone(), path, max_bytes, video, &mut phase, &mut retry).await;
                if result.is_ok() || video || !retry.transient || retry.attempt + 1 >= IMAGE_CONNECT_SECONDS.len() {
                    return result;
                }
                retry.attempt += 1;
                phase = "waiting to retry the image download";
                let backoff = tokio::time::Instant::now();
                tokio::time::sleep(Duration::from_millis(50 * retry.attempt as u64)).await;
                retry.backoff += backoff.elapsed();
            }
        }).await;
        let result = result.unwrap_or_else(|_| Err(fetch_timeout(path, phase)));
        let elapsed = start.elapsed();
        if result.is_err() {
            let pending = elapsed.saturating_sub(retry.queue + retry.dns + retry.headers + retry.body + retry.backoff);
            match phase {
                "waiting for a download slot" => retry.queue += pending,
                "resolving the image host" => retry.dns += pending,
                "connecting or waiting for the image response headers" => retry.headers += pending,
                "reading the image response body" | "waiting for gateway media bandwidth" => retry.body += pending,
                _ => {}
            }
        }
        if result.is_err() || elapsed >= Duration::from_secs(1) {
            let _ = super::FETCH_REQUEST_ID.try_with(|rid| {
                eprintln!("[shim remote] request_id={rid} video={video} status={} attempts={} queue_ms={} dns_ms={} connect_headers_ms={} body_ms={} total_ms={} last_phase={phase}",
                    result.as_ref().err().map_or(200, |e| e.status), retry.started,
                    retry.queue.as_millis(), retry.dns.as_millis(), retry.headers.as_millis(),
                    retry.body.as_millis(), elapsed.as_millis());
            });
        }
        result.map_err(|mut e| {
            if video { e.message = e.message.replace("image", "video"); }
            e
        })
    }

    async fn download(
        &self,
        mut url: Url,
        path: &str,
        max_bytes: usize,
        video: bool,
        phase: &mut &'static str,
        retry: &mut Retry,
    ) -> Result<(String, Vec<u8>)> {
        retry.started += 1;
        for hop in 0..=MAX_REDIRECTS {
            *phase = "resolving the image host";
            let dns_start = tokio::time::Instant::now();
            let host = url.host_str().unwrap(); // target() validated this hop.
            let client = reqwest::Client::builder()
                .use_rustls_tls()
                .https_only(true)
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .referer(false)
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .no_zstd()
                .connect_timeout(Duration::from_secs(if video { 3 } else { IMAGE_CONNECT_SECONDS[retry.attempt] }))
                .pool_max_idle_per_host(0);
            // Only the checked addresses are given to the connector, while the
            // original hostname is still used for SNI, TLS verification and Host.
            #[cfg(test)]
            let client = if let Some(fixture) = &self.fixture {
                fixture.connect(client, host, path)?
            } else {
                self.pin(client, host, path, retry).await?
            };
            #[cfg(not(test))]
            let client = self.pin(client, host, path, retry).await?;
            retry.dns += dns_start.elapsed();
            let failed = || error("media_url_fetch_failed", 502, path);
            let transport = |e: reqwest::Error, step: &str, retry: &mut Retry| {
                retry.transient = true;
                if e.is_timeout() {
                    let phase = if e.is_connect() { "establishing the HTTPS connection to the image host" } else { step };
                    fetch_timeout(path, phase)
                } else {
                    failed()
                }
            };
            *phase = "connecting or waiting for the image response headers";
            let headers_start = tokio::time::Instant::now();
            let response = client
                .build()
                .map_err(|_| failed())?
                .get(url.clone())
                .header(header::ACCEPT_ENCODING, "identity")
                .send()
                .await;
            retry.headers += headers_start.elapsed();
            let mut response = response.map_err(|e| transport(e, phase, retry))?;

            let status = response.status();
            if matches!(
                status,
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            ) {
                if hop == MAX_REDIRECTS {
                    return Err(error("media_url_redirect_limit", 400, path));
                }
                let location =
                    one_header(response.headers(), header::LOCATION).ok_or_else(failed)?;
                url = target(location, Some(&url), path)?;
                continue;
            }
            if status != StatusCode::OK {
                retry.transient = matches!(status.as_u16(), 408 | 500 | 502 | 503 | 504)
                    && !response.headers().contains_key(header::RETRY_AFTER);
                // A private, expired or missing image is a bad request, not a
                // failure of the inference service. Never echo the URL or body.
                let cause = match status.as_u16() {
                    400 | 401 | 403 | 404 | 410 | 414 | 415 | 422 => {
                        error("media_url_fetch_failed", 400, path)
                    }
                    413 => error("media_too_large", 413, path),
                    _ => failed(),
                };
                return Err(ApiError {
                    message: format!(
                        "The image host returned HTTP {}; a direct image URL must return 200.",
                        status.as_u16()
                    ),
                    ..cause
                });
            }
            if response.headers().contains_key(header::CONTENT_ENCODING)
                && !one_header(response.headers(), header::CONTENT_ENCODING)
                    .is_some_and(|s| s.eq_ignore_ascii_case("identity"))
            {
                return Err(error("unsupported_media_encoding", 415, path));
            }
            let mime = one_header(response.headers(), header::CONTENT_TYPE)
                .map(|s| alias(s.split(';').next().unwrap().trim()))
                .filter(|mime| {
                    if video {
                        super::kimi_video_type(mime) || mime == super::OPAQUE_MEDIA
                    } else {
                        super::image_type(mime) || mime == super::OPAQUE_MEDIA
                    }
                })
                .ok_or_else(|| error("unsupported_media_type", 415, path))?;
            let too_large = || error("media_too_large", 413, path);
            if response
                .content_length()
                .is_some_and(|len| len > max_bytes as u64)
            {
                return Err(too_large());
            }
            let body_start = tokio::time::Instant::now();
            let mut bytes = Vec::new();
            loop {
                *phase = "reading the image response body";
                let Some(chunk) = response.chunk().await.map_err(|e| transport(e, phase, retry))? else { break };
                // Apply backpressure before retaining this chunk or polling the next.
                // Charge even a chunk that pushes the response over the size cap.
                if let Some(bandwidth) = &self.bandwidth {
                    *phase = "waiting for gateway media bandwidth";
                    bandwidth.take(chunk.len()).await;
                }
                if chunk.len() > max_bytes - bytes.len() {
                    return Err(too_large());
                }
                bytes.extend_from_slice(&chunk);
            }
            retry.body += body_start.elapsed();
            if video {
                // An opaque CDN label is accepted only for an ISO media container.
                // The isolated codec must decode and re-encode it before forwarding.
                let mime = if mime == super::OPAQUE_MEDIA && bytes.get(4..8) == Some(b"ftyp") {
                    "video/mp4".to_owned()
                } else { mime };
                if !super::kimi_video_type(&mime) || bytes.is_empty() {
                    return Err(error("invalid_media", 400, path));
                }
                return Ok((mime, bytes));
            }
            let mime = super::raster_mime(mime, &bytes);
            if !image_signature(&mime, &bytes) {
                return Err(ApiError::bad_request(
                    "invalid_media",
                    Some(path.into()),
                    "The URL did not return image data that matches the response Content-Type. Use a direct URL to a supported image.",
                ));
            }
            return Ok((mime, bytes));
        }
        unreachable!("redirect loop returns at its limit")
    }

    async fn pin(
        &self,
        client: reqwest::ClientBuilder,
        host: &str,
        path: &str,
        retry: &mut Retry,
    ) -> Result<reqwest::ClientBuilder> {
        let addresses = if let Some(previous) = retry.pinned.get(host) {
            previous.clone()
        } else {
            let addresses = self.resolve(host, path).await.inspect_err(|e| retry.transient = e.status == 502)?;
            if addresses.is_empty() { retry.transient = true; }
            validate_addresses(&addresses, path)?;
            if addresses.iter().any(|a| self.denied.iter().any(|net| net.contains(&a.ip()))) {
                return Err(blocked(path));
            }
            retry.pinned.insert(host.to_owned(), addresses.clone());
            addresses
        };
        let addresses = retry.rotate(addresses);
        Ok(client.dns_resolver(Arc::new(PinnedDns(host.to_owned(), addresses))))
    }
}

#[derive(Default)]
struct Retry {
    started: usize,
    queue: Duration,
    backoff: Duration,
    dns: Duration,
    headers: Duration,
    body: Duration,
    attempt: usize,
    transient: bool,
    // Only validated addresses, scoped to this fetch and hostname.
    pinned: std::collections::HashMap<String, Vec<SocketAddr>>,
}

impl Retry {
    fn rotate(&self, mut addresses: Vec<SocketAddr>) -> Vec<SocketAddr> {
        let offset = self.attempt % addresses.len();
        addresses.rotate_left(offset);
        addresses
    }
}

fn fetch_timeout(path: &str, phase: &str) -> ApiError {
    ApiError {
        message: format!("Remote image retrieval timed out while {phase}. Retry or provide the image inline."),
        ..error("media_url_timeout", 504, path)
    }
}

pub(super) fn image_signature(mime: &str, bytes: &[u8]) -> bool {
    match mime {
        "image/bmp" => bytes.starts_with(b"BM"),
        "image/tiff" => bytes.starts_with(b"II*\0") || bytes.starts_with(b"MM\0*"),
        "image/vnd.microsoft.icon" => bytes.starts_with(&[0,0,1,0]) && bytes.len() >= 6 && bytes[4..6] != [0,0],
        "image/heic" | "image/heif" | "image/avif" => {
            let Some(size) = bytes.get(..4).and_then(|b| <[u8; 4]>::try_from(b).ok()) else { return false };
            let end = u32::from_be_bytes(size) as usize;
            bytes.get(4..8) == Some(b"ftyp") && end >= 16 && end <= bytes.len() && end % 4 == 0 &&
                bytes[8..end].chunks_exact(4).enumerate().any(|(i, brand)| i != 1 && if mime == "image/avif" {
                    matches!(brand, b"avif" | b"avis")
                } else {
                    matches!(brand, b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1")
                })
        }
        "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "image/jpeg" => bytes.starts_with(b"\xff\xd8\xff"),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
        _ => false,
    }
}

use crate::protocol::headers::single as one_header;

#[cfg(test)]
mod tests;
