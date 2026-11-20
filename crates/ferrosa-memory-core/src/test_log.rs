//! Test-only capture of `tracing` output.
//!
//! A designed fallback must be observable, so a test of one asserts on the
//! line it logs. [`capture`] records every event emitted on the current
//! thread (which is the whole test under `#[tokio::test]`'s current-thread
//! runtime) as plain text, one line per event, until its guard drops.
//!
//! One global subscriber routes each event to the capture active on the
//! thread that emitted it, and drops it when there is none. A per-test
//! `set_default` subscriber was tried first and lost events whenever sibling
//! tests ran in parallel (34 of 40 runs of these suites): with a single
//! dispatcher registered, tracing-core computes a callsite's cached interest
//! from the default dispatcher of whichever thread registers it first
//! (`Rebuilder::JustOne`), so a callsite first hit by a sibling test with no
//! subscriber was cached as never-enabled for the test that was capturing.
//! A global subscriber is every thread's default, so every callsite is cached
//! as "ask per event", and its per-event filter answers from the thread-local
//! capture.

use std::cell::RefCell;
use std::io::Write;
use std::sync::{Arc, Mutex, OnceLock};

thread_local! {
    static ACTIVE: RefCell<Option<Captured>> = const { RefCell::new(None) };
}

/// Everything logged on one thread while its guard lives.
#[derive(Clone, Default)]
pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn append(&self, bytes: &[u8]) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(bytes);
    }

    /// Every captured event, one line each, as `LEVEL target: message fields`.
    pub(crate) fn lines(&self) -> Vec<String> {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        String::from_utf8_lossy(&bytes)
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The captured lines at `level` (`"WARN"`, `"DEBUG"`, ...) that contain
    /// `needle`.
    pub(crate) fn at(&self, level: &str, needle: &str) -> Vec<String> {
        self.lines()
            .into_iter()
            .filter(|line| line.trim_start().starts_with(level) && line.contains(needle))
            .collect()
    }
}

/// The global subscriber's writer: the emitting thread's capture.
struct ThreadCapture;

impl Write for ThreadCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        ACTIVE.with(|active| {
            if let Some(captured) = active.borrow().as_ref() {
                captured.append(bytes);
            }
        });
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capturing() -> bool {
    ACTIVE.with(|active| active.borrow().is_some())
}

fn install_once() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        use tracing_subscriber::layer::{Layer, SubscriberExt};
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .without_time()
            .with_writer(|| ThreadCapture)
            // DYNAMIC, not `filter_fn`: a `FilterFn` takes only metadata, so
            // tracing-subscriber caches its answer per callsite (always or
            // never), and a callsite first hit on a thread that is not
            // capturing would be disabled for every test after it. A
            // `DynFilterFn` is asked per event.
            .with_filter(tracing_subscriber::filter::dynamic_filter_fn(|_, _| {
                capturing()
            }));
        tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer))
            .expect("test_log needs the global subscriber, and another one is installed");
    });
}

/// Ends the capture on drop, restoring any capture it replaced.
pub(crate) struct CaptureGuard(Option<Captured>);

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        ACTIVE.with(|active| *active.borrow_mut() = previous);
    }
}

/// Capture this thread's tracing events until the guard is dropped.
pub(crate) fn capture() -> (Captured, CaptureGuard) {
    install_once();
    let captured = Captured::default();
    let previous = ACTIVE.with(|active| active.borrow_mut().replace(captured.clone()));
    (captured, CaptureGuard(previous))
}

#[cfg(test)]
mod tests {
    fn emit_first_elsewhere() {
        tracing::warn!("first hit on another thread");
    }

    /// The case per-test subscribers and a cached filter both got wrong: a
    /// callsite first reached on a thread that is not capturing must still be
    /// captured on one that is.
    #[test]
    fn a_callsite_first_hit_on_a_thread_that_is_not_capturing_is_still_captured() {
        // Installed first, so the other thread registers the callsite against
        // the global subscriber whatever order the tests run in.
        super::install_once();
        std::thread::spawn(emit_first_elsewhere)
            .join()
            .expect("emitter thread");
        let (log, _guard) = super::capture();
        emit_first_elsewhere();
        assert_eq!(
            log.at("WARN", "first hit on another thread").len(),
            1,
            "{:?}",
            log.lines()
        );
    }

    #[test]
    fn events_from_other_threads_and_after_the_guard_drops_are_not_captured() {
        let (log, guard) = super::capture();
        std::thread::spawn(|| tracing::warn!("from another thread"))
            .join()
            .expect("emitter thread");
        drop(guard);
        tracing::warn!("after the guard");
        assert!(log.lines().is_empty(), "{:?}", log.lines());
    }
}
