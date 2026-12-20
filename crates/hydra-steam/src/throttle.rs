//! The download speed limit: one byte budget for every chunk an install
//! fetches, refilled at the limit per second. It changes live
//! ([`set_speed_limit`]): the next chunk waits under the new limit.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

use bytes::Bytes;
use steamroom::depot::{ChunkId, DepotId};
use steamroom_client::download::{BoxError, ChunkFetcher};

/// The longest single wait, so a raised or removed limit applies quickly.
const CHECK_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug)]
struct Budget {
    /// Bytes per second; None: unlimited.
    limit: Option<f64>,
    updated_at: Instant,
    available: f64,
}

/// A byte budget refilled at its limit per second.
#[derive(Debug)]
pub struct Limiter {
    budget: Mutex<Option<Budget>>,
}

impl Limiter {
    pub const fn new() -> Self {
        Limiter {
            budget: Mutex::new(None),
        }
    }

    /// Bytes per second; None or 0 removes the limit.
    pub fn set_limit(&self, limit: Option<u64>) {
        *self.budget.lock().unwrap() = Some(Budget {
            limit: limit.filter(|l| *l >= 1).map(|l| l as f64),
            updated_at: Instant::now(),
            available: 0.0,
        });
    }

    pub fn limit(&self) -> Option<u64> {
        self.budget
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|b| b.limit)
            .map(|l| l as u64)
    }

    /// Waits until `bytes` fit in the budget (at once without a limit).
    pub async fn wait(&self, bytes: usize) {
        let mut remaining = bytes as f64;
        loop {
            let delay = {
                let mut guard = self.budget.lock().unwrap();
                let Some(b) = guard.as_mut() else { return };
                let Some(limit) = b.limit else { return };
                let now = Instant::now();
                let elapsed = now.duration_since(b.updated_at).as_secs_f64();
                b.available = (b.available + elapsed * limit).min(limit);
                b.updated_at = now;
                let consumed = remaining.min(b.available);
                remaining -= consumed;
                b.available -= consumed;
                if remaining <= 0.0 {
                    return;
                }
                Duration::from_secs_f64(remaining / limit)
                    .max(Duration::from_millis(1))
                    .min(CHECK_INTERVAL)
            };
            tokio::time::sleep(delay).await;
        }
    }
}

impl Default for Limiter {
    fn default() -> Self {
        Limiter::new()
    }
}

/// The limit every Steam install shares (one runs at a time).
pub static LIMITER: Limiter = Limiter::new();

/// Sets the Steam download speed limit, bytes per second; None removes it.
/// Applies to the running install from its next chunk.
pub fn set_speed_limit(bytes_per_second: Option<u64>) {
    if LIMITER.limit() != bytes_per_second.filter(|l| *l >= 1) {
        log::info!("[steam] speed limit {bytes_per_second:?} B/s");
    }
    LIMITER.set_limit(bytes_per_second);
}

/// A chunk fetcher whose chunks are paid for from a [`Limiter`]: each one
/// waits, after it arrived, until its bytes fit in the budget, which holds
/// the fetching back to the limit on average.
pub struct Throttled<F> {
    inner: Arc<F>,
    limiter: &'static Limiter,
}

impl<F> Throttled<F> {
    pub fn new(inner: Arc<F>, limiter: &'static Limiter) -> Self {
        Throttled { inner, limiter }
    }
}

impl<F: ChunkFetcher> ChunkFetcher for Throttled<F> {
    async fn fetch_chunk(&self, depot_id: DepotId, chunk_id: &ChunkId) -> Result<Bytes, BoxError> {
        let chunk = self.inner.fetch_chunk(depot_id, chunk_id).await?;
        self.limiter.wait(chunk.len()).await;
        Ok(chunk)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_limit_spreads_the_bytes_over_time() {
        let limiter = Limiter::new();
        limiter.set_limit(Some(1000));
        let start = tokio::time::Instant::now();
        for _ in 0..5 {
            limiter.wait(1000).await;
        }
        // 5000 bytes at 1000 B/s from an empty budget: about 5 s
        let took = start.elapsed();
        assert!(took >= Duration::from_millis(4900), "{took:?}");
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn no_limit_never_waits() {
        let limiter = Limiter::new();
        let start = tokio::time::Instant::now();
        limiter.wait(10_000_000).await;
        limiter.set_limit(None);
        limiter.wait(10_000_000).await;
        assert_eq!(start.elapsed(), Duration::ZERO);
    }
}
