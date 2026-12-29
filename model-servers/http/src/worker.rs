//! The one thread that owns the model.
use crate::{Failure, Identity, Loaded, Service};
use anyhow::{Context, Result, anyhow};
use axum::http::StatusCode;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, oneshot, watch};

/// The main thread's usual size. Threads get less by default.
const STACK_BYTES: usize = 8 << 20;

/// What the server can do right now. `Stopping` is final.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Phase {
    Loading,
    Ready(Identity),
    Stopping,
}

pub(crate) struct Job<S: Service> {
    pub request: S::Request,
    pub reply: oneshot::Sender<Result<S::Reply, Failure>>,
}

/// Why the thread stopped taking jobs.
enum Pause {
    Closed,
    Panicked,
}

/// Start the thread. The receiver gets its result when it ends: `Ok` once the
/// queue is closed, an error when the model cannot be loaded.
pub(crate) fn spawn<S: Service>(
    service: Arc<S>,
    queue: mpsc::Receiver<Job<S>>,
    phase: watch::Sender<Phase>,
) -> Result<oneshot::Receiver<Result<()>>> {
    let (ended, end) = oneshot::channel();
    std::thread::Builder::new()
        .name("inference".into())
        .stack_size(STACK_BYTES)
        .spawn(move || {
            let result = work(&*service, queue, &phase);
            if ended.send(result).is_err() {
                tracing::warn!("the inference thread outlived the server");
            }
        })
        .context("starting the inference thread")?;
    Ok(end)
}

fn work<S: Service>(
    service: &S,
    mut queue: mpsc::Receiver<Job<S>>,
    phase: &watch::Sender<Phase>,
) -> Result<()> {
    loop {
        let Loaded { mut model, .. } = load(service, phase)?;
        match answer(service, &mut model, &mut queue, phase) {
            Pause::Closed => return Ok(()),
            Pause::Panicked => {
                tracing::error!("inference panicked; loading the model again");
                enter(phase, Phase::Loading);
            }
        }
    }
}

fn load<S: Service>(service: &S, phase: &watch::Sender<Phase>) -> Result<Loaded<S::Model>> {
    let start = Instant::now();
    let loaded = catch_unwind(AssertUnwindSafe(|| service.load()))
        .map_err(|_| anyhow!("loading panicked"))?
        .with_context(|| format!("loading the model {}", service.name()))?;
    let Identity { backend, revision } = &loaded.identity;
    let ms = start.elapsed().as_millis();
    tracing::info!(model = service.name(), %backend, %revision, ms, "model loaded");
    enter(phase, Phase::Ready(loaded.identity.clone()));
    Ok(loaded)
}

/// Change the phase unless the server is already stopping.
fn enter(phase: &watch::Sender<Phase>, next: Phase) {
    phase.send_if_modified(|now| {
        let changes = *now != Phase::Stopping;
        if changes {
            *now = next;
        }
        changes
    });
}

fn answer<S: Service>(
    service: &S,
    model: &mut S::Model,
    queue: &mut mpsc::Receiver<Job<S>>,
    phase: &watch::Sender<Phase>,
) -> Pause {
    let mut failing = false;
    while let Some(Job { request, reply }) = queue.blocking_recv() {
        if reply.is_closed() {
            continue; // The caller hung up while this was queued.
        }
        let stopping = *phase.borrow() == Phase::Stopping;
        let result = if stopping {
            Ok(Err(Failure::unavailable(
                "stopping",
                "the server is shutting down",
            )))
        } else {
            catch_unwind(AssertUnwindSafe(|| service.infer(model, request)))
        };
        let (result, panicked) = match result {
            Ok(result) => {
                failing = note(&result, failing);
                (result, false)
            }
            Err(_) => (Err(Failure::panicked()), true),
        };
        if reply.send(result).is_err() {
            tracing::debug!("a caller hung up during inference");
        }
        if panicked {
            return Pause::Panicked;
        }
    }
    Pause::Closed
}

/// Log when the model starts failing and when it recovers, not every failure.
/// A refused request says nothing about the model.
fn note<T>(result: &Result<T, Failure>, failing: bool) -> bool {
    match result {
        Ok(_) if failing => {
            tracing::info!("inference is working again");
            false
        }
        Err(failure) if failure.status() == StatusCode::INTERNAL_SERVER_ERROR => {
            if !failing {
                tracing::error!(reason = failure.reason(), "inference started failing");
            }
            true
        }
        _ => failing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers with its input and counts the calls in its model.
    struct Echo;

    impl Service for Echo {
        const PATH: &'static str = "/v1/echo";
        const BODY_BYTES: usize = 1024;
        type Request = u32;
        type Reply = u32;
        type Model = Vec<u32>;

        fn name(&self) -> &str {
            "echo"
        }
        fn load(&self) -> Result<Loaded<Vec<u32>>> {
            unreachable!("the test makes the model")
        }
        fn requested(_: &u32) -> Option<&str> {
            None
        }
        fn check(&self, _: &u32) -> Result<(), Failure> {
            Ok(())
        }
        fn infer(&self, model: &mut Vec<u32>, request: u32) -> Result<u32, Failure> {
            model.push(request);
            Ok(request)
        }
    }

    #[test]
    fn a_caller_that_hung_up_is_skipped() {
        let (jobs, mut queue) = mpsc::channel(2);
        let (phase, _watching) = watch::channel(Phase::Loading);
        let mut answers = Vec::new();
        for request in [1, 2] {
            let (reply, answer) = oneshot::channel();
            assert!(jobs.try_send(Job { request, reply }).is_ok());
            answers.push(answer);
        }
        answers.remove(0).close();
        drop(jobs);
        let mut model = Vec::new();
        let end = answer(&Echo, &mut model, &mut queue, &phase);
        assert!(matches!(end, Pause::Closed));
        assert_eq!(model, [2]);
        assert_eq!(answers.remove(0).blocking_recv().unwrap().unwrap(), 2);
    }

    #[test]
    fn stopping_is_final() {
        let (phase, watching) = watch::channel(Phase::Stopping);
        enter(&phase, Phase::Loading);
        assert_eq!(*watching.borrow(), Phase::Stopping);
    }
}
