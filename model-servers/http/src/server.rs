//! Binding, serving and stopping.
use crate::routes::{self, Shared};
use crate::worker::{self, Phase};
use crate::{Service, Token};
use anyhow::{Context, Result, anyhow, ensure};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

/// How long running requests may take to finish after a stop.
const GRACE: Duration = Duration::from_secs(30);

pub struct Config {
    pub listen: SocketAddr,
    /// Required unless `listen` is a loopback address.
    pub token: Option<Token>,
    /// Requests that may wait behind the running one.
    pub queue: usize,
}

/// A server that holds its port and has not started its model yet.
pub struct Server {
    listener: TcpListener,
    address: SocketAddr,
    config: Config,
}

impl Server {
    /// Take the port.
    ///
    /// # Errors
    ///
    /// The address is reachable from other machines and there is no token, the
    /// queue has no room, or the port cannot be bound.
    pub async fn bind(config: Config) -> Result<Self> {
        let listen = config.listen;
        ensure!(
            listen.ip().is_loopback() || config.token.is_some(),
            "{listen} is not a loopback address; give --token-file to listen there"
        );
        ensure!(config.queue > 0, "the queue needs room for one request");
        let listener = TcpListener::bind(listen)
            .await
            .with_context(|| format!("listening on {listen}"))?;
        let address = listener.local_addr()?;
        Ok(Self {
            listener,
            address,
            config,
        })
    }

    /// The bound address, with the real port when port 0 was asked for.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Load the model and answer requests until `stop` completes. Then the
    /// running request finishes, waiting ones get 503, and this returns.
    ///
    /// # Errors
    ///
    /// The model cannot be loaded, or requests were still running 30 seconds
    /// after `stop`.
    pub async fn serve<S: Service>(self, service: S, stop: impl Future<Output = ()>) -> Result<()> {
        let service = Arc::new(service);
        let (jobs, queue) = mpsc::channel(self.config.queue);
        let (phase, watching) = watch::channel(Phase::Loading);
        let mut worker = worker::spawn(service.clone(), queue, phase.clone())?;
        let router = routes::router(Shared {
            service,
            token: self.config.token,
            phase: watching.clone(),
            queue: jobs,
        });
        let http = axum::serve(self.listener, router).with_graceful_shutdown(stopping(watching));
        let http = tokio::spawn(http.into_future());

        let died = tokio::select! {
            () = stop => None,
            end = &mut worker => Some(end),
        };
        phase.send_replace(Phase::Stopping);
        let finish = async {
            http.await.context("the HTTP task panicked")??;
            match died {
                Some(end) => match end.context("the inference thread died")? {
                    Err(error) => Err(error),
                    Ok(()) => Err(anyhow!("the inference thread stopped on its own")),
                },
                None => worker.await.context("the inference thread died")?,
            }
        };
        tokio::time::timeout(GRACE, finish)
            .await
            .with_context(|| format!("still busy {} s after the stop", GRACE.as_secs()))?
    }
}

async fn stopping(mut phase: watch::Receiver<Phase>) {
    let gone = phase.wait_for(|now| *now == Phase::Stopping).await.is_err();
    if gone {
        tracing::error!("the server went away without stopping; closing connections");
    }
}
