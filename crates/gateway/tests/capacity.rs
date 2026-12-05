use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};
use tokmo_gateway::transport::{bandwidth::Bandwidth, budget::Budget};
#[test]
fn aggregate_memory_recovers_after_reject_resize_and_drop() {
    let budget = Budget::new(1000);
    let mut a = budget.reservation();
    let mut b = budget.reservation();
    a.resize(600).unwrap();
    assert!(b.resize(500).is_err());
    assert_eq!(budget.used(), 600);
    b.resize(400).unwrap();
    a.resize(200).unwrap();
    assert_eq!(budget.used(), 600);
    drop(a);
    drop(b);
    assert_eq!(budget.used(), 0);
}
#[tokio::test]
async fn bandwidth_is_shared_and_cancelled_waits_do_not_leave_debt() {
    let limit = Bandwidth::new(80_000_000);
    let start = Instant::now();
    let a = limit.clone();
    let b = limit.clone();
    let one = tokio::spawn(async move { a.take(1_048_576).await });
    let two = tokio::spawn(async move { b.take(1_048_576).await });
    one.await.unwrap();
    two.await.unwrap();
    let elapsed = start.elapsed().as_secs_f64();
    assert!(elapsed >= (2_097_152. - 262_144.) / limit.payload_bytes_per_second());
    assert!(elapsed < 2.0, "timer granularity serialized small requests");
    assert_eq!(limit.charged_bytes.load(Ordering::Relaxed), 2_097_152);
    let wait = limit.clone();
    let task = tokio::spawn(async move { wait.take(100_000_000).await });
    tokio::time::sleep(Duration::from_millis(10)).await;
    task.abort();
    tokio::time::timeout(Duration::from_millis(100), limit.take(100))
        .await
        .unwrap();
}
