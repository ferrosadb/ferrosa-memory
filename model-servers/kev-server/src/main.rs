//! `ferrosa-kev-server`: options and start-up.
mod service;

use anyhow::ensure;
use clap::Parser;
use model_engine::kev::{self, Options};
use model_http::ServerArgs;
use std::path::PathBuf;
use std::process::ExitCode;

/// Port when --listen is not given.
const PORT: u16 = 8792;

/// Serve calibrated yes/no decisions of Kev-9B at POST /v1/systemone.
///
/// Listens on 127.0.0.1:8792 unless told otherwise.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Directory with the 4-bit Kev-9B export
    #[arg(long, value_name = "DIR")]
    model: PathBuf,
    /// Model name that requests must use
    #[arg(long, value_name = "NAME", default_value = "kev-9b")]
    model_name: String,
    /// Run on the CPU. Slow: a long request takes a minute or more
    #[arg(long)]
    cpu: bool,
    /// Round as stock MLX does, to get the scores of Kev's own MLX server
    #[arg(long, conflicts_with = "cpu")]
    mlx_rounding: bool,
    #[command(flatten)]
    server: ServerArgs,
}

fn main() -> ExitCode {
    let Args {
        model,
        model_name,
        cpu,
        mlx_rounding,
        server,
    } = Args::parse();
    model_http::run(server, PORT, || {
        ensure!(
            cpu || kev::GPU,
            "this program was built without a GPU backend: build it with --features metal on \
             Apple Silicon or --features cuda on Linux, or pass --cpu to run slowly"
        );
        let options = Options { cpu, mlx_rounding };
        Ok(service::Decider::new(model_name, model, options))
    })
}
