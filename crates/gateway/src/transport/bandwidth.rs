//! One shared budget across runtime threads, upload readers and media dispatches.
//! This bounds application payload consumption, with 8% wire-overhead headroom.
//! TCP receive buffers can contain bytes already on the NIC; this is not an ingress policer.
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::Mutex,
    time::{Instant, sleep_until},
};
const BURST: f64 = 256. * 1024.;
struct Bucket {
    tokens: f64,
    last: Instant,
}
pub struct Bandwidth {
    bucket: Mutex<Bucket>,
    bytes_per_second: f64,
    pub charged_bytes: AtomicU64,
    pub wait_us: AtomicU64,
    pub link_bits_per_second: u64,
}
impl Bandwidth {
    pub fn new(link_bits_per_second: u64) -> Arc<Self> {
        Arc::new(Self {
            bucket: Mutex::new(Bucket {
                tokens: BURST,
                last: Instant::now(),
            }),
            bytes_per_second: link_bits_per_second as f64 / 8. * 0.8 / 1.08,
            charged_bytes: AtomicU64::new(0),
            wait_us: AtomicU64::new(0),
            link_bits_per_second,
        })
    }
    pub fn payload_bytes_per_second(&self) -> f64 {
        self.bytes_per_second
    }
    pub async fn take(&self, mut bytes: usize) {
        while bytes > 0 {
            let size = bytes.min(16384);
            let started = Instant::now();
            // Refill after the actual wakeup: millisecond timer granularity must not
            // turn small chunks into a one-request-per-tick serialization bottleneck.
            let mut bucket = self.bucket.lock().await;
            loop {
                let now = Instant::now();
                bucket.tokens = (bucket.tokens
                    + now.duration_since(bucket.last).as_secs_f64() * self.bytes_per_second)
                    .min(BURST);
                bucket.last = now;
                if bucket.tokens >= size as f64 {
                    bucket.tokens -= size as f64;
                    break;
                }
                sleep_until(
                    now + Duration::from_secs_f64(
                        (size as f64 - bucket.tokens) / self.bytes_per_second,
                    ),
                )
                .await;
            }
            self.charged_bytes.fetch_add(size as u64, Ordering::Relaxed);
            self.wait_us
                .fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
            drop(bucket);
            bytes -= size;
        }
    }
}
