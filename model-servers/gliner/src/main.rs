//! `ferrosa-gliner-server`: options and start-up.
use clap::Parser;
use gliner_server::files::Export;
use gliner_server::runtime;
use gliner_server::service::Extractor;
use model_http::ServerArgs;
use std::path::PathBuf;
use std::process::ExitCode;

/// Port when --listen is not given.
const PORT: u16 = 8791;

/// Serve GLiNER entity and relation extraction at POST /v1/ner.
///
/// Listens on 127.0.0.1:8791 unless told otherwise. Runs on the CPU with an
/// ONNX Runtime library that you install yourself.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// Directory with the FP16 ONNX export of GLiNER2.5 or GLiNER2
    #[arg(long, value_name = "DIR")]
    model: PathBuf,
    /// ONNX Runtime library, 1.17 or newer. Defaults to where Homebrew or a
    /// Linux package puts it
    #[arg(long, value_name = "FILE", env = "ORT_DYLIB_PATH")]
    onnxruntime: Option<PathBuf>,
    /// Model name that requests must use. Defaults to gliner2.5-multi-v1 or
    /// gliner2-multi-v1, by the export
    #[arg(long, value_name = "NAME")]
    model_name: Option<String>,
    /// `sha256sum` list for an export other than the published ones
    #[arg(long, value_name = "FILE", requires = "model_name")]
    checksums: Option<PathBuf>,
    /// CPU threads for inference
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u16).range(1..=256))]
    threads: u16,
    #[command(flatten)]
    server: ServerArgs,
}

fn main() -> ExitCode {
    // SAFETY: this is the first statement of `main`, so no other thread runs.
    unsafe { runtime::set_environment() };
    let Args {
        model,
        onnxruntime,
        model_name,
        checksums,
        threads,
        server,
    } = Args::parse();
    model_http::run(server, PORT, || {
        let export = Export::find(&model, checksums.as_deref())?;
        runtime::load(onnxruntime.as_deref())?;
        Ok(Extractor::new(model_name, export, threads.into()))
    })
}
