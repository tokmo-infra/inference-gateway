//! One ordered window for all Worker-managed inline images. No task is
//! detached. Dropping the request drops pending I/O and speculative leases.
use super::*;
use futures_util::{FutureExt, StreamExt, future::BoxFuture, stream::FuturesOrdered};
use std::{
    collections::VecDeque,
    future::Future,
    sync::atomic::{AtomicUsize, Ordering},
};

type Converted = Result<(String, String, bool, Option<Reservation>)>;
type Saved = (Converted, Arc<Reservation>);

// At most three quarters of the configured workers may be borrowed for
// lookahead. The existing admission gate also counts primary and queued work.
struct Pool {
    active: AtomicUsize,
    extra: Semaphore,
    capacity: usize,
}
impl Pool {
    const fn new(capacity: usize) -> Self {
        Self {
            active: AtomicUsize::new(0),
            extra: Semaphore::const_new(capacity * 3 / 4),
            capacity,
        }
    }
}
static SMALL: Pool = Pool::new(16);
static LARGE: Pool = Pool::new(64);

struct Active(&'static Pool);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) struct Window<'a> {
    adapter: &'a Adapter,
    scope: &'a str,
    active: Option<Active>,
    pending: FuturesOrdered<BoxFuture<'a, Saved>>,
    ready: VecDeque<Saved>,
    throttled: bool,
    prepaid: bool,
    width: usize,
    first: bool,
}

impl<'a> Window<'a> {
    pub(super) fn new(
        adapter: &'a Adapter,
        scope: &'a str,
        multiple: bool,
        unified: bool,
        scratch: bool,
    ) -> Self {
        let pool = if adapter.expanded { &LARGE } else { &SMALL };
        Self {
            adapter,
            scope,
            active: multiple.then(|| {
                pool.active.fetch_add(1, Ordering::Relaxed);
                Active(pool)
            }),
            pending: FuturesOrdered::new(),
            ready: VecDeque::new(),
            throttled: false,
            prepaid: !unified && scratch,
            width: if unified {
                adapter.image_window
            } else {
                adapter.image_window.min(2)
            },
            first: true,
        }
    }

    fn fill(
        &mut self,
        tail: &[Candidate],
        body: &Value,
        profile: &'a ImageRoute,
        bounded: bool,
        reservation: &mut Reservation,
    ) {
        let Some(Active(pool)) = &self.active else {
            return;
        };
        if self.throttled {
            return;
        }
        let adapter = self.adapter;
        // Start at the shared limit while simultaneous arrivals register.
        // The isolated cap and the fair share are always hard upper bounds.
        let active = pool.active.load(Ordering::Relaxed).max(1);
        let fair = (pool.capacity * 3 / 4) / active;
        let shared = self.first || active > 1;
        self.first = false;
        let width = if shared {
            self.width.min(adapter.shared_image_window)
        } else {
            self.width
        };
        let limit = fair.min(width - 1);
        let outstanding = self.pending.len() + self.ready.len();
        // When a speculative job becomes the head it already holds a permit.
        let ahead = outstanding.saturating_sub(1);
        let idle = adapter
            .tokens
            .available_permits()
            .saturating_sub(adapter.image_backlog + pool.capacity / 4 + 1);
        let add = limit.saturating_sub(ahead).min(idle);
        for next in tail.iter().skip(ahead).take(add) {
            // Never cross a URL, video or profile boundary.
            if next.kind != "image" || next.download.is_some() {
                break;
            }
            let Ok(permit) = pool.extra.try_acquire() else {
                break;
            };
            let source = next.url(body);
            let scratch = if next.bounded_image_result(bounded) {
                DEEPSEEK_RESULT_SCRATCH
            } else {
                OTHER_RESULT_SCRATCH
            };
            // The legacy path prepays two wire buffers per result. One can
            // hold the snapshot until the upload completes. With unified
            // limits charge both copies and leave headroom for primary work.
            let credit = if !self.prepaid {
                0
            } else if bounded {
                DEEPSEEK_IMAGE_WIRE
            } else {
                OTHER_RESULT_WIRE
            };
            let Some(charge) = (source.len() - next.offset)
                .checked_add(scratch)
                .and_then(|n| n.checked_add(source.len().saturating_sub(credit)))
            else {
                break;
            };
            let mut lease = if self.prepaid {
                if reservation.grow(charge).is_err() {
                    break;
                }
                Arc::new(reservation.split_off(charge))
            } else {
                let Some(r) = reservation.try_speculative(charge) else {
                    break;
                };
                r
            };
            let input = source.to_owned();
            let (mime, path) = (next.mime.clone(), next.slot.location.clone());
            let (offset, bare, scope) = (next.offset, next.bare, self.scope);
            self.pending.push_back(
                async move {
                    let result = adapter
                        .convert(
                            "image",
                            &mime,
                            &input,
                            offset,
                            scope,
                            &path,
                            profile.select(&mime, &input[offset..]),
                            bare,
                            Some(&lease),
                            None,
                        )
                        .await;
                    drop(input);
                    drop(permit);
                    // Ordered results can wait behind a slow earlier image. Retain
                    // only the actual output charge once all blocking work is done.
                    let used = result.as_ref().map_or(0, |(_, data, _, _)| data.capacity());
                    if used <= charge
                        && let Some(r) = Arc::get_mut(&mut lease)
                    {
                        r.resize(used).expect("shrinking a reservation cannot fail");
                    }
                    (result, lease)
                }
                .boxed(),
            );
        }
    }

    pub(super) async fn next(
        &mut self,
        primary: impl Future<Output = Converted>,
        tail: &[Candidate],
        body: &Value,
        profile: &'a ImageRoute,
        bounded: bool,
        reservation: &mut Reservation,
    ) -> Converted {
        let has_head = !self.pending.is_empty() || !self.ready.is_empty();
        self.fill(tail, body, profile, bounded, reservation);
        let saved = match self.ready.pop_front() {
            Some(saved) => Some(saved),
            None if has_head => self.pending.next().await,
            None => None,
        };
        if let Some((result, lease)) = saved {
            drop(lease);
            if !matches!(&result, Err(e) if matches!(e.status, 429 | 503) && e.code == "media_queue_full")
            {
                return result;
            }
            // A refused speculative upload gets exactly its normal turn.
            self.throttled = true;
        }
        tokio::pin!(primary);
        loop {
            tokio::select! {
                biased;
                result = &mut primary => return result,
                Some(done) = self.pending.next(), if !self.pending.is_empty() => {
                    self.ready.push_back(done);
                },
            }
        }
    }
}
