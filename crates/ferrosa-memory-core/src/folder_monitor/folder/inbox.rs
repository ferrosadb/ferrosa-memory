//! What a folder's task is told, by the system and by the worker.
//!
//! Correctness: a report that does not fit is not lost but turns into a check
//! of everything.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arc_swap::ArcSwap;
use tokio::sync::{mpsc, watch};

use super::within;

/// More changed places than this are checked as one: everything.
const MAX_PLACES: usize = 512;

/// What the task is told.
#[derive(Debug)]
pub enum Event {
    /// Something changed at this path in the folder; an empty one is all of it.
    Changed(String),
    /// Someone asks to look at everything, also at what was forgotten. This
    /// does not wait for a retry after a failure.
    Look,
}

/// Where the system's change reports go.
#[derive(Debug, Clone)]
pub struct Reporter {
    events: mpsc::Sender<Event>,
    /// Reports were dropped, so everything has to be checked.
    lost: Arc<AtomicBool>,
    /// Skipped folders. A build may change thousands of files in one, so
    /// changes in them are dropped before they reach the task.
    pub(super) excluded: Arc<ArcSwap<BTreeSet<String>>>,
}

/// The receiving side of a [`Reporter`].
#[derive(Debug)]
pub struct Inbox {
    events: mpsc::Receiver<Event>,
    /// The event that ended a wait and has not been looked at.
    first: Option<Event>,
    lost: Arc<AtomicBool>,
    stop: watch::Receiver<bool>,
}

/// A way to tell a folder's task something. Room for a burst of changes; one
/// that does not fit turns into a check of everything.
#[must_use]
pub fn channel(stop: watch::Receiver<bool>) -> (Reporter, Inbox) {
    let (tx, rx) = mpsc::channel(1024);
    let lost = Arc::new(AtomicBool::new(false));
    let reporter = Reporter {
        events: tx,
        lost: lost.clone(),
        excluded: Arc::default(),
    };
    let inbox = Inbox {
        events: rx,
        first: None,
        lost,
        stop,
    };
    (reporter, inbox)
}

impl Reporter {
    pub fn send(&self, event: Event) {
        if self.events.try_send(event).is_err() {
            self.lost.store(true, Ordering::SeqCst);
            // The task looks at the flag after it has emptied the channel. If
            // it did so before the flag was set there is room for this now.
            if self.events.try_send(Event::Changed(String::new())).is_err() {
                tracing::trace!("the task has events to wake up for");
            }
        }
    }

    pub(super) fn changed(&self, path: String) {
        let excluded = self.excluded.load();
        let skipped = |(at, _): (usize, &str)| excluded.contains(&path[..at]);
        if excluded.is_empty() || !path.match_indices('/').any(skipped) {
            self.send(Event::Changed(path));
        }
    }
}

impl Inbox {
    pub(super) fn stopped(&self) -> bool {
        *self.stop.borrow()
    }

    /// Whether there is nothing to look at.
    pub(super) fn quiet(&self) -> bool {
        self.first.is_none() && self.events.is_empty() && !self.lost.load(Ordering::SeqCst)
    }

    /// Resolves when the task should end, also when nobody can tell it to.
    pub(super) async fn until_stopped(&self) {
        let mut stop = self.stop.clone();
        if stop.wait_for(|stop| *stop).await.is_err() {
            tracing::debug!("a folder's task has no owner any more and ends");
        }
    }

    /// Resolves when there is something to look at, or the task should end.
    pub(super) async fn until_told(&mut self) {
        let mut stop = self.stop.clone();
        tokio::select! {
            _ = stop.wait_for(|stop| *stop) => {}
            event = self.events.recv() => match event {
                Some(event) => self.first = Some(event),
                // The task holds a reporter itself, so this does not happen.
                None => tracing::warn!("nobody can report changes in a folder any more"),
            },
        }
    }

    /// Resolves when someone asks for a look, or the task should end. Forgets
    /// the reports of changes before that, so everything has to be checked next.
    pub(super) async fn until_asked(&mut self) {
        let mut stop = self.stop.clone();
        let asked = async {
            let mut next = self.first.take();
            while !matches!(next, Some(Event::Look)) {
                next = self.events.recv().await;
                if next.is_none() {
                    // The task holds a reporter itself, so this does not happen.
                    tracing::warn!("nobody can ask for a look at a folder any more");
                    std::future::pending::<()>().await;
                }
            }
        };
        tokio::select! {
            _ = stop.wait_for(|stop| *stop) => {}
            () = asked => {}
        }
    }

    /// The places to check for everything the task was told so far.
    pub(super) fn places(&mut self) -> BTreeSet<String> {
        let mut places = BTreeSet::new();
        let mut next = self.first.take().or_else(|| self.events.try_recv().ok());
        while let Some(event) = next {
            places.insert(match event {
                Event::Look => String::new(),
                Event::Changed(path) => path,
            });
            next = self.events.try_recv().ok();
        }
        if self.lost.swap(false, Ordering::SeqCst) || places.len() > MAX_PLACES {
            return BTreeSet::from([String::new()]);
        }
        // A place inside another one is checked with it.
        let all: Vec<String> = places.iter().cloned().collect();
        places.retain(|path| !all.iter().any(|other| other != path && within(path, other)));
        places
    }
}

#[cfg(test)]
mod tests {
    use futures_util::FutureExt as _;

    use super::*;

    #[tokio::test]
    async fn too_many_reports_lead_to_a_check_of_everything() {
        let (_stop, stopping) = watch::channel(false);
        let (report, mut inbox) = channel(stopping);
        report
            .excluded
            .store(Arc::new(BTreeSet::from(["target".to_owned()])));
        report.changed("target/x".into());
        assert!(inbox.quiet());
        for n in 0..5000 {
            report.changed(format!("f{n}"));
        }
        inbox.until_told().await;
        assert!(!inbox.quiet());
        assert_eq!(inbox.places(), BTreeSet::from([String::new()]));
        assert!(inbox.quiet());

        report.changed("a/b".into());
        report.changed("a".into());
        report.changed("c".into());
        inbox.until_told().await;
        let places = inbox.places();
        assert_eq!(places, BTreeSet::from(["a".to_owned(), "c".to_owned()]));
    }

    #[tokio::test]
    async fn only_a_request_or_the_end_stops_waiting_for_one() {
        let (stop, stopping) = watch::channel(false);
        let (report, mut inbox) = channel(stopping);
        report.changed("a".into());
        inbox.until_told().await;
        report.changed("b".into());
        assert!(inbox.until_asked().now_or_never().is_none());
        report.send(Event::Look);
        assert!(inbox.until_asked().now_or_never().is_some());
        assert!(inbox.until_asked().now_or_never().is_none());
        stop.send_replace(true);
        assert!(inbox.until_asked().now_or_never().is_some());
    }
}
