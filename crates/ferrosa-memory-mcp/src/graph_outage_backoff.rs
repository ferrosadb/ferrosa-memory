//! Circuit-breaker decisions for consolidation's graph writes.
//! Correctness: Failed graph probes suppress queue work until the retry deadline, failures extend the delay, and a healthy probe closes the outage exactly once.
//! Last revised: 2026-10-05
//! Last changed: Added capped exponential retry and one-time outage/recovery transitions.

use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProbeDecision {
    Probe,
    Wait(Duration),
    Healthy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Transition {
    OutageStarted { retry_after: jiff::SignedDuration },
    OutageContinues { retry_after: jiff::SignedDuration },
    Healthy,
    Recovered,
}

pub(super) struct GraphOutageBackoff {
    base: jiff::SignedDuration,
    max: jiff::SignedDuration,
    failures: u32,
    retry_at: Option<Instant>,
    next_probe_at: Option<Instant>,
}

impl GraphOutageBackoff {
    pub(super) fn new(base: jiff::SignedDuration, max: jiff::SignedDuration) -> Self {
        Self {
            base,
            max: max.max(base),
            failures: 0,
            retry_at: None,
            next_probe_at: None,
        }
    }

    pub(super) fn decision(&self, now: Instant) -> ProbeDecision {
        if let Some(retry_at) = self.retry_at {
            return if now >= retry_at {
                ProbeDecision::Probe
            } else {
                ProbeDecision::Wait(retry_at.duration_since(now))
            };
        }

        match self.next_probe_at {
            Some(next_probe_at) if now < next_probe_at => ProbeDecision::Healthy,
            _ => ProbeDecision::Probe,
        }
    }

    pub(super) fn probe_failed(&mut self, now: Instant) -> Transition {
        let was_open = self.retry_at.is_some();
        self.failures = self.failures.saturating_add(1);
        let exponent = self.failures.saturating_sub(1).min(31);
        let retry_after = self.base.saturating_mul(1_u32 << exponent).min(self.max);
        self.retry_at = Some(now + retry_after);
        self.next_probe_at = None;

        if was_open {
            Transition::OutageContinues { retry_after }
        } else {
            Transition::OutageStarted { retry_after }
        }
    }

    pub(super) fn probe_succeeded(&mut self, now: Instant) -> Transition {
        let recovered = self.retry_at.take().is_some();
        self.failures = 0;
        self.next_probe_at = Some(now + self.base);

        if recovered {
            Transition::Recovered
        } else {
            Transition::Healthy
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{GraphOutageBackoff, ProbeDecision, Transition};
    use std::time::{Duration, Instant};

    #[test]
    fn graph_outage_logs_once_and_reprobes_with_exponential_backoff_until_recovery() {
        let start = Instant::now();
        let base = Duration::from_secs(10);
        let mut circuit = GraphOutageBackoff::new(base, Duration::from_secs(40));

        assert_eq!(circuit.decision(start), ProbeDecision::Probe);
        assert_eq!(
            circuit.probe_failed(start),
            Transition::OutageStarted { retry_after: base }
        );
        assert_eq!(
            circuit.decision(start + Duration::from_secs(9)),
            ProbeDecision::Wait(Duration::from_secs(1))
        );
        assert_eq!(circuit.decision(start + base), ProbeDecision::Probe);
        assert_eq!(
            circuit.probe_failed(start + base),
            Transition::OutageContinues {
                retry_after: jiff::SignedDuration::from_secs(20)
            }
        );
        assert_eq!(
            circuit.decision(start + base + Duration::from_secs(19)),
            ProbeDecision::Wait(Duration::from_secs(1))
        );
        assert_eq!(
            circuit.decision(start + Duration::from_secs(30)),
            ProbeDecision::Probe
        );
        assert_eq!(
            circuit.probe_succeeded(start + Duration::from_secs(30)),
            Transition::Recovered
        );
        assert_eq!(
            circuit.decision(start + Duration::from_secs(30)),
            ProbeDecision::Healthy
        );
        assert_eq!(
            circuit.probe_succeeded(start + Duration::from_secs(30)),
            Transition::Healthy
        );
    }

    #[test]
    fn repeated_failures_never_exceed_the_configured_probe_cap() {
        let start = Instant::now();
        let mut circuit = GraphOutageBackoff::new(Duration::from_secs(10), Duration::from_secs(25));
        let mut now = start;

        for expected_secs in [10, 20, 25, 25] {
            assert_eq!(circuit.decision(now), ProbeDecision::Probe);
            let transition = circuit.probe_failed(now);
            let retry_after = match transition {
                Transition::OutageStarted { retry_after }
                | Transition::OutageContinues { retry_after } => retry_after,
                other => panic!("expected outage transition, got {other:?}"),
            };
            assert_eq!(retry_after, Duration::from_secs(expected_secs));
            now += retry_after;
        }
    }
}
