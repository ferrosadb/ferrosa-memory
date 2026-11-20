//! Which enrollment, system and gateway a gateway command acts for.
//!
//! Shared by `fmem` and by any `fmem-<name>` helper it runs, so every command
//! that talks to a gateway picks the same enrollment the same way, and refuses
//! the same ambiguities.

use std::path::Path;

use anyhow::{Context, Result};

use crate::{enrollment, servers, system};
use ferrosa_memory_p2p::peer_cli;

/// What the operator named on the command line: `--console` and `--system`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Choice {
    /// The console whose enrollment to use.
    pub console: Option<String>,
    /// The memory system, by its MCP port.
    pub system: Option<u16>,
}

impl Choice {
    /// The same choice as global options, for an `fmem-<name>` helper to
    /// parse exactly as `fmem` did.
    #[must_use]
    pub fn to_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if let Some(console) = &self.console {
            args.extend(["--console".to_owned(), console.clone()]);
        }
        if let Some(system) = self.system {
            args.extend(["--system".to_owned(), system.to_string()]);
        }
        args
    }
}

/// One usable enrollment, with the key that signs for it.
pub struct SelectedEnrollment {
    /// The device key the enrollment signs with.
    pub identity: ferrosa_memory_core::remote_identity::InstanceSigningIdentity,
    /// The enrollment record.
    pub record: enrollment::EnrollmentRecord,
    /// The file the record came from, so a backfilled gateway is written back.
    pub path: std::path::PathBuf,
}

/// Which system a gateway command acts for: `--system`, else the default
/// server's system, else the only one.
pub fn system_for_gateway(
    choice: &Choice,
    root: &Path,
    registry: &servers::Registry,
) -> Result<system::MemorySystem> {
    if choice.system.is_some() {
        return Ok(system::resolve(root, choice.system)?);
    }
    if let Some(default) = &registry.default {
        let port = default
            .server
            .strip_prefix("local:")
            .or_else(|| default.server.rsplit_once('@').map(|(_, port)| port))
            .and_then(|port| port.parse::<u16>().ok());
        if let Some(port) = port {
            return Ok(system::MemorySystem {
                port,
                config_path: None,
            });
        }
    }
    Ok(system::resolve(root, None)?)
}

/// Pick the enrollment a gateway command uses.
///
/// `--console` names it; otherwise the default, when the default is one of
/// this system's enrollments; otherwise the only one. Several and no way to
/// choose is REFUSED: talking to the wrong control plane is not a detail.
pub fn select_enrollment(
    choice: &Choice,
    root: &Path,
    registry: &servers::Registry,
) -> Result<SelectedEnrollment> {
    let system = match system_for_gateway(choice, root, registry) {
        Ok(system) => system,
        Err(e) => match e.downcast_ref::<system::SystemError>() {
            Some(system::SystemError::NoneFound { .. }) => {
                anyhow::bail!("no local system is enrolled. Run `fmem login` first.")
            }
            _ => return Err(e),
        },
    };
    let key_path = system.key_path(root);
    if !key_path.exists() {
        anyhow::bail!(
            "MCP port {} has no device key. Run `fmem login --system {}` first.",
            system.port,
            system.port
        );
    }
    let identity = peer_cli::load_identity(&key_path)
        .with_context(|| format!("reading {}", key_path.display()))?;
    let fingerprint = identity.public_identity().public_key_fingerprint.0;
    let located = enrollment::load_all(root, &system, Some(&fingerprint))?;
    for broken in located.iter().filter(|l| l.problem.is_some()) {
        if let Some(problem) = &broken.problem {
            eprintln!("fmem: PROBLEM: {problem}");
        }
    }
    let usable: Vec<(&enrollment::Located, &enrollment::EnrollmentRecord)> = located
        .iter()
        .filter_map(|l| l.usable().map(|r| (l, r)))
        .collect();
    let ids = || {
        usable
            .iter()
            .map(|(_, r)| r.server_id())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let chosen = if let Some(console) = choice.console.as_deref() {
        usable
            .iter()
            .find(|(_, r)| enrollment::same_console(&r.enrollment.console_url, console))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "MCP port {} is not enrolled with {console} (it is enrolled with: {}). \
                     --console selects an enrollment here; it is never used as a gateway.",
                    system.port,
                    if usable.is_empty() {
                        "nothing".to_string()
                    } else {
                        ids()
                    }
                )
            })?
    } else if let Some(by_default) = registry
        .default
        .as_ref()
        .and_then(|d| usable.iter().find(|(_, r)| r.server_id() == d.server))
    {
        by_default
    } else {
        match usable.as_slice() {
            [] => anyhow::bail!(
                "MCP port {} is not enrolled. Run `fmem login --system {}` first.",
                system.port,
                system.port
            ),
            [one] => one,
            _ => anyhow::bail!(
                "MCP port {} is enrolled with several consoles ({}). Name one with \
                 --console <url>, or make one the default with `fmem set default <id>`.",
                system.port,
                ids()
            ),
        }
    };
    let (located, record) = chosen;
    Ok(SelectedEnrollment {
        identity,
        record: (*record).clone(),
        path: located.path.clone(),
    })
}

/// The gateway origin an enrollment's signed requests go to.
///
/// `FMEM_GATEWAY_URL` overrides the record for one command, and says so on
/// stderr. Otherwise the recorded URL. Otherwise the record's own console is
/// asked (`GET /v1/device-auth/config`) and its answer is recorded — one line
/// on stderr says so. When the console cannot answer, a refusal naming the
/// fix: there is deliberately no built-in host to fall back to.
pub async fn ensure_gateway(selected: &mut SelectedEnrollment) -> Result<String> {
    let id = selected.record.server_id();
    if let Some(value) = std::env::var("FMEM_GATEWAY_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    {
        let url = enrollment::normalize_gateway(&value)
            .map_err(|reason| anyhow::anyhow!("FMEM_GATEWAY_URL is unusable: {reason}"))?;
        eprintln!(
            "fmem: gateway {url} from FMEM_GATEWAY_URL (overrides {} recorded for {id})",
            selected.record.gateway_url.as_deref().unwrap_or("nothing")
        );
        return Ok(url);
    }
    if let Some(url) = &selected.record.gateway_url {
        return Ok(url.trim_end_matches('/').to_string());
    }
    let client = crate::http_client()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .context("building the HTTP client")?;
    match backfill_or_explain(&client, &selected.path, &selected.record).await {
        Ok(updated) => {
            let url = updated.gateway_url.clone().unwrap_or_default();
            selected.record = updated;
            Ok(url)
        }
        Err(reason) => Err(anyhow::anyhow!("{reason}")),
    }
}

/// Ask an enrollment's console for its missing gateway and record it.
///
/// Returns the updated record, or the operator-facing reason it could not be
/// filled in — which always names `fmem set gateway` as the fix.
pub async fn backfill_or_explain(
    client: &reqwest::Client,
    path: &Path,
    record: &enrollment::EnrollmentRecord,
) -> std::result::Result<enrollment::EnrollmentRecord, String> {
    let id = record.server_id();
    let console = &record.enrollment.console_url;
    let fix =
        format!("Set it with `fmem set gateway {id} <url>` (or FMEM_GATEWAY_URL for one command).");
    match enrollment::backfill_gateway(client, path, record).await {
        Ok(Some(updated)) => {
            eprintln!(
                "fmem: recorded memory gateway {} for {id}, reported by its console \
                 ({console}/v1/device-auth/config)",
                updated.gateway_url.as_deref().unwrap_or("?")
            );
            Ok(updated)
        }
        Ok(None) => Err(format!(
            "{id} has no recorded memory gateway URL, and its console {console} does not \
             report one (no /v1/device-auth/config). {fix}"
        )),
        Err(e) => Err(format!(
            "{id} has no recorded memory gateway URL, and {e}. {fix}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_choice_round_trips_as_global_options() {
        assert!(Choice::default().to_args().is_empty());
        let choice = Choice {
            console: Some("https://console.example".into()),
            system: Some(43972),
        };
        assert_eq!(
            choice.to_args(),
            ["--console", "https://console.example", "--system", "43972"]
        );
    }
}
