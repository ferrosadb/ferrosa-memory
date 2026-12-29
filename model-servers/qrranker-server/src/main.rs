//! `ferrosa-qrranker-server`: options and start-up.
mod service;

use clap::Parser;
use model_engine::qr::{QrRanker, Style};
use model_http::ServerArgs;
use std::path::PathBuf;
use std::process::ExitCode;

/// Port when --listen is not given.
const PORT: u16 = 8793;

/// Serve listwise reranking with QRRanker at POST /v1/rerank.
///
/// Listens on 127.0.0.1:8793 unless told otherwise. Needs a GPU.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Directory with the QRRanker model
    #[arg(long, value_name = "DIR")]
    model: PathBuf,
    /// Model name that requests must use
    #[arg(long, value_name = "NAME", default_value = "qrranker")]
    model_name: String,
    /// The documents begin with a title, speaker or date and a colon, as the
    /// ones from Ferrosa Memory do. Without this they are plain text
    #[arg(long)]
    titled: bool,
    #[command(flatten)]
    server: ServerArgs,
}

fn main() -> ExitCode {
    let Args {
        model,
        model_name,
        titled,
        server,
    } = Args::parse();
    model_http::run(server, PORT, || {
        QrRanker::available()?;
        let style = if titled {
            Style::Titled
        } else {
            Style::Untitled
        };
        Ok(service::Ranker::new(model_name, model, style))
    })
}
