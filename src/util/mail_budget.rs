//! A cap on mail sent to one address at the request of a caller who has
//! not shown they own it.
//!
//! The per-IP limiters bound what one source can do; they do not bound
//! what many sources, or one patient one, can aim at a single inbox.
//! This does: at most `max` messages per address per `window`, whoever
//! asked. In memory, so a restart forgets it.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

/// Addresses tracked before expired entries are swept. The key is
/// caller-supplied, so the map is not left to grow with it.
const SWEEP_THRESHOLD: usize = 1024;

pub struct MailBudget {
    sent: Mutex<HashMap<String, Vec<Instant>>>,
    max: usize,
    window: Duration,
}

impl MailBudget {
    pub fn new(max: usize, window: Duration) -> Self {
        Self {
            sent: Mutex::new(HashMap::new()),
            max,
            window,
        }
    }

    /// Whether one more message may go to `address`, recording it when
    /// so. Addresses differing only in case or surrounding whitespace
    /// share a budget.
    pub fn admit(&self, address: &str) -> bool {
        let key: String = address.trim().to_lowercase().chars().take(254).collect();
        let now = Instant::now();
        let cutoff = now.checked_sub(self.window);
        let live = |t: &Instant| cutoff.is_none_or(|cutoff| *t > cutoff);

        let mut sent = self.sent.lock().unwrap_or_else(|e| e.into_inner());
        if sent.len() >= SWEEP_THRESHOLD {
            sent.retain(|_, times| {
                times.retain(live);
                !times.is_empty()
            });
        }
        let times = sent.entry(key).or_default();
        times.retain(live);
        if times.len() >= self.max {
            return false;
        }
        times.push(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_is_admitted_up_to_the_cap_and_no_further() {
        let budget = MailBudget::new(2, Duration::from_secs(3600));
        assert!(budget.admit("ada@example.com"));
        assert!(budget.admit(" Ada@Example.com "));
        assert!(!budget.admit("ada@example.com"));
        assert!(
            budget.admit("grace@example.com"),
            "another address is unaffected"
        );
    }

    #[test]
    fn the_cap_lifts_when_the_window_passes() {
        let budget = MailBudget::new(1, Duration::from_millis(30));
        assert!(budget.admit("ada@example.com"));
        assert!(!budget.admit("ada@example.com"));
        std::thread::sleep(Duration::from_millis(45));
        assert!(budget.admit("ada@example.com"));
    }

    #[test]
    fn expired_addresses_are_swept_rather_than_kept_forever() {
        let budget = MailBudget::new(1, Duration::from_millis(10));
        for i in 0..SWEEP_THRESHOLD {
            budget.admit(&format!("a{i}@example.com"));
        }
        std::thread::sleep(Duration::from_millis(25));
        budget.admit("late@example.com");
        assert_eq!(budget.sent.lock().unwrap().len(), 1);
    }
}
