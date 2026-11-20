//! HTTP remotes: the `remote` kind of memory server.
//!
//! Remotes live in the server registry (`config/servers.toml`, see
//! [`crate::servers`]) beside the default and the names of every other kind,
//! so `fmem remote set <n> default` and `fmem set default <n>` are one
//! operation on one model. Before schema 2 they had a file of their own,
//! `config/remotes.toml`, whose default nothing read; that file is migrated.
//!
//! Correctness: Correct when one URL is one remote, its name never collides
//! with another server's id or name, and removing it removes its default and
//! name with it.
//! Last revised: 2026-10-15
//! Last changed: Moved onto the unified server registry (t_982b7c43).

use std::path::Path;

use anyhow::{Result, bail};

use crate::servers::{self, Kind, Remote};

/// Add a remote endpoint, or update the one already recorded for that URL.
///
/// Adding the same host twice updates the existing entry rather than appending a
/// second row naming the same server. Hostnames are stored as HTTPS URLs; an
/// explicit `--name` becomes the remote's name, and only an explicit one may
/// rename an existing remote.
///
/// Returns the canonical URL, so a caller can then contact that gateway.
///
/// # Errors
///
/// A malformed URL, a name another server already has or is, or a registry
/// that cannot be read or written.
pub fn add(root: &Path, host: &str, name: Option<&str>) -> Result<String> {
    let url = servers::normalize_remote_url(host)?;
    let canonical = url.to_string();
    let id = servers::remote_id(&url);
    let explicit = name.map(str::trim).filter(|n| !n.is_empty());

    let mut registry = servers::load(root)?;
    let inventory = servers::inventory(root, &registry)?;
    if let Some(explicit) = explicit {
        servers::check_name(&inventory, &id, explicit)?;
    }
    let host_name = url.host_str().unwrap_or_default().to_owned();

    match registry.remotes.iter().find(|r| r.id == id) {
        Some(existing) if existing.url != canonical => bail!(
            "{id} is already {}; remove it first to point it at {canonical}",
            existing.url
        ),
        Some(_) => {
            let previous = registry.names.get(&id).cloned();
            if let Some(explicit) = explicit
                && previous.as_deref() != Some(explicit)
            {
                registry.names.insert(id.clone(), explicit.to_owned());
                servers::save(root, &registry)?;
                println!("Updated remote '{explicit}' ({canonical}), id {id}.");
            } else {
                let shown = previous.unwrap_or(host_name);
                println!("Remote '{shown}' is already configured ({canonical}), id {id}.");
            }
        }
        None => {
            registry.remotes.push(Remote {
                id: id.clone(),
                url: canonical.clone(),
            });
            if let Some(explicit) = explicit {
                registry.names.insert(id.clone(), explicit.to_owned());
            }
            servers::save(root, &registry)?;
            let shown = explicit.map_or(host_name, str::to_owned);
            println!("Added remote '{shown}' ({canonical}), id {id}.");
        }
    }
    Ok(canonical)
}

/// Make a configured server the default. Kept for `fmem remote set <n> default`.
///
/// # Errors
///
/// See [`servers::set_default`].
pub fn set_default(root: &Path, selector: &str) -> Result<()> {
    servers::set_default(root, selector, None)
}

/// Remove a configured remote endpoint, with its name and, if it was the
/// default, the default — so a stale default cannot outlive the server it named.
///
/// # Errors
///
/// The selector is not exactly one remote, or the registry cannot be written.
pub fn remove(root: &Path, selector: &str) -> Result<()> {
    let mut registry = servers::load(root)?;
    let inventory = servers::inventory(root, &registry)?;
    let chosen = servers::select(&inventory, selector)?;
    let Kind::Remote { url, .. } = &chosen.kind else {
        bail!(
            "{} is a {} server, not a remote; `fmem remote remove` removes only remotes",
            chosen.id,
            chosen.kind_name()
        );
    };
    let id = chosen.id.clone();
    let url = url.clone();
    registry.remotes.retain(|r| r.id != id);
    let name = registry.names.remove(&id);
    let was_default = registry.default.as_ref().is_some_and(|d| d.server == id);
    if was_default {
        registry.default = None;
    }
    servers::save(root, &registry)?;

    println!(
        "Removed remote '{}' ({url}).",
        name.as_deref().unwrap_or(id.as_str())
    );
    if was_default {
        println!(
            "It was the default; no default memory server is set now. Choose one with \
             `fmem set default <id|name>`."
        );
    }
    if registry.remotes.is_empty() {
        println!("No remote memory systems configured.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_and_select_remotes_persists_default() {
        let temp = tempfile::tempdir().unwrap();
        add(temp.path(), "mac-memory.example", None).unwrap();
        add(temp.path(), "http://gpu-memory.local:8080", Some("gpu")).unwrap();
        set_default(temp.path(), "gpu").unwrap();

        let registry = servers::load(temp.path()).unwrap();
        assert_eq!(
            registry.default.map(|d| d.server).as_deref(),
            Some("remote:gpu-memory.local:8080")
        );
        assert_eq!(registry.remotes.len(), 2);
        assert_eq!(
            registry
                .names
                .get("remote:gpu-memory.local:8080")
                .map(String::as_str),
            Some("gpu")
        );
    }

    #[test]
    fn host_can_select_its_remote() {
        let temp = tempfile::tempdir().unwrap();
        add(temp.path(), "mac-memory.example", None).unwrap();
        set_default(temp.path(), "mac-memory.example").unwrap();
        assert_eq!(
            servers::load(temp.path())
                .unwrap()
                .default
                .map(|d| d.server)
                .as_deref(),
            Some("remote:mac-memory.example")
        );
    }

    #[test]
    fn rejects_credentials_and_clashing_names() {
        let temp = tempfile::tempdir().unwrap();
        assert!(add(temp.path(), "https://user:secret@example.com", None).is_err());
        add(temp.path(), "mac-memory.example", Some("mac")).unwrap();
        assert!(add(temp.path(), "gpu-memory.example", Some("MAC")).is_err());
        assert!(
            add(
                temp.path(),
                "gpu-memory.example",
                Some("remote:mac-memory.example")
            )
            .is_err()
        );
    }

    /// The same host added twice updates the one entry, it does not append a
    /// second row naming the same server.
    #[test]
    fn the_same_host_added_twice_updates_rather_than_duplicates() {
        let temp = tempfile::tempdir().unwrap();
        add(temp.path(), "mac-memory.example", None).unwrap();
        add(temp.path(), "mac-memory.example", Some("studio")).unwrap();

        let registry = servers::load(temp.path()).unwrap();
        assert_eq!(registry.remotes.len(), 1);
        assert_eq!(
            registry
                .names
                .get("remote:mac-memory.example")
                .map(String::as_str),
            Some("studio")
        );
    }

    /// A second add of the same host with no new name leaves the existing one.
    #[test]
    fn re_adding_a_host_keeps_a_name_it_was_given() {
        let temp = tempfile::tempdir().unwrap();
        add(temp.path(), "mac-memory.example", Some("studio")).unwrap();
        add(temp.path(), "https://mac-memory.example/", None).unwrap();

        let registry = servers::load(temp.path()).unwrap();
        assert_eq!(registry.remotes.len(), 1);
        assert_eq!(
            registry
                .names
                .get("remote:mac-memory.example")
                .map(String::as_str),
            Some("studio")
        );
    }

    /// Removing the default clears it, and the name goes with the remote.
    #[test]
    fn removing_the_default_remote_clears_the_default_and_its_name() {
        let temp = tempfile::tempdir().unwrap();
        add(temp.path(), "mac-memory.example", Some("studio")).unwrap();
        set_default(temp.path(), "studio").unwrap();
        remove(temp.path(), "studio").unwrap();
        let registry = servers::load(temp.path()).unwrap();
        assert!(registry.default.is_none());
        assert!(registry.names.is_empty());
        assert!(registry.remotes.is_empty());
    }
}
