use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
const BOUNDS: [u64; 12] = [
    100,
    500,
    1000,
    5000,
    10000,
    50000,
    100000,
    500000,
    1000000,
    5000000,
    30000000,
    u64::MAX,
];
const NAMES: [&str; 7] = [
    "read_body",
    "parse_queue",
    "prepare",
    "upstream_headers",
    "upstream_first_byte",
    "first_content",
    "total",
];
pub struct Metrics {
    counts: [[AtomicU64; 12]; 7],
    sum: [AtomicU64; 7],
    pub started: AtomicU64,
    pub done: AtomicU64,
    pub rejected: AtomicU64,
    pub cancelled: AtomicU64,
    pub failed: AtomicU64,
    pub input_bytes: AtomicU64,
    pub output_bytes: AtomicU64,
}
impl Default for Metrics {
    fn default() -> Self {
        Self {
            counts: std::array::from_fn(|_| std::array::from_fn(|_| AtomicU64::new(0))),
            sum: std::array::from_fn(|_| AtomicU64::new(0)),
            started: AtomicU64::new(0),
            done: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            cancelled: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            input_bytes: AtomicU64::new(0),
            output_bytes: AtomicU64::new(0),
        }
    }
}
impl Metrics {
    pub fn observe(&self, phase: usize, duration: Duration) {
        let us = duration.as_micros().min(u64::MAX as u128) as u64;
        let slot = BOUNDS.iter().position(|b| us <= *b).unwrap();
        self.counts[phase][slot].fetch_add(1, Ordering::Relaxed);
        self.sum[phase].fetch_add(us, Ordering::Relaxed);
    }
    pub fn render(&self) -> String {
        use std::fmt::Write;
        let mut text = String::new();
        for (key, value) in [
            ("requests_started", &self.started),
            ("requests_completed", &self.done),
            ("capacity_rejected", &self.rejected),
            ("requests_cancelled", &self.cancelled),
            ("requests_failed", &self.failed),
            ("input_bytes", &self.input_bytes),
            ("output_bytes", &self.output_bytes),
        ] {
            writeln!(
                &mut text,
                "shim_{key}_total {}",
                value.load(Ordering::Relaxed)
            )
            .unwrap();
        }
        for (phase, name) in NAMES.iter().enumerate() {
            let mut count = 0;
            for (slot, bound) in BOUNDS.iter().enumerate() {
                count += self.counts[phase][slot].load(Ordering::Relaxed);
                let le = if *bound == u64::MAX {
                    "+Inf".into()
                } else {
                    (*bound as f64 / 1e6).to_string()
                };
                writeln!(
                    &mut text,
                    "shim_phase_seconds_bucket{{phase=\"{name}\",le=\"{le}\"}} {count}"
                )
                .unwrap();
            }
            writeln!(&mut text,"shim_phase_seconds_sum{{phase=\"{name}\"}} {}\nshim_phase_seconds_count{{phase=\"{name}\"}} {count}",self.sum[phase].load(Ordering::Relaxed)as f64/1e6).unwrap();
        }
        text
    }
}
