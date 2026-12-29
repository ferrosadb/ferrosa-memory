//! What each step of a Dream run did: calls, time, and items kept or rejected.
use super::*;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Measure {
    pub calls: u64,
    pub elapsed_us: u64,
    pub max_us: u64,
    pub failed: u64,
    pub cached: u64,
    pub inputs: u64,
    pub kept: u64,
    pub rejected: BTreeMap<String, u64>,
}
impl Measure {
    pub fn observe(&mut self, start: std::time::Instant, failed: bool) {
        let us = start.elapsed().as_micros() as u64;
        self.calls += 1;
        self.elapsed_us += us;
        self.max_us = self.max_us.max(us);
        self.failed += u64::from(failed);
    }
    pub fn reject(&mut self, reason: &str, n: u64) {
        if n > 0 {
            *self.rejected.entry(reason.into()).or_default() += n;
        }
    }
}
/// Update the measure `name` of the Dream run in progress, if there is one.
pub(crate) fn count(name: &str, f: impl FnOnce(&mut Measure)) {
    let _ = INPUTS.try_with(|run| {
        let mut map = run
            .operations
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f(map.entry(name.into()).or_default());
    });
}

/// Nested operation latency includes waiting on backpressure. Do not sum nested
/// timings with their parent phase. Kept counts successful writes, in each
/// operation's own output units.
pub(super) async fn writes(
    name: &'static str,
    job: impl std::future::Future<Output = Result<usize>>,
) -> Result<usize> {
    let start = std::time::Instant::now();
    let result = job.await;
    count(name, |m| {
        m.observe(start, result.is_err());
        if let Ok(n) = result.as_ref() {
            m.kept += *n as u64;
        }
    });
    result
}
