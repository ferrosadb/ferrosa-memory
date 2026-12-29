//! What every server's `main` does: options, logging, signals, exit status.
use crate::{Config, Server, Service, Token};
use anyhow::{Context, Result, anyhow};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::ExitCode;
use tokio::signal::unix::{SignalKind, signal};

/// Options every server takes. Add them with `#[command(flatten)]`.
#[derive(Debug, clap::Args)]
pub struct ServerArgs {
    /// Address to listen on. Defaults to 127.0.0.1 and this server's own port.
    /// Any address other than loopback needs --token-file
    #[arg(long, value_name = "IP:PORT")]
    listen: Option<SocketAddr>,
    /// File (mode 0600) with the bearer token callers must send
    #[arg(long, value_name = "FILE")]
    token_file: Option<PathBuf>,
    /// Requests that may wait behind the running one
    #[arg(long, default_value_t = 32, value_parser = clap::value_parser!(u16).range(1..=1024))]
    queue: u16,
}

impl ServerArgs {
    fn config(self, port: u16) -> Result<Config> {
        let listen = self.listen;
        Ok(Config {
            listen: listen.unwrap_or_else(|| (Ipv4Addr::LOCALHOST, port).into()),
            token: self
                .token_file
                .as_deref()
                .map(Token::from_file)
                .transpose()?,
            queue: self.queue.into(),
        })
    }
}

/// Run a server until SIGINT or SIGTERM. The running request may finish first,
/// and a second signal does not wait for it. `service` is called once, before the
/// port is taken, so it can refuse to start.
///
/// The log goes to standard error and has no level to raise: more detail could
/// only come from libraries that do not know what is private.
pub fn run<S: Service>(
    args: ServerArgs,
    port: u16,
    service: impl FnOnce() -> Result<S>,
) -> ExitCode {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_target(false)
        .with_max_level(tracing::Level::INFO)
        .init();
    report_panics_without_text();
    match start(args, port, service) {
        Ok(()) => {
            tracing::info!("stopped");
            ExitCode::SUCCESS
        }
        Err(error) => {
            tracing::error!("{error:#}");
            ExitCode::FAILURE
        }
    }
}

fn start<S: Service>(
    args: ServerArgs,
    port: u16,
    service: impl FnOnce() -> Result<S>,
) -> Result<()> {
    let config = args.config(port)?;
    let service = service()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2) // They only move bytes; the model has its own thread.
        .enable_all()
        .build()
        .context("starting the runtime")?;
    runtime.block_on(async {
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let server = Server::bind(config).await?;
        tracing::info!(
            "listening on http://{} for model {}",
            server.address(),
            service.name()
        );
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let signals = async {
            let mut signal = async || {
                tokio::select! {
                    _ = interrupt.recv() => {}
                    _ = terminate.recv() => {}
                }
            };
            signal().await;
            tracing::info!("stopping after the running request; a second signal stops at once");
            if stop.send(()).is_err() {
                tracing::debug!("the server has already ended");
            }
            signal().await;
        };
        let stopped = async {
            if stopped.await.is_err() {
                tracing::debug!("nothing listens for signals");
            }
        };
        tokio::select! {
            served = server.serve(service, stopped) => served,
            () = signals => Err(anyhow!("stopped by a second signal")),
        }
    })
}

/// Log where a panic happened and not its message. Rust's own messages can
/// quote the string that was being sliced, which here is a caller's text.
pub fn report_panics_without_text() {
    std::panic::set_hook(Box::new(|info| {
        let at = info.location().map(ToString::to_string);
        tracing::error!(at = at.unwrap_or_default(), "panic");
    }));
}
