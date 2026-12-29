//! The HTTP shell the standalone model servers share.
//!
//! A server implements [`Service`]: how to load its model, how to check a
//! request, how to answer one. This crate does the rest:
//!
//! - One thread owns the model. It loads it, runs every request and drops it,
//!   so a model needs no locks and need not be `Send`.
//! - A bounded queue sits in front of that thread. A request that finds it
//!   full gets 503 with `Retry-After`. A caller that hung up while it was
//!   queued is skipped.
//! - Without a bearer token the server listens on loopback only.
//! - Every error is `{"error":{"code","message"}}` with a 4xx or 5xx status. A
//!   panic is a 500, and the model is loaded again before the next request.
//! - `GET /healthz` names the model, its backend and its revision. It answers
//!   200 when requests are accepted and 503 while the model loads.
//! - Logs never hold request text, panic messages (which can quote it) or the
//!   token. Error details go to the caller only.
//! - Connections are limited in number. Each carries one request, and callers
//!   have a limited time to send it and to receive the reply. A stop waits for the
//!   running request, and two seconds at most for callers.
//!
//! Requests must be `application/json`. A web page cannot send that to a
//! loopback server without a CORS preflight, and this server grants none. A page
//! whose own name was made to point at this machine needs no preflight, so
//! without a token the `Host` header has to name this machine.
//!
//! ```no_run
//! use model_http::{Failure, Identity, Loaded, ServerArgs, Service};
//!
//! #[derive(serde::Deserialize)]
//! struct Ask { model: Option<String>, text: String }
//! struct Length;
//!
//! impl Service for Length {
//!     const PATH: &'static str = "/v1/length";
//!     const BODY_BYTES: usize = 64 << 10;
//!     type Request = Ask;
//!     type Reply = serde_json::Value;
//!     type Model = ();
//!
//!     fn name(&self) -> &str { "length" }
//!     fn load(&self) -> anyhow::Result<Loaded<()>> {
//!         let identity = Identity { backend: "cpu".into(), revision: "1".into() };
//!         Ok(Loaded { model: (), identity })
//!     }
//!     fn requested(request: &Ask) -> Option<&str> { request.model.as_deref() }
//!     fn check(&self, request: &Ask) -> Result<(), Failure> {
//!         if request.text.is_empty() {
//!             return Err(Failure::invalid("text is empty"));
//!         }
//!         Ok(())
//!     }
//!     fn infer(&self, _: &mut (), request: Ask) -> Result<Self::Reply, Failure> {
//!         Ok(serde_json::json!({"length": request.text.len()}))
//!     }
//! }
//!
//! #[derive(clap::Parser)]
//! struct Args { #[command(flatten)] server: ServerArgs }
//!
//! fn main() -> std::process::ExitCode {
//!     let args = <Args as clap::Parser>::parse();
//!     model_http::run(args.server, 8790, || Ok(Length))
//! }
//! ```

mod connections;
mod failure;
mod routes;
mod run;
mod server;
#[cfg(feature = "testing")]
pub mod testing;
mod token;
mod worker;

pub use failure::Failure;
pub use run::{ServerArgs, report_panics_without_text, run};
pub use server::{Config, Server};
pub use token::Token;

use serde::{Serialize, de::DeserializeOwned};

/// What the loaded model is, for `/healthz`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Identity {
    /// Where inference runs, such as `cpu`, `metal` or `cuda`.
    pub backend: String,
    /// The checksum or revision of the weights that were loaded.
    pub revision: String,
}

/// A model that is ready to answer.
pub struct Loaded<M> {
    pub model: M,
    pub identity: Identity,
}

/// One model behind one `POST` route.
pub trait Service: Send + Sync + 'static {
    /// The route, such as `/v1/ner`.
    const PATH: &'static str;
    /// Largest request body. A larger one is a 413.
    const BODY_BYTES: usize;
    type Request: DeserializeOwned + Send + 'static;
    /// JSON has no infinity or NaN: check scores before building a reply, or
    /// they reach the caller as `null`.
    type Reply: Serialize + Send + 'static;
    /// Made, used and dropped on the inference thread.
    type Model: 'static;

    /// The model name callers ask for. Known before the model is loaded.
    fn name(&self) -> &str;

    /// Load the model. Runs on the inference thread, at startup and again
    /// after a panic.
    ///
    /// # Errors
    ///
    /// The server stops with this error, so it should name the file at fault.
    fn load(&self) -> anyhow::Result<Loaded<Self::Model>>;

    /// The model name in the request. A name other than [`Self::name`] is
    /// refused, so a caller never gets another model's answer. `None` takes
    /// whatever this server runs.
    fn requested(request: &Self::Request) -> Option<&str>;

    /// Refuse a request before it takes a place in the queue. Runs on the
    /// network threads, so keep it to counting and measuring.
    ///
    /// # Errors
    ///
    /// [`Failure::invalid`] or [`Failure::too_large`].
    fn check(&self, request: &Self::Request) -> Result<(), Failure>;

    /// Answer one request on the inference thread.
    ///
    /// # Errors
    ///
    /// [`Failure::too_large`] when only the tokenizer can tell the input does
    /// not fit, [`Failure::model`] when inference fails. Never return an empty
    /// reply in place of an error.
    fn infer(
        &self,
        model: &mut Self::Model,
        request: Self::Request,
    ) -> Result<Self::Reply, Failure>;
}
