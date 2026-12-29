//! Finding and loading the ONNX Runtime shared library.
//!
//! The library is not part of this program. It is loaded by path before the
//! server takes its port, so a missing one stops the start with instructions.
use anyhow::{Context, Result, ensure};
use memchr::memmem;
use std::path::{Path, PathBuf};

/// The library reads its device from this variable, and without it tries CUDA
/// first and silently runs on the CPU when that fails.
const DEVICE: &str = "GLINER2_DEVICE";

/// The official ONNX Runtime builds for macOS and Linux report to Microsoft
/// since 1.29, unless this is set when the library creates its environment. It
/// is read once, before anything is sent or written. The call that turns
/// events off comes too late: a first event may be on its way by then.
const TELEMETRY: &str = "ORT_DISABLE_TELEMETRY";
/// Part of the address a build with telemetry reports to.
const COLLECTOR: &str = "events.data.microsoft.com";

#[cfg(target_os = "macos")]
const USUAL_PLACES: &[&str] = &[
    "/opt/homebrew/lib/libonnxruntime.dylib",
    "/usr/local/lib/libonnxruntime.dylib",
];
#[cfg(not(target_os = "macos"))]
const USUAL_PLACES: &[&str] = &[
    "/usr/local/lib/libonnxruntime.so",
    "/usr/lib/libonnxruntime.so",
    "/usr/lib64/libonnxruntime.so",
    "/usr/lib/x86_64-linux-gnu/libonnxruntime.so",
    "/usr/lib/aarch64-linux-gnu/libonnxruntime.so",
];

const HELP: &str = "ONNX Runtime 1.17 or newer is needed and is installed separately. \
On macOS run `brew install onnxruntime`. On Linux unpack an archive from \
https://github.com/microsoft/onnxruntime/releases and give its \
lib/libonnxruntime.so with --onnxruntime";

/// Set what the libraries read from the environment: no telemetry, and
/// inference on the CPU, the one device this server is tested with. Values the
/// user gave are replaced.
///
/// # Safety
///
/// Call this first in `main`. No other thread may exist.
pub unsafe fn set_environment() {
    for (name, value) in [(TELEMETRY, "1"), (DEVICE, "cpu")] {
        // SAFETY: the caller guarantees that no other thread runs, so none can
        // read the environment while it changes.
        unsafe { std::env::set_var(name, value) };
    }
}

/// Refuse to load a model that would not run where `/healthz` says it does.
pub(crate) fn check_device() -> Result<()> {
    let device = std::env::var(DEVICE);
    ensure!(device.as_deref() == Ok("cpu"), "{DEVICE} is not cpu");
    Ok(())
}

/// Load the library from `path`, or from where package managers put it.
/// Returns the path that was used.
///
/// # Errors
///
/// There is no library, it is older than 1.17, it cannot be kept from
/// reporting to Microsoft, or it does not load.
pub fn load(path: Option<&Path>) -> Result<PathBuf> {
    let path = locate(path, USUAL_PLACES)?;
    let library = std::fs::read(&path).with_context(|| path.display().to_string())?;
    check_telemetry(&library).with_context(|| path.display().to_string())?;
    drop(library);
    let committed = ort::init_from(&path)
        .with_context(|| format!("{}. {HELP}", path.display()))?
        .with_name("gliner")
        .with_telemetry(false)
        .commit();
    ensure!(committed, "ONNX Runtime was already set up");
    Ok(path)
}

/// Refuse a library that would report whatever this server does. Every release
/// up to 1.32 either has no telemetry or has the switch. This looks at the file
/// and not at a version, so it holds for later releases and private builds.
fn check_telemetry(library: &[u8]) -> Result<()> {
    let switch = std::env::var(TELEMETRY);
    ensure!(switch.as_deref() == Ok("1"), "{TELEMETRY} is not 1");
    let holds = |text: &str| memmem::find(library, text.as_bytes()).is_some();
    ensure!(
        !holds(COLLECTOR) || holds(TELEMETRY),
        "this ONNX Runtime sends telemetry to Microsoft and does not know {TELEMETRY}, \
         the switch that turns it off. Use another version or build"
    );
    Ok(())
}

fn locate(path: Option<&Path>, usual: &[&str]) -> Result<PathBuf> {
    if let Some(path) = path {
        // An absolute path: the loader looks beside this program first
        // for a relative one.
        return path
            .canonicalize()
            .with_context(|| format!("ONNX Runtime library {}. {HELP}", path.display()));
    }
    usual
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
        .with_context(|| format!("no ONNX Runtime library was found. {HELP}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_library_says_how_to_get_one() {
        for given in [None, Some(Path::new("/nonexistent/libonnxruntime.so"))] {
            let error = format!("{:#}", locate(given, &["/nonexistent/a"]).unwrap_err());
            assert!(error.contains("brew install onnxruntime"), "{error}");
            assert!(error.contains("--onnxruntime"), "{error}");
        }
    }
}
