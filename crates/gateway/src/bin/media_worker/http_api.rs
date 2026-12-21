use super::*;
use hyper::{Request, body::Incoming};
use std::convert::Infallible;

pub async fn handle(
    pools: [Arc<Service>; 2],
    req: Request<Incoming>,
) -> Result<Response, Infallible> {
    Ok(route(pools, req)
        .await
        .unwrap_or_else(IntoResponse::into_response))
}
async fn route(pools: [Arc<Service>; 2], req: Request<Incoming>) -> Result<Response, Error> {
    let (parts, body) = req.into_parts();
    let h = &parts.headers;
    let path: Vec<_> = parts.uri.path().split('/').skip(1).collect();
    let s = match path.first() {
        Some(&"image") => &pools[0],
        Some(&"video") => &pools[1],
        _ => return Err(MISS),
    };
    let flag = |name: &str| {
        url::form_urlencoded::parse(parts.uri.query().unwrap_or_default().as_bytes())
            .any(|(k, v)| k == name && v == "1")
    };
    let skip = flag("skip_unchanged");
    let wait = flag("wait");
    match (parts.method.as_str(), path.as_slice()) {
        ("GET", [kind, "health"]) => Ok((
            [
                ("x-media-remote-images", bit(s.remote && *kind == "image")),
                ("x-media-remote-videos", bit(s.remote && *kind == "video")),
            ],
            Json(s.health()),
        )
            .into_response()),
        ("POST", [_, "v1", "jobs"]) => post(s, h, Body::new(body)).await,
        (method @ ("GET" | "DELETE"), [_, "v1", "jobs", key]) if valid_key(key) => {
            let job = s.pool.lock().unwrap().find(key, false).ok_or(MISS)?;
            if !same(&job.ctx.scope, header(h, "x-media-scope", "")) {
                return Err(MISS);
            }
            if method == "DELETE" {
                s.cancel(&job);
                return Ok(StatusCode::NO_CONTENT.into_response());
            }
            result(s, job, wait, skip, false).await
        }
        ("GET", [_, "v1", "lookup", key]) if valid_key(key) => {
            let ctx = Context::parse(s, h, true)?;
            let job = s.pool.lock().unwrap().find(key, true).filter(|j| {
                !j.retryable()
                    && j.ctx == ctx
                    && !(s.cache.is_some() && j.output().is_some_and(|o| o.stamp.is_some()))
            });
            let reply = if let Some(j) = job {
                result(s, j, wait, skip, true).await
            } else if let Some(c) = &s.cache
                && let Some(lease) = c.get(key, &ctx, skip, None).await
            {
                cached(c, lease, skip)
            } else {
                Err(MISS)
            };
            let mut p = s.pool.lock().unwrap();
            if matches!(reply, Err(Error(404, _))) {
                p.count("lookup_miss")
            } else {
                p.count("lookup_hit");
                p.count("reused")
            }
            reply
        }
        _ => Err(MISS),
    }
}
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |x, (a, b)| x | (a ^ b)) == 0
}
fn bit(v: bool) -> &'static str {
    if v { "1" } else { "0" }
}
async fn post(s: &Arc<Service>, h: &HeaderMap, body: Body) -> Result<Response, Error> {
    let ctx = Context::parse(s, h, false)?;
    let len = h.get("content-length").map(|v| {
        v.to_str()
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    });
    let limit = len.unwrap_or_else(|| ctx.input());
    if limit == 0 || limit > ctx.input() {
        return Err(LARGE);
    }
    let expected = header(h, "x-media-key", "");
    let bad = Error(400, "invalid_media_digest");
    if h.contains_key("x-media-key") && !valid_key(expected) {
        return Err(bad);
    }
    let (_guard, dir) = s.admit(&ctx, ctx.reservation(limit))?;
    let secs = if ctx.kimi() || ctx.ds() {
        ctx.process_secs()
    } else {
        8
    };
    let data = timeout(
        Duration::from_secs(secs),
        policy::upload(s, &ctx, body, &dir.path.join("src"), limit, len.is_some()),
    )
    .await
    .map_err(|_| Error(408, "media_upload_timeout"))??;
    if !expected.is_empty() && !same(&data.wire, expected) {
        return Err(bad);
    }
    if let Some(r) = s.pool.lock().unwrap().reuse(&data) {
        return Ok(r);
    }
    let lease = if let Some(c) = &s.cache {
        c.get(
            &data.wire,
            &ctx,
            ctx.image(),
            Some((&data.digest, data.size)),
        )
        .await
    } else {
        None
    };
    s.submit(ctx, data, dir, lease)
}
fn unchanged(mime: &str) -> Response {
    (StatusCode::NO_CONTENT, [("x-media-type", mime)]).into_response()
}
async fn result(
    s: &Arc<Service>,
    j: Arc<Job>,
    wait: bool,
    skip: bool,
    reuse: bool,
) -> Result<Response, Error> {
    let notified = j.done.notified();
    if wait && j.result.get().is_none() {
        if j.ctx.kimi() {
            notified.await
        } else {
            let secs = j.ctx.queue_secs().unwrap() + j.ctx.process_secs();
            let _ = timeout(Duration::from_millis(secs * 1000 + 300), notified).await;
        }
    }
    let Some((finished, res)) = j.result.get() else {
        return Ok((StatusCode::ACCEPTED, Json(json!({"state":"working"}))).into_response());
    };
    let out = res.as_ref().map_err(|e| *e)?;
    let file = j.file(out).map_err(|_| {
        s.invalidate(&j);
        MISS
    })?;
    let reply = if skip && !out.changed {
        unchanged(&out.mime)
    } else {
        let (queue, convert) = j.started.get().map_or((0., 0.), |t| {
            (
                (*t - j.queued).as_secs_f64() * 1000.,
                (*finished - *t).as_secs_f64() * 1000.,
            )
        });
        let mut r = stream(
            file,
            Vec::new(),
            out.size,
            &out.mime,
            out.changed,
            Reader::Job(s.clone(), j.clone()),
        );
        for (k, v) in [("x-media-queue-ms", queue), ("x-media-convert-ms", convert)] {
            r.headers_mut()
                .insert(k, format!("{v:.3}").parse().unwrap());
        }
        r
    };
    if let (Some(c), Some(g)) = (&s.cache, &out.generation)
        && (out.served.swap(true, Relaxed) || reuse)
    {
        c.touch(g);
    }
    Ok(reply)
}
fn cached(cache: &Arc<Cache>, mut l: Lease, skip: bool) -> Result<Response, Error> {
    if skip && !l.changed {
        return Ok(unchanged(&l.mime));
    }
    if l.receipt {
        return Err(MISS);
    }
    let file = l.file.take().ok_or(MISS)?;
    let mime = l.mime.clone();
    Ok(stream(
        file,
        std::mem::take(&mut l.first),
        l.size,
        &mime,
        l.changed,
        Reader::Cache(cache.clone(), l),
    ))
}
enum Reader {
    Job(Arc<Service>, Arc<Job>),
    Cache(Arc<Cache>, Lease),
}
impl Reader {
    fn invalidate(&self) {
        match self {
            Self::Job(s, j) => s.invalidate(j),
            Self::Cache(c, l) => c.invalidate(&l.generation),
        }
    }
    fn check(&self, f: &File) -> io::Result<()> {
        if let Self::Job(_, j) = self {
            j.output().unwrap().check(f)?;
        }
        Ok(())
    }
}
fn stream(
    file: File,
    first: Vec<u8>,
    size: u64,
    mime: &str,
    changed: bool,
    reader: Reader,
) -> Response {
    let body = async_stream::try_stream! {
        let mut remaining = size - first.len() as u64;
        let file = Arc::new(file);
        if !first.is_empty() { yield bytes::Bytes::from(first); }
        while remaining != 0 {
            let n = remaining.min(65536) as usize;
            let offset = size - remaining;
            let f = file.clone();
            let read = tokio::task::spawn_blocking(move || {
                let mut buf = vec![0; n];
                f.read_exact_at(&mut buf, offset)?;
                Ok::<_, io::Error>(buf)
            }).await.map_err(io::Error::other)?;
            remaining -= n as u64;
            // A short read after headers must fail the stream and retire this generation.
            let buf = read.and_then(|buf| {
                if remaining == 0 { reader.check(&file)?; }
                Ok(buf)
            }).inspect_err(|_| reader.invalidate())?;
            yield bytes::Bytes::from(buf);
        }
    };
    fn typed(
        s: impl futures_util::Stream<Item = io::Result<bytes::Bytes>> + Send + 'static,
    ) -> Body {
        Body::from_stream(s)
    }
    Response::builder()
        .header("content-type", mime)
        .header("content-length", size)
        .header("x-media-changed", bit(changed))
        .body(typed(body))
        .unwrap()
}
