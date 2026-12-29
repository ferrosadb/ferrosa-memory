//! A Nap yields its lease after the local prefix. The normal durable queue
//! owns the continuation, even if this process exits between polls.
use super::*;
use std::sync::{
    Mutex, PoisonError,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
tokio::task_local! { static IDLE: u64; }
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static LAST: Mutex<Option<Instant>> = Mutex::new(None);
pub(crate) struct Interactive;
pub(crate) fn interactive() -> Interactive {
    ACTIVE.fetch_add(1, Ordering::AcqRel);
    Interactive
}
impl Drop for Interactive {
    fn drop(&mut self) {
        *LAST.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
        ACTIVE.fetch_sub(1, Ordering::AcqRel);
    }
}
pub async fn scheduled<T>(idle_seconds: u64, work: impl std::future::Future<Output = T>) -> T {
    IDLE.scope(idle_seconds, work).await
}
pub(super) fn enabled() -> bool {
    IDLE.try_with(|_| ()).is_ok()
}
pub(super) fn busy() -> bool {
    let Ok(seconds) = IDLE.try_with(|s| *s) else {
        return false;
    };
    ACTIVE.load(Ordering::Acquire) > 0
        || LAST
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|at| at.elapsed() < Duration::from_secs(seconds))
}
pub(super) fn deep(p: DreamPhase) -> bool {
    matches!(
        p,
        DreamPhase::Relate | DreamPhase::Spatial | DreamPhase::Index
    )
}
