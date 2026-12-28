use std::collections::{HashMap, VecDeque};

const HOUR_MS: i64 = 60 * 60 * 1000;
const SWEEP_FROM: usize = 1000;
const SWEEP_EVERY_MS: i64 = 10_000;
const MAX_WINDOWS: usize = 20_000;

struct Window {
    count: u64,
    reset_at: i64,
}

/// Bounded in-memory fixed-window rate limiter.
/// Evicts the soonest-expiring window when full so floods cannot lock out new callers.
pub struct FixedWindows {
    windows: HashMap<String, Window>,
    order: VecDeque<String>,
    window_ms: i64,
    max: usize,
    swept_at: i64,
}

impl FixedWindows {
    pub fn new(window_ms: i64) -> Self {
        Self::with_max(window_ms, MAX_WINDOWS)
    }

    pub fn with_max(window_ms: i64, max: usize) -> Self {
        Self {
            windows: HashMap::new(),
            order: VecDeque::new(),
            window_ms: if window_ms > 0 { window_ms } else { HOUR_MS },
            max: max.max(1),
            swept_at: 0,
        }
    }

    pub fn allow(&mut self, key: &str, limit: u64, now_ms: i64) -> bool {
        self.bump(key, now_ms) <= limit
    }

    pub fn bump(&mut self, key: &str, now_ms: i64) -> u64 {
        if let Some(w) = self.windows.get_mut(key) {
            if w.reset_at > now_ms {
                w.count += 1;
                return w.count;
            }
            self.windows.remove(key);
        }
        self.make_room(now_ms);
        self.windows.insert(
            key.to_string(),
            Window {
                count: 1,
                reset_at: now_ms + self.window_ms,
            },
        );
        self.order.push_back(key.to_string());
        1
    }

    pub fn has(&self, key: &str, limit: u64, now_ms: i64) -> bool {
        match self.windows.get(key) {
            Some(w) if w.reset_at > now_ms => w.count < limit,
            _ => true,
        }
    }

    pub fn len(&self) -> usize {
        self.windows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    fn make_room(&mut self, now_ms: i64) {
        if (self.windows.len() >= SWEEP_FROM && now_ms - self.swept_at >= SWEEP_EVERY_MS)
            || self.windows.len() >= self.max
        {
            self.swept_at = now_ms;
            self.windows.retain(|_, w| w.reset_at > now_ms);
        }
        while self.windows.len() >= self.max {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.windows.remove(&oldest);
        }
        if self.order.len() > self.max * 2 {
            let windows = &self.windows;
            self.order.retain(|k| windows.contains_key(k));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_windows_counts_resets_and_evicts() {
        let mut fw = FixedWindows::with_max(1000, 2);
        assert!(fw.allow("a", 2, 100));
        assert!(fw.allow("a", 2, 200));
        assert!(!fw.allow("a", 2, 300));
        assert!(fw.allow("b", 2, 400));
        assert!(fw.allow("c", 2, 500));
        assert_eq!(fw.len(), 2);
        assert!(fw.allow("b", 2, 1500));
    }
}
