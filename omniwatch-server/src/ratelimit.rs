//! Token-bucket rate limiter keyed by API-key id or client IP.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    updated_at_ms: i64,
}

pub struct RateLimiter {
    capacity: f64,
    window_ms: i64,
    buckets: Mutex<HashMap<String, Bucket>>,
    last_cleanup_ms: AtomicI64,
}

impl RateLimiter {
    pub fn new(capacity: u32, window_ms: i64) -> Arc<Self> {
        Arc::new(Self {
            capacity: capacity.max(1) as f64,
            window_ms: window_ms.max(1),
            buckets: Mutex::new(HashMap::new()),
            last_cleanup_ms: AtomicI64::new(0),
        })
    }

    /// Returns `Err(retry_after_seconds)` when the bucket is empty.
    pub fn check(&self, identity: &str, now_ms: i64) -> Result<(), u64> {
        let mut buckets = self.buckets.lock().unwrap_or_else(|p| p.into_inner());
        let last_cleanup = self.last_cleanup_ms.load(Ordering::Relaxed);
        if now_ms - last_cleanup > self.window_ms * 2 {
            let cutoff = now_ms - self.window_ms * 2;
            buckets.retain(|_, b| b.updated_at_ms >= cutoff);
            self.last_cleanup_ms.store(now_ms, Ordering::Relaxed);
        }
        let bucket = buckets.entry(identity.to_string()).or_insert(Bucket {
            tokens: self.capacity,
            updated_at_ms: now_ms,
        });
        let elapsed = (now_ms - bucket.updated_at_ms).max(0);
        let refill = (elapsed as f64 / self.window_ms as f64) * self.capacity;
        bucket.tokens = (bucket.tokens + refill).min(self.capacity);
        bucket.updated_at_ms = now_ms;
        if bucket.tokens < 1.0 {
            let retry_after =
                ((1.0 - bucket.tokens) * self.window_ms as f64 / self.capacity / 1000.0).ceil()
                    as u64;
            return Err(retry_after.max(1));
        }
        bucket.tokens -= 1.0;
        Ok(())
    }

    pub fn bucket_count(&self) -> usize {
        self.buckets.lock().map(|b| b.len()).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_after_capacity_and_refills() {
        let limiter = RateLimiter::new(3, 60_000);
        let now = 1_000_000;
        for _ in 0..3 {
            assert!(limiter.check("ip:1", now).is_ok());
        }
        assert_eq!(limiter.check("ip:1", now), Err(20));
        assert!(limiter.check("ip:2", now).is_ok());
        assert!(limiter.check("ip:1", now + 20_000).is_ok());
        assert!(limiter.check("ip:1", now + 20_000).is_err());
        assert!(limiter.bucket_count() >= 2);
    }

    #[test]
    fn cleanup_removes_stale_buckets() {
        let limiter = RateLimiter::new(5, 1_000);
        for i in 0..10 {
            limiter.check(&format!("ip:{i}"), 10_000).unwrap();
        }
        assert_eq!(limiter.bucket_count(), 10);
        limiter.check("ip:new", 10_000 + 10_000).unwrap();
        assert_eq!(limiter.bucket_count(), 1);
    }
}
