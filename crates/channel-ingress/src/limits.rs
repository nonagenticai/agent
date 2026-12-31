//! Per-IP and per-binding token-bucket rate limits. Each key gets a bucket of `burst` tokens refilled at
//! `per_sec`; a request takes one token. An exhausted bucket yields the whole-second `retry_after` the 429 body
//! carries so Telegram retries later. Maps are pruned of idle (refilled) buckets and hard-capped so a caller
//! cannot grow them without bound.
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

/// How many keys a limiter map keeps before pruning (and, if still over, clearing). Per-binding keys are bounded by
/// the route table; this bound is for the per-IP map.
const MAX_KEYS: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RateConfig {
    pub ip_burst: u32,
    pub ip_per_sec: f64,
    pub binding_burst: u32,
    pub binding_per_sec: f64,
}

pub struct RateLimiter {
    ip: Mutex<Buckets>,
    binding: Mutex<Buckets>,
}

struct Buckets {
    buckets: HashMap<String, Bucket>,
    burst: f64,
    refill_per_sec: f64,
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

impl RateLimiter {
    pub fn new(cfg: RateConfig) -> Self {
        Self {
            ip: Mutex::new(Buckets::new(cfg.ip_burst, cfg.ip_per_sec)),
            binding: Mutex::new(Buckets::new(cfg.binding_burst, cfg.binding_per_sec)),
        }
    }

    /// Take one token for `ip`; `Err(retry_after_s)` when the bucket is empty.
    pub fn check_ip(&self, ip: &str) -> Result<(), u64> {
        self.ip
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .check_at(ip, Instant::now())
    }

    /// Take one token for `binding_id`; `Err(retry_after_s)` when the bucket is empty.
    pub fn check_binding(&self, binding_id: &str) -> Result<(), u64> {
        self.binding
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .check_at(binding_id, Instant::now())
    }
}

impl Buckets {
    fn new(burst: u32, refill_per_sec: f64) -> Self {
        Self {
            buckets: HashMap::new(),
            burst: f64::from(burst),
            refill_per_sec,
        }
    }

    fn check_at(&mut self, key: &str, now: Instant) -> Result<(), u64> {
        if self.buckets.len() >= MAX_KEYS && !self.buckets.contains_key(key) {
            self.prune(now);
            if self.buckets.len() >= MAX_KEYS {
                self.buckets.clear();
            }
        }
        let burst = self.burst;
        let refill = self.refill_per_sec;
        let bucket = self.buckets.entry(key.to_string()).or_insert(Bucket {
            tokens: burst,
            last: now,
        });
        let elapsed = now.saturating_duration_since(bucket.last).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * refill).min(burst);
        bucket.last = now;
        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            let need_secs = (1.0 - bucket.tokens) / refill;
            let retry_after = (need_secs.ceil() as u64).max(1);
            Err(retry_after)
        }
    }

    /// Drop buckets that would be full again now (idle keys cost nothing to forget).
    fn prune(&mut self, now: Instant) {
        let burst = self.burst;
        let refill = self.refill_per_sec;
        self.buckets.retain(|_, b| {
            let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
            (b.tokens + elapsed * refill).min(burst) < burst
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_bucket_allows_its_burst_then_reports_retry_after() {
        let mut b = Buckets::new(2, 0.5);
        let t0 = Instant::now();
        assert!(b.check_at("k", t0).is_ok());
        assert!(b.check_at("k", t0).is_ok());
        // empty: one whole token at 0.5/s is 2 seconds away
        assert_eq!(b.check_at("k", t0), Err(2));
        // half a token later still needs a second whole second
        assert_eq!(b.check_at("k", t0 + Duration::from_millis(500)), Err(2));
        // after 2 s the bucket holds one token
        assert!(b.check_at("k", t0 + Duration::from_secs(2)).is_ok());
        assert_eq!(b.check_at("k", t0 + Duration::from_secs(2)), Err(2));
    }

    #[test]
    fn keys_are_independent_and_refill_is_capped_at_burst() {
        let mut b = Buckets::new(1, 100.0);
        let t0 = Instant::now();
        assert!(b.check_at("a", t0).is_ok());
        assert!(b.check_at("b", t0).is_ok());
        assert!(b.check_at("a", t0).is_err());
        // long idle time never builds more than one token
        let later = t0 + Duration::from_secs(60);
        assert!(b.check_at("a", later).is_ok());
        assert!(b.check_at("a", later).is_err());
    }

    #[test]
    fn limiter_separates_ip_and_binding_buckets() {
        let l = RateLimiter::new(RateConfig {
            ip_burst: 1,
            ip_per_sec: 0.001,
            binding_burst: 2,
            binding_per_sec: 0.001,
        });
        assert!(l.check_ip("203.0.113.1").is_ok());
        assert!(l.check_ip("203.0.113.1").is_err());
        assert!(l.check_ip("203.0.113.2").is_ok());
        assert!(l.check_binding("b1").is_ok());
        assert!(l.check_binding("b1").is_ok());
        assert!(l.check_binding("b1").is_err());
        assert!(l.check_binding("b2").is_ok());
    }

    #[test]
    fn idle_buckets_are_pruned_to_keep_the_map_bounded() {
        let mut b = Buckets::new(1, 10.0);
        let t0 = Instant::now();
        for i in 0..100 {
            assert!(b.check_at(&format!("k{i}"), t0).is_ok());
        }
        assert_eq!(b.buckets.len(), 100);
        // 10 s later every bucket is full again, so a new key prunes them (not reaching MAX_KEYS, stays small)
        b.prune(t0 + Duration::from_secs(10));
        assert!(b.buckets.is_empty());
    }
}
