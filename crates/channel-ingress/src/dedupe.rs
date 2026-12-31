//! Edge-level `update_id` dedupe. A Telegram bot delivers each update once, but retries any delivery it did not
//! see a 2xx for. The edge remembers the `(binding_id, update_id)` pairs it delivered 2xx for and answers a repeat
//! with the same 200 no-op. This is only the first line: every product keeps its own persisted idempotency (agent
//! dedupes on `update_id`, conveyor on `channel:{binding}:telegram:{update_id}`, carebus in its own store).
//!
//! Bounded in memory: entries expire after `ttl` and the oldest insertion is evicted beyond `max`. An entry is only
//! recorded after the product answered 2xx, so a retry of a failed delivery is forwarded again.
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

type Key = (String, i64);

pub struct DedupeCache {
    inner: Mutex<Inner>,
    ttl: Duration,
    max: usize,
}

#[derive(Default)]
struct Inner {
    seen: HashMap<Key, Instant>,
    order: VecDeque<(Key, Instant)>,
}

impl DedupeCache {
    pub fn new(ttl: Duration, max: usize) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            ttl,
            max: max.max(1),
        }
    }

    /// True when `(binding_id, update_id)` was delivered (2xx) within the TTL and has not been evicted.
    pub fn is_seen(&self, binding_id: &str, update_id: i64) -> bool {
        self.is_seen_at(binding_id, update_id, Instant::now())
    }

    /// Record `(binding_id, update_id)` as delivered.
    pub fn mark(&self, binding_id: &str, update_id: i64) {
        self.mark_at(binding_id, update_id, Instant::now());
    }

    fn is_seen_at(&self, binding_id: &str, update_id: i64, now: Instant) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (binding_id.to_string(), update_id);
        match g.seen.get(&key).copied() {
            Some(at) if now.saturating_duration_since(at) < self.ttl => true,
            Some(_) => {
                g.seen.remove(&key);
                false
            }
            None => false,
        }
    }

    fn mark_at(&self, binding_id: &str, update_id: i64, now: Instant) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let ttl = self.ttl;
        let max = self.max;
        // forget expired entries from the oldest end first
        while let Some((key, at)) = g.order.front().cloned() {
            if now.saturating_duration_since(at) < ttl && g.seen.get(&key) == Some(&at) {
                break;
            }
            g.order.pop_front();
            if g.seen.get(&key) == Some(&at) {
                g.seen.remove(&key);
            }
        }
        let key = (binding_id.to_string(), update_id);
        g.seen.insert(key.clone(), now);
        g.order.push_back((key, now));
        while g.seen.len() > max {
            let Some((old_key, old_at)) = g.order.pop_front() else {
                break;
            };
            if g.seen.get(&old_key) == Some(&old_at) {
                g.seen.remove(&old_key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marked_update_is_seen_once_per_binding() {
        let d = DedupeCache::new(Duration::from_secs(60), 100);
        assert!(!d.is_seen("b1", 7));
        d.mark("b1", 7);
        assert!(d.is_seen("b1", 7));
        assert!(
            !d.is_seen("b2", 7),
            "another binding's update id is its own"
        );
        assert!(!d.is_seen("b1", 8));
    }

    #[test]
    fn entries_expire_after_the_ttl() {
        let d = DedupeCache::new(Duration::from_secs(10), 100);
        let t0 = Instant::now();
        d.mark_at("b1", 1, t0);
        assert!(d.is_seen_at("b1", 1, t0 + Duration::from_secs(9)));
        assert!(!d.is_seen_at("b1", 1, t0 + Duration::from_secs(10)));
        assert!(!d.is_seen_at("b1", 1, t0 + Duration::from_secs(11)));
    }

    #[test]
    fn the_cache_is_bounded_and_evicts_the_oldest_insertion() {
        let d = DedupeCache::new(Duration::from_secs(60), 2);
        let t0 = Instant::now();
        d.mark_at("b1", 1, t0);
        d.mark_at("b1", 2, t0);
        d.mark_at("b1", 3, t0);
        assert!(!d.is_seen_at("b1", 1, t0));
        assert!(d.is_seen_at("b1", 2, t0));
        assert!(d.is_seen_at("b1", 3, t0));
    }

    #[test]
    fn remarking_a_seen_update_keeps_the_bound_and_order_small() {
        let d = DedupeCache::new(Duration::from_secs(60), 2);
        let t0 = Instant::now();
        d.mark_at("b1", 1, t0);
        d.mark_at("b1", 1, t0 + Duration::from_secs(1));
        d.mark_at("b1", 2, t0 + Duration::from_secs(2));
        d.mark_at("b1", 3, t0 + Duration::from_secs(3));
        let g = d.inner.lock().unwrap();
        assert_eq!(g.seen.len(), 2);
        assert!(g.seen.contains_key(&("b1".into(), 2)));
        assert!(g.seen.contains_key(&("b1".into(), 3)));
    }
}
