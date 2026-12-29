//! When to try failing work again, and when to say that it is failing.
//!
//! Correct when repeated failure costs less and less (each wait is double the
//! last, up to [`Backoff::MAX`]) and an outage is two log lines however long
//! it lasts: one when it starts, one when it ends.

use std::time::Duration;
use tokio::time::Instant;

/// Doubling waits between attempts at work that keeps failing.
#[derive(Debug, Clone, Default)]
pub struct Backoff {
    failures: u32,
    due: Option<Instant>,
}

impl Backoff {
    pub const FIRST: Duration = Duration::from_secs(5);
    pub const MAX: Duration = Duration::from_secs(5 * 60);

    /// Whether the work may be tried at `now`.
    pub fn is_due(&self, now: Instant) -> bool {
        self.due.is_none_or(|due| now >= due)
    }

    /// The attempt at `now` failed.
    pub fn failed(&mut self, now: Instant) {
        let wait = Self::FIRST
            .saturating_mul(1 << self.failures.min(16))
            .min(Self::MAX);
        self.failures = self.failures.saturating_add(1);
        self.due = Some(now + wait);
    }
}

/// Whether something is failing, reporting only the changes.
#[derive(Debug, Default)]
pub struct Outage(bool);

impl Outage {
    /// It failed. True when that is news.
    pub fn failed(&mut self) -> bool {
        !std::mem::replace(&mut self.0, true)
    }

    /// It worked. True when it had been failing.
    pub fn recovered(&mut self) -> bool {
        std::mem::take(&mut self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn each_wait_doubles_up_to_the_longest() {
        let (mut backoff, mut now) = (Backoff::default(), Instant::now());
        assert!(backoff.is_due(now));
        for seconds in [5, 10, 20, 40, 80, 160, 300, 300] {
            backoff.failed(now);
            let wait = Duration::from_secs(seconds);
            assert!(!backoff.is_due(now + wait - Duration::from_millis(1)));
            now += wait;
            assert!(backoff.is_due(now));
        }
    }

    #[test]
    fn an_outage_is_reported_when_it_starts_and_when_it_ends() {
        let mut outage = Outage::default();
        assert!(!outage.recovered());
        assert!(outage.failed());
        assert!(!outage.failed());
        assert!(outage.recovered());
        assert!(!outage.recovered());
    }
}
