//! In-memory token buckets for sign-in, dashboard, panel, and command limits.
//!
//! Port of `panel/internal/web/limiter.go`. Keys are attacker-controlled, so
//! the map is bounded; a sweep first drops buckets idle for ten minutes and,
//! if the map is still full, the oldest bucket.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Maximum number of keyed buckets (`limiterMaxBuckets`).
pub const MAX_BUCKETS: usize = 1024;
/// Buckets idle this long may be swept (`limiterBucketTTL`).
pub const BUCKET_TTL: Duration = Duration::from_secs(10 * 60);

struct Bucket {
    tokens: f64,
    last: Instant,
}

/// Thread-safe token bucket keyed by a caller-supplied string.
pub struct Limiter {
    rate: f64,
    burst: f64,
    buckets: Mutex<HashMap<String, Bucket>>,
}

impl Limiter {
    /// Allows `per_minute` requests sustained, with bursts up to `burst`.
    pub fn new(per_minute: f64, burst: f64) -> Limiter {
        Limiter {
            rate: per_minute / 60.0,
            burst,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Takes one token from `key`.
    pub fn allow(&self, key: &str, now: Instant) -> bool {
        self.allow_n(key, now, 1)
    }

    /// Atomically reserves `n` tokens. A failed reservation leaves the bucket's
    /// tokens unchanged.
    pub fn allow_n(&self, key: &str, now: Instant, n: usize) -> bool {
        if n == 0 {
            return false;
        }
        let mut buckets = self.lock();
        if !buckets.contains_key(key) && buckets.len() >= MAX_BUCKETS {
            evict(&mut buckets, now);
        }
        let bucket = buckets.entry(key.to_owned()).or_insert_with(|| Bucket {
            tokens: self.burst,
            last: now,
        });
        bucket.tokens = self.burst.min(
            bucket.tokens + now.saturating_duration_since(bucket.last).as_secs_f64() * self.rate,
        );
        bucket.last = now;
        if bucket.tokens < n as f64 {
            return false;
        }
        bucket.tokens -= n as f64;
        true
    }

    /// Number of live buckets; exposed for the bound tests and diagnostics.
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Bucket>> {
        match self.buckets.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

fn evict(buckets: &mut HashMap<String, Bucket>, now: Instant) {
    let cutoff = now.checked_sub(BUCKET_TTL);
    if let Some(cutoff) = cutoff {
        buckets.retain(|_, bucket| bucket.last >= cutoff);
    }
    if buckets.len() < MAX_BUCKETS {
        return;
    }
    if let Some(oldest) = buckets
        .iter()
        .min_by_key(|(_, bucket)| bucket.last)
        .map(|(key, _)| key.clone())
    {
        buckets.remove(&oldest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Instant {
        Instant::now()
    }

    #[test]
    fn burst_is_consumed_and_refills_at_the_per_minute_rate() {
        let limiter = Limiter::new(60.0, 2.0);
        let now = base();
        assert!(limiter.allow("ip", now));
        assert!(limiter.allow("ip", now));
        assert!(!limiter.allow("ip", now));
        assert!(limiter.allow("ip", now + Duration::from_secs(1)));
        assert!(!limiter.allow("ip", now + Duration::from_secs(1)));
        assert!(limiter.allow("ip", now + Duration::from_secs(2)));
    }

    #[test]
    fn allow_n_is_atomic() {
        let limiter = Limiter::new(60.0, 2.0);
        let now = base();
        assert!(!limiter.allow_n("owner", now, 3));
        assert!(limiter.allow_n("owner", now, 2));
        assert!(!limiter.allow("owner", now));
        assert!(!limiter.allow_n("owner", now, 0));
    }

    #[test]
    fn keys_are_independent() {
        let limiter = Limiter::new(60.0, 1.0);
        let now = base();
        assert!(limiter.allow("a", now));
        assert!(limiter.allow("b", now));
        assert!(!limiter.allow("a", now));
    }

    #[test]
    fn bucket_map_is_bounded_by_dropping_the_oldest() {
        let limiter = Limiter::new(60.0, 1.0);
        let now = base();
        for i in 0..MAX_BUCKETS {
            assert!(limiter.allow(&format!("ip-{i}"), now + Duration::from_millis(i as u64)));
        }
        assert_eq!(limiter.len(), MAX_BUCKETS);
        assert!(limiter.allow("new-ip", now + Duration::from_secs(1)));
        assert_eq!(limiter.len(), MAX_BUCKETS);
        assert!(limiter.allow("ip-0", now + Duration::from_secs(1)));
    }

    #[test]
    fn idle_buckets_are_swept_before_the_oldest() {
        let limiter = Limiter::new(60.0, 1.0);
        let now = base();
        for i in 0..MAX_BUCKETS {
            assert!(limiter.allow(&format!("ip-{i}"), now + Duration::from_millis(i as u64)));
        }
        // Everything is idle by the time the next key arrives, so the sweep
        // empties the map instead of sacrificing one live bucket.
        let later = now + BUCKET_TTL + Duration::from_secs(2);
        assert!(limiter.allow("new-ip", later));
        assert_eq!(limiter.len(), 1);
    }
}
