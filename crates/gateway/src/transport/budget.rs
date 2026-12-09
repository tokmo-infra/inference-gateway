//! Aggregate memory admission has no hidden wait queue. A slow client owns only its bounded buffers.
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
}
pub struct Reservation {
    budget: Arc<Budget>,
    size: usize,
}
pub fn overloaded() -> ApiError {
    ApiError {
        status: 429,
        code: "gateway_capacity_exceeded".into(),
        message: "The gateway is at capacity; retry later.".into(),
        param: None,
    }
}
impl Budget {
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicUsize::new(0),
        })
    }
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }
    pub fn reservation(self: &Arc<Self>) -> Reservation {
        Reservation {
            budget: self.clone(),
            size: 0,
        }
    }
}
impl Reservation {
    pub(crate) fn grow(&mut self, extra: usize) -> Result<(), ApiError> {
        self.resize(self.size.checked_add(extra).ok_or_else(overloaded)?)
    }

    // Move part of an existing charge to work that can outlive this request.
    pub(crate) fn split_off(&mut self, size: usize) -> Self {
        self.size -= size;
        Self {
            budget: self.budget.clone(),
            size,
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
        } else {
            self.budget
                .used
                .fetch_sub(self.size - size, Ordering::AcqRel);
        }
        self.size = size;
        Ok(())
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.size, Ordering::AcqRel);
    }
}

// Measure the exact JSON size, including escaping, without a payload buffer.
// Keep the preparation charge while both the Value and wire buffer are live.
pub(crate) fn serialize_request(body: Value, mut reservation: Reservation) -> Result<Bytes, ApiError> {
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

struct JsonSize(usize);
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
            (429, "gateway_capacity_exceeded")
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
