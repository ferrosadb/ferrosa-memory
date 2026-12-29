//! `ferrosa-gliner-server`: options and start-up.
use clap::Parser;
use gliner_server::engine::Engine;
use gliner_server::files::Export;
use gliner_server::runtime;
use gliner_server::service::Extractor;
use gliner_server::tagger::Tagger;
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
    /// Weights of the relation tagger. Without them only GLiNER finds relations
    #[arg(long, value_name = "FILE", requires = "tagger_sha256")]
    tagger: Option<PathBuf>,
    /// SHA-256 that the tagger file must have
    #[arg(long, value_name = "HEX", requires = "tagger", value_parser = checksum)]
    tagger_sha256: Option<String>,
    /// CPU threads for inference
    #[arg(long, default_value_t = 2, value_parser = clap::value_parser!(u16).range(1..=256))]
    threads: u16,
    #[command(flatten)]
    server: ServerArgs,
}

fn checksum(text: &str) -> Result<String, String> {
    let is_sha256 = text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit());
    is_sha256
        .then(|| text.to_ascii_lowercase())
        .ok_or_else(|| "not 64 hexadecimal digits".into())
}

fn main() -> ExitCode {
    // SAFETY: this is the first statement of `main`, so no other thread runs.
    unsafe { runtime::set_environment() };
    let Args {
        model,
        onnxruntime,
        model_name,
        checksums,
        tagger,
        tagger_sha256,
        threads,
        server,
    } = Args::parse();
    model_http::run(server, PORT, || {
        let export = Export::find(&model, checksums.as_deref())?;
        let tagger = tagger
            .zip(tagger_sha256)
            .map(|(file, sha256)| Tagger::open(&file, &sha256))
            .transpose()?;
        runtime::load(onnxruntime.as_deref())?;
        let load = move |export: &Export| Engine::load(export, threads.into());
        Ok(Extractor::new(model_name, export, load).with_tagger(tagger))
    })
}
