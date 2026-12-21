//! Upload memory admission has a short, bounded wait. A slow client owns only its bounded buffers.
use crate::error::ApiError;
use bytes::Bytes;
use serde_json::Value;
use std::{
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
pub struct Budget {
    limit: usize,
    used: AtomicUsize,
    waiters: tokio::sync::Semaphore,
    image_waiters: tokio::sync::Semaphore,
    freed: tokio::sync::Notify,
}
enum Admission {
    Upload,
    RemoteImage,
}
pub struct Reservation {
    budget: Arc<Budget>,
    size: usize,
    waited: std::time::Duration,
}
pub fn overloaded() -> ApiError {
    ApiError::new(
        503,
        "gateway_capacity_exceeded",
        "The gateway is at capacity; retry later.",
    )
}
impl Budget {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicUsize::new(0),
            waiters: tokio::sync::Semaphore::new(64),
            image_waiters: tokio::sync::Semaphore::new(16),
            freed: tokio::sync::Notify::new(),
        })
    }
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }
    pub fn reservation(self: &Arc<Self>) -> Reservation {
        Reservation {
            budget: self.clone(),
            size: 0,
            waited: std::time::Duration::ZERO,
        }
    }
}
impl Reservation {
    pub(crate) fn sibling(&self) -> Self {
        self.budget.reservation()
    }
    pub(crate) fn absorb(&mut self, mut other: Self) {
        assert!(Arc::ptr_eq(&self.budget, &other.budget));
        self.size += std::mem::take(&mut other.size);
    }
    pub(crate) fn grow(&mut self, extra: usize) -> Result<(), ApiError> {
        self.resize(self.size.checked_add(extra).ok_or_else(overloaded)?)
    }

    // Keep a quarter of the shared request budget out of speculative work.
    pub(crate) fn try_speculative(&self, bytes: usize) -> Option<Arc<Self>> {
        let budget = &self.budget;
        let cap = budget.limit - budget.limit / 4;
        budget.used.fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
            used.checked_add(bytes).filter(|&v| v <= cap)
        }).ok()?;
        Some(Arc::new(Self { budget: budget.clone(), size: bytes, waited: std::time::Duration::ZERO }))
    }

    // Move part of an existing charge to work that can outlive this request.
    pub(crate) fn split_off(&mut self, size: usize) -> Self {
        self.size -= size;
        Self {
            budget: self.budget.clone(),
            waited: self.waited,
            size,
        }
    }

    // One wait budget per upload, not per chunk. Never wait while holding a CPU slot.
    pub async fn resize_wait(&mut self, size: usize) -> Result<(), ApiError> {
        self.resize_bounded(size, Admission::Upload).await
    }

    // Called once, before the first download or worker permit. Keep image waiters
    // separate so a burst cannot consume all of the upload admission slots.
    pub(crate) async fn grow_remote_image(&mut self, extra: usize) -> Result<(), ApiError> {
        let size = self.size.checked_add(extra).ok_or_else(overloaded)?;
        self.resize_bounded(size, Admission::RemoteImage).await
    }

    async fn resize_bounded(&mut self, size: usize, kind: Admission) -> Result<(), ApiError> {
        let Err(error) = self.resize(size) else { return Ok(()); };
        let budget = self.budget.clone();
        let (limit, waiters) = match kind {
            Admission::Upload => (std::time::Duration::from_millis(250), &budget.waiters),
            Admission::RemoteImage => (std::time::Duration::from_secs(1), &budget.image_waiters),
        };
        let left = limit.saturating_sub(self.waited);
        if size > budget.limit || left.is_zero() { return Err(error); }
        let _permit = waiters.try_acquire().map_err(|_| overloaded())?;
        let start = tokio::time::Instant::now();
        loop {
            let signal = budget.freed.notified();
            if self.resize(size).is_ok() {
                self.waited += start.elapsed();
                return Ok(());
            }
            if start.elapsed() >= left
                || tokio::time::timeout_at(start + left, signal).await.is_err()
            {
                return Err(error);
            }
        }
    }
    pub fn resize(&mut self, size: usize) -> Result<(), ApiError> {
        if size > self.size {
            let extra = size - self.size;
            self.budget
                .used
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                    used.checked_add(extra).filter(|v| *v <= self.budget.limit)
                })
                .map_err(|_| overloaded())?;
        } else if size < self.size {
            self.budget
                .used
                .fetch_sub(self.size - size, Ordering::Release);
            self.budget.freed.notify_waiters();
        }
        self.size = size;
        Ok(())
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        if self.size != 0 {
            self.budget.used.fetch_sub(self.size, Ordering::Release);
            self.budget.freed.notify_waiters();
        }
    }
}

// Measure the exact JSON size, including escaping, without a payload buffer.
// Keep the preparation charge while both the Value and wire buffer are live.
pub(crate) fn serialize_request(
    body: Value,
    mut reservation: Reservation,
) -> Result<Bytes, ApiError> {
    let mut size = JsonSize(0);
    serde_json::to_writer(&mut size, &body).map_err(|_| ApiError::backend())?;
    let charge = size
        .0
        .checked_mul(2)
        .and_then(|n| n.checked_add(65536))
        .ok_or_else(overloaded)?;
    if charge > reservation.size {
        reservation.resize(charge)?;
    }
    let mut payload = Vec::with_capacity(size.0);
    serde_json::to_writer(&mut payload, &body).map_err(|_| ApiError::backend())?;
    drop(body);
    reservation.resize(charge)?;
    // Hyper may keep polling the upload or holding slices after response
    // headers arrive. The last owner of the wire buffer releases its charge.
    Ok(Bytes::from_owner(ReservedPayload {
        payload,
        _reservation: reservation,
    }))
}

pub(crate) struct JsonSize(pub(crate) usize);
impl Write for JsonSize {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_add(bytes.len())
            .ok_or_else(|| io::Error::other("JSON size overflow"))?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct ReservedPayload {
    payload: Vec<u8>,
    _reservation: Reservation,
}
impl AsRef<[u8]> for ReservedPayload {
    fn as_ref(&self) -> &[u8] {
        &self.payload
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn short_upload_pressure_recovers_and_wait_is_bounded() {
        let b = Budget::new(100);
        let mut held = b.reservation();
        held.resize(100).unwrap();
        let mut next = b.reservation();
        let (r, _) = tokio::join!(next.resize_wait(50), async {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            drop(held);
        });
        r.unwrap();
        assert_eq!(b.used(), 50);
        assert_eq!(
            b.reservation().resize_wait(100).await.unwrap_err().status,
            503
        );
        drop(next);
        assert_eq!(b.used(), 0);
    }

    #[tokio::test]
    async fn remote_image_wait_is_bounded_and_cancellation_releases_permits() {
        let b = Budget::new(100);
        let mut held = b.reservation();
        held.resize(90).unwrap();
        let mut next = b.reservation();
        next.resize(10).unwrap();
        let mut waiting = Box::pin(next.grow_remote_image(10));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        assert_eq!(b.image_waiters.available_permits(), 15);
        assert_eq!(b.waiters.available_permits(), 64);
        drop(waiting);
        assert_eq!(b.image_waiters.available_permits(), 16);
        assert_eq!(b.used(), 100);
        let all = b.image_waiters.try_acquire_many(16).unwrap();
        assert_eq!(next.grow_remote_image(1).await.unwrap_err().status, 503);
        drop(all);
        // Time spent waiting during upload counts against the same deadline.
        next.waited = std::time::Duration::from_millis(980);
        let err = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            next.grow_remote_image(10),
        ).await.unwrap().unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (503, "gateway_capacity_exceeded"));
        assert_eq!(b.image_waiters.available_permits(), 16);
        drop(held);
        next.grow_remote_image(90).await.unwrap();
        assert_eq!(b.used(), 100);
        drop(next);
        assert_eq!(b.used(), 0);
    }

    #[test]
    fn request_wire_size_is_admitted_before_allocation_and_held_by_the_bytes() {
        let body = json!({"messages":[{"content":"\"\\\n\u{0000}中".repeat(16 * 1024)}]});
        let expected = serde_json::to_vec(&body).unwrap();
        let charge = 2 * expected.len() + 65536;
        let budget = Budget::new(charge);
        let mut busy = budget.reservation();
        busy.resize(1).unwrap();
        let mut request = budget.reservation();
        request.resize(65536).unwrap();
        let err = serialize_request(body.clone(), request).unwrap_err();
        assert_eq!(
            (err.status, err.code.as_str()),
            (503, "gateway_capacity_exceeded")
        );
        assert_eq!(budget.used(), 1);
        drop(busy);

        let wire = serialize_request(body, budget.reservation()).unwrap();
        assert_eq!(wire.as_ref(), expected.as_slice());
        let slice = wire.slice(0..1);
        drop(wire);
        assert_eq!(budget.used(), charge);
        drop(slice);
        assert_eq!(budget.used(), 0);
    }
}
