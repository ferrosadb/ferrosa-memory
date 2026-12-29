//! Why a request got no answer.

/// A server maps these to 400, 413 and 500.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The request asks for something impossible. Nothing ran.
    #[error("{0}")]
    Invalid(String),
    /// The request does not fit the model. Nothing ran and nothing was cut.
    #[error("{what} needs {tokens} tokens; the limit is {limit}")]
    TooLong {
        what: &'static str,
        tokens: usize,
        limit: usize,
    },
    /// The model or its device failed.
    #[error("{0:#}")]
    Model(#[from] anyhow::Error),
}
