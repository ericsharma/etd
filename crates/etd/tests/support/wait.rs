//! Test support: wait for a thing to happen, not for a time to pass. The limit
//! is long, because a busy machine is slow, and nobody waits for it when the
//! test passes.
#![allow(dead_code)]
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(60);

pub async fn until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let begun = Instant::now();
    while !done().await {
        assert!(begun.elapsed() < LIMIT, "not in {} s: {what}", LIMIT.as_secs());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
