//! Aggregate memory admission has no hidden wait queue. A slow client owns only its bounded buffers.
use crate::error::ApiError;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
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
