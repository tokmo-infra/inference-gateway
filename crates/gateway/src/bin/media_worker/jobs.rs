use super::*;
use std::process::Stdio;
use tokio::{io::AsyncReadExt, process::Command};

pub struct Output {
    pub mime: String,
    pub changed: bool,
    pub size: u64,
    pub stamp: Option<Stamp>,
    pub generation: Option<Generation>,
    pub served: AtomicBool,
}
impl Output {
    fn new(
        path: &Path,
        mime: String,
        changed: bool,
        size: u64,
        image: bool,
        generation: Option<Generation>,
    ) -> io::Result<Self> {
        let f = open_checked(path, size)?;
        let stamp = if image && !changed {
            Some(Stamp::read(&f, size)?)
        } else {
            None
        };
        Ok(Self {
            mime,
            changed,
            size,
            stamp,
            generation,
            served: AtomicBool::new(false),
        })
    }
    pub fn check(&self, file: &File) -> io::Result<()> {
        if let Some(stamp) = &self.stamp
            && &Stamp::read(file, self.size)? != stamp
        {
            return Err(io::Error::other("changed native image"));
        }
        Ok(())
    }
}
pub struct Job {
    pub id: String,
    pub ctx: Context,
    pub data: Upload,
    pub dir: Allocation,
    pub decode: u64,
    pub queued: Instant,
    pub started: OnceLock<Instant>,
    pub result: OnceLock<(Instant, Result<Output, Error>)>,
    pub done: Notify,
    issued: Mutex<Instant>,
    cancel: watch::Sender<bool>,
}
impl Job {
    pub fn retryable(&self) -> bool {
        matches!(
            self.result.get(),
            Some((_, Err(Error(429 | 502 | 503 | 504, _))))
        )
    }
    pub fn output(&self) -> Option<&Output> {
        self.result.get()?.1.as_ref().ok()
    }
    fn expired(&self) -> bool {
        self.result
            .get()
            .is_some_and(|(t, _)| t.elapsed() >= Duration::from_secs(60))
            || self.output().is_some_and(|o| {
                o.stamp.is_none() && o.generation.as_ref().is_some_and(Generation::expired)
            })
    }
    fn deadline(&self) -> Option<Instant> {
        self.ctx
            .queue_secs()
            .map(|n| self.queued + Duration::from_secs(n))
    }
    pub fn ack(&self) -> Response {
        *self.issued.lock().unwrap() = Instant::now();
        (StatusCode::ACCEPTED, Json(json!({"id":self.id}))).into_response()
    }
    pub fn file(&self, out: &Output) -> io::Result<File> {
        let f = open_checked(&self.dir.path.join("out"), out.size)?;
        out.check(&f)?;
        Ok(f)
    }
}
#[derive(Default)]
pub struct Pool {
    jobs: HashMap<String, Arc<Job>>,
    finished: std::collections::BTreeSet<(Instant, String)>,
    content: HashMap<String, String>,
    lookup: HashMap<String, String>,
    queue: VecDeque<Arc<Job>>,
    running: usize,
    peak: usize,
    peak_queue: usize,
    decode: u64,
    peak_decode: u64,
    counts: HashMap<&'static str, u64>,
}
impl Pool {
    pub fn count(&mut self, k: &'static str) {
        *self.counts.entry(k).or_default() += 1;
    }
    fn busy(&mut self, k: &'static str, kimi: bool) -> Error {
        self.count("busy");
        self.count(k);
        Error(if kimi { 429 } else { 503 }, "media_queue_full")
    }
    fn detach(&mut self, id: &str) -> Option<Arc<Job>> {
        let j = self.jobs.remove(id)?;
        if let Some((time, _)) = j.result.get() {
            self.finished.remove(&(*time, j.id.clone()));
        }
        for (map, key) in [(&mut self.lookup, &j.data.wire), (&mut self.content, &j.data.content)] {
            if map.get(key).is_some_and(|v| v == id) { map.remove(key); }
        }
        Some(j)
    }
    fn forget(&mut self, id: &str) {
        self.detach(id);
    }
    fn reap(&mut self) -> Vec<Arc<Job>> {
        let mut retired = Vec::new();
        while retired.len() < 32 && self.finished.first().is_some_and(|(t, _)| {
            t.elapsed() >= Duration::from_secs(60)
        }) {
            let (_, id) = self.finished.pop_first().unwrap();
            if let Some(job) = self.detach(&id) { retired.push(job); }
        }
        retired
    }
    pub fn find(&mut self, key: &str, lookup: bool) -> Option<Arc<Job>> {
        let id = if lookup { self.lookup.get(key)? } else { key };
        let j = self.jobs.get(id)?.clone();
        if j.expired() {
            self.forget(&j.id);
            None
        } else {
            Some(j)
        }
    }
    pub fn reuse(&mut self, data: &Upload) -> Option<Response> {
        let id = self.content.get(&data.content)?.clone();
        let j = self.find(&id, false)?;
        if j.retryable() {
            return None;
        }
        if let Some(out) = j.output()
            && j.file(out).is_err()
        {
            self.forget(&id);
            return None;
        }
        self.count("reused");
        Some(j.ack())
    }
    fn cold(&mut self, s: &Service, delta: u64) -> Option<Arc<Job>> {
        if s.spool.bytes.load(Relaxed) + delta <= s.limits.spool && self.jobs.len() < 2048 {
            return None;
        }
        let id = self.finished.iter().find_map(|(_, id)| {
            let j = self.jobs.get(id)?;
            (Arc::strong_count(j) == 1 && j.issued.lock().unwrap().elapsed() >= Duration::from_secs(2))
                .then(|| id.clone())
        })?;
        self.detach(&id)
    }
    fn room(&mut self, s: &Service, delta: u64, kimi: bool) -> Result<(), Error> {
        if s.spool.pending() != 0 {
            return Err(SPOOL);
        }
        if s.spool.bytes.load(Relaxed) + delta > s.limits.spool {
            return Err(self.busy("busy_spool", kimi));
        }
        if self.jobs.len() >= 2048 {
            return Err(self.busy("busy_jobs", kimi));
        }
        Ok(())
    }
    fn finish(&mut self, j: &Job, res: Result<Output, Error>) {
        let now = Instant::now();
        *j.issued.lock().unwrap() = now;
        self.count(match res {
            Ok(_) => "ok",
            Err(Error(429 | 503 | 504, _)) => "timeout",
            _ => "bad",
        });
        let failed_spool = matches!(&res, Err(Error(_, "media_spool_unavailable")));
        let _ = j.result.set((now, res));
        if failed_spool {
            self.forget(&j.id);
        } else {
            self.finished.insert((now, j.id.clone()));
        }
        j.done.notify_waiters();
    }
}

pub struct Service {
    pub limits: Limits,
    pub remote: bool,
    pub spool: Arc<Spool>,
    pub cache: Option<Arc<Cache>>,
    codec: PathBuf,
    pub pool: Mutex<Pool>,
    pub upload_bytes: AtomicU64,
    uploading: AtomicUsize,
    wake: Notify,
    saves: Arc<Semaphore>,
}
pub struct Admission<'a>(&'a Service);
impl Drop for Admission<'_> {
    fn drop(&mut self) {
        self.0.uploading.fetch_sub(1, Relaxed);
    }
}
impl Service {
    pub fn new(
        limits: Limits,
        path: PathBuf,
        codec: PathBuf,
        cfg: &Config,
        cache: Option<Arc<Cache>>,
    ) -> Self {
        let mut spool = Spool::default();
        spool.root = path;
        Self {
            limits,
            remote: cfg.remote,
            spool: Arc::new(spool),
            cache,
            codec,
            pool: Mutex::default(),
            upload_bytes: AtomicU64::new(0),
            uploading: AtomicUsize::new(0),
            wake: Notify::new(),
            saves: Arc::new(Semaphore::new(8)),
        }
    }
    pub fn clear(&self) {
        *self.pool.lock().unwrap() = Pool::default();
        self.spool.retry();
    }
    fn limit(&self, kimi: bool) -> usize {
        // Preserve the historical Kimi minimum while honoring a larger configured queue.
        let l = self.limits;
        l.workers + if kimi { l.queue.max(l.workers * 2) } else { l.queue }
    }
    pub fn admit(&self, ctx: &Context, n: u64) -> Result<(Admission<'_>, Allocation), Error> {
        let mut p = loop {
            let mut p = self.pool.lock().unwrap();
            if self.spool.pending() != 0 { return Err(SPOOL); }
            if self.uploading.load(Relaxed) + p.running + p.queue.len() >= self.limit(ctx.kimi()) {
                return Err(p.busy("busy_admission", ctx.kimi()));
            }
            let Some(cold) = p.cold(self, n) else { break p };
            drop(p);
            drop(cold);
        };
        p.room(self, n, ctx.kimi())?;
        let dir = self.spool.allocate(n)?;
        self.uploading.fetch_add(1, Relaxed);
        Ok((Admission(self), dir))
    }
    pub fn invalidate(&self, j: &Arc<Job>) {
        let mut p = self.pool.lock().unwrap();
        if p.jobs
            .get(&j.id)
            .is_some_and(|current| Arc::ptr_eq(current, j))
        {
            p.forget(&j.id)
        }
        if let Some(out) = j.output()
            && out.stamp.is_none()
            && let (Some(g), Some(c)) = (&out.generation, &self.cache)
        {
            c.invalidate(g);
        }
    }
    pub fn cancel(&self, j: &Job) {
        if j.result.get().is_none() {
            j.cancel.send_replace(true);
            self.wake.notify_one();
        }
    }

    pub fn submit(
        &self,
        ctx: Context,
        mut data: Upload,
        dir: Allocation,
        lease: Option<Lease>,
    ) -> Result<Response, Error> {
        let mut p = self.pool.lock().unwrap();
        let kimi = ctx.kimi();
        let mut lease = lease;
        // Dropping a detached job may unlink a directory. Recheck deduplication
        // and all reservations after yielding the pool to another submission.
        let (restored, decode) = loop {
            if let Some(r) = p.reuse(&data) { return Ok(r); }
            if !ctx.image()
                && let Some(old) = p.jobs.get(&data.content)
            {
                if Arc::strong_count(old) > 1 {
                    return Err(p.busy("busy_jobs", kimi));
                }
                p.forget(&data.content);
            }
            let src = dir.path.join("src");
            let out = dir.path.join("out");
            if let Some(l) = &lease
                && !l.generation.expired()
            {
                let size = if l.receipt { data.size } else { l.size };
                let delta = size.saturating_sub(dir.size());
                if let Some(cold) = p.cold(self, delta) {
                    drop(p);
                    drop(cold);
                    p = self.pool.lock().unwrap();
                    continue;
                }
                if p.room(self, delta, kimi).is_ok()
                    && fs::hard_link(if l.receipt { &src } else { &l.path }, &out).is_ok()
                {
                    fs::remove_file(&src)?;
                    dir.resize(size);
                    break (Some(Output::new(
                        &out,
                        l.mime.clone(),
                        l.changed,
                        size,
                        ctx.image(),
                        Some(l.generation.clone()),
                    )?), 0);
                }
                lease = None;
            }
            if p.running + p.queue.len() >= self.limit(kimi) {
                return Err(p.busy("busy_admission", kimi));
            }
            let (n, d) = ctx.budgets(&data, self.limits.decode, dir.size())?;
            let delta = n.saturating_sub(dir.size());
            if let Some(cold) = p.cold(self, delta) {
                drop(p);
                drop(cold);
                p = self.pool.lock().unwrap();
                continue;
            }
            p.room(self, delta, kimi)?;
            dir.resize(n);
            break (None, d);
        };
        data.discard_probe();
        let id = if ctx.image() {
            let mut bytes = [0; 32];
            ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes)
                .map_err(|_| STOP)?;
            hex::encode(bytes)
        } else {
            data.content.clone()
        };
        p.content.insert(data.content.clone(), id.clone());
        p.lookup.insert(data.wire.clone(), id.clone());
        let j = Arc::new(Job {
            id,
            ctx,
            data,
            dir,
            decode,
            queued: Instant::now(),
            started: OnceLock::new(),
            result: OnceLock::new(),
            issued: Mutex::new(Instant::now()),
            done: Notify::new(),
            cancel: watch::channel(false).0,
        });
        p.jobs.insert(j.id.clone(), j.clone());
        if let Some(out) = restored {
            p.count("reused");
            p.finish(&j, Ok(out));
        } else {
            p.count("accepted");
            p.queue.push_back(j.clone());
            p.peak_queue = p
                .peak_queue
                .max((p.running + p.queue.len()).saturating_sub(self.limits.workers));
            self.wake.notify_one();
        }
        Ok(j.ack())
    }
    pub fn health(&self) -> Value {
        let p = self.pool.lock().unwrap();
        let l = self.limits;
        let waiting = p
            .queue
            .iter()
            .filter(|j| j.decode > l.decode - p.decode)
            .count();
        let mut v = json!({
            "kind": l.kind, "workers": l.workers, "queue_limit": l.queue,
            "remote_images": self.remote && l.kind == "image",
            "cleanup_pending": self.spool.pending(), "running": p.running,
            "queued": (p.running + p.queue.len()).saturating_sub(l.workers),
            "uploading": self.uploading.load(Relaxed), "max_running": p.peak,
            "max_queued": p.peak_queue, "reserved_bytes": self.spool.bytes.load(Relaxed),
            "decode_reserved_bytes": p.decode, "max_decode_reserved_bytes": p.peak_decode,
            "decode_budget_bytes": l.decode, "waiting_for_decode_budget": waiting,
            "upload_bytes": self.upload_bytes.load(Relaxed)
        });
        for k in [
            "accepted",
            "reused",
            "lookup_hit",
            "lookup_miss",
            "ok",
            "converted",
            "bad",
            "timeout",
            "busy",
            "busy_admission",
            "busy_spool",
            "busy_jobs",
            "busy_queue_timeout",
        ] {
            v[k] = json!(p.counts.get(k).copied().unwrap_or_default());
        }
        if let Some(c) = &self.cache {
            c.health(&mut v)
        }
        v
    }
    fn schedule(
        self: &Arc<Self>,
        tasks: &mut JoinSet<()>,
        stop: &watch::Receiver<bool>,
    ) -> Instant {
        let mut p = self.pool.lock().unwrap();
        let mut wake = Instant::now() + Duration::from_secs(1);
        let mut i = 0;
        while i < p.queue.len() {
            let j = &p.queue[i];
            let deadline = j.deadline();
            let cancelled = *j.cancel.borrow() || *stop.borrow();
            if cancelled || deadline.is_some_and(|t| t <= Instant::now()) {
                let j = p.queue.remove(i).unwrap();
                let error = if cancelled {
                    STOP
                } else {
                    if j.ctx.kimi() {
                        p.count("busy");
                        p.count("busy_queue_timeout");
                    }
                    Error(if j.ctx.kimi() { 429 } else { 503 }, "media_queue_timeout")
                };
                let service = self.clone();
                tasks.spawn_blocking(move || {
                    let e = j.dir.settle(false).err().map_or(error, |_| SPOOL);
                    service.pool.lock().unwrap().finish(&j, Err(e));
                });
                continue;
            }
            if p.running >= self.limits.workers || p.decode + j.decode > self.limits.decode {
                if let Some(t) = deadline {
                    wake = wake.min(t)
                }
                i += 1;
                continue;
            }
            let j = p.queue.remove(i).unwrap();
            p.running += 1;
            p.decode += j.decode;
            p.peak = p.peak.max(p.running);
            p.peak_decode = p.peak_decode.max(p.decode);
            let _ = j.started.set(Instant::now());
            let s = self.clone();
            let rx = stop.clone();
            tasks.spawn(async move {
                let res = convert(&s.codec, &j, rx).await;
                s.complete(j, res);
            });
        }
        wake
    }
    pub async fn dispatch(self: Arc<Self>, mut stop: watch::Receiver<bool>) {
        let mut tasks = JoinSet::new();
        let mut sweep = tokio::time::interval(Duration::from_millis(250));
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let wake = self.schedule(&mut tasks, &stop);
            if *stop.borrow() {
                self.schedule(&mut tasks, &stop);
                break;
            }
            tokio::select! {
                _ = self.wake.notified() => {},
                _ = stop.changed() => {},
                _ = tokio::time::sleep_until(wake.into()) => {},
                _ = sweep.tick() => {
                    let retired = self.pool.lock().unwrap().reap();
                    if !retired.is_empty() || self.spool.pending() != 0 {
                        let spool = self.spool.clone();
                        tasks.spawn_blocking(move || {
                            spool.retry();
                            drop(retired);
                        });
                    }
                },
                Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
            }
        }
        while tasks.join_next().await.is_some() {}
        let _permits = self.saves.acquire_many(8).await;
    }
    fn complete(&self, j: Arc<Job>, result: Result<(String, bool), Error>) {
        let result = (|| {
            let size = j.dir.settle(result.is_ok())?;
            let (mime, changed) = result?;
            let native = j.ctx.image() && !changed;
            let generation = self
                .cache
                .as_ref()
                .map(|c| c.generation(&j.data.wire, native));
            let out = Output::new(
                &j.dir.path.join("out"),
                mime,
                changed,
                size,
                j.ctx.image(),
                generation,
            )?;
            Ok(out)
        })();
        let mut p = self.pool.lock().unwrap();
        p.running -= 1;
        p.decode -= j.decode;
        if let Ok(out) = &result {
            if out.changed {
                p.count("converted")
            }
            if let Some(c) = &self.cache {
                if let Ok(permit) = self.saves.clone().try_acquire_owned() {
                    c.publish(j.clone(), out, permit)
                } else {
                    c.count("disk_cache_skipped")
                }
            }
        }
        p.finish(&j, result);
    }
}

async fn convert(
    codec: &Path,
    j: &Job,
    mut stop: watch::Receiver<bool>,
) -> Result<(String, bool), Error> {
    let mut cancel = j.cancel.subscribe();
    if *stop.borrow() || *cancel.borrow() {
        return Err(STOP);
    }
    let dir = &j.dir.path;
    let mut cmd = Command::new(codec);
    cmd.arg(j.ctx.kind)
        .arg(&j.ctx.mime)
        .arg(dir.join("src"))
        .arg(dir.join("out"))
        .arg(dir.join("scratch"))
        .arg("--profile")
        .arg(&j.ctx.profile);
    if j.ctx.remote() {
        cmd.arg("--reserved-pixels")
            .arg(((j.decode - 64 * MIB) / 16).to_string());
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    // Isolate descendants (including ffmpeg). Reap before releasing the allocation.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    let mut child = cmd.spawn().map_err(|_| FAILED)?;
    let pid = child.id().unwrap() as i32;
    let mut stdout = child.stdout.take().unwrap().take(16385);
    let mut buf = Vec::new();
    let run = async {
        stdout.read_to_end(&mut buf).await.map_err(|_| FAILED)?;
        if buf.len() > 16384 {
            return Err(FAILED);
        }
        if !child.wait().await.map_err(|_| FAILED)?.success() {
            return Err(FAILED);
        }
        Ok(())
    };
    let res = tokio::select! {
        r = timeout(Duration::from_secs(j.ctx.process_secs()), run) => r.unwrap_or(Err(TIMEOUT)),
        _ = stop.changed() => Err(STOP),
        _ = cancel.changed() => Err(STOP),
    };
    if child.id().is_some() {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
        }
        let _ = child.wait().await;
    }
    res?;
    let val: Value = serde_json::from_slice(&buf).map_err(|_| FAILED)?;
    if let (Some(m), Some(changed)) = (val["mime"].as_str(), val["changed"].as_bool()) {
        if !m.is_empty()
            && http::HeaderValue::from_str(m).is_ok()
            && dir.join("out").is_file()
            && (changed || m == j.ctx.mime && !j.ctx.remote())
        {
            return Ok((m.into(), changed));
        }
        return Err(FAILED);
    }
    let code = val["error"].as_str().unwrap_or_default();
    if code == TIMEOUT.1 {
        return Err(TIMEOUT);
    }
    for k in [
        "invalid_media",
        "media_is_animated",
        "unsupported_animation",
        "media_too_large",
        "unsupported_media_type",
        "invalid_or_oversized_video",
    ] {
        if code == k {
            return Err(Error(400, k));
        }
    }
    Err(FAILED)
}
