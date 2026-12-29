//! `fmem monitor`: keep whole folders in memory.
//!
//! The command writes the grant that lets a memory server read a folder
//! ([`ferrosa_memory_core::folder_monitor`]) and then runs the same worker the
//! servers run until the folder is in memory. A server that already reads
//! folders holds the worker's lock, so the command only waits for it; with no
//! server running, the command does the first import itself. Either way the
//! person sees the import end, and there is one way of importing.
//!
//! It always uses the memory configured on this computer: a server elsewhere
//! cannot read this computer's files.
//!
//! Correctness: nothing is granted before the person agreed to where the text
//! goes, and the command says so when nobody reads later changes.

mod show;

use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use clap::Subcommand;
use ferrosa_memory_core::config::{self, Config};
use ferrosa_memory_core::cql_storage::CqlStorage;
use ferrosa_memory_core::embedding::{EmbeddingClient, EmbeddingRecipe};
use ferrosa_memory_core::folder_monitor::folder::context;
use ferrosa_memory_core::folder_monitor::grants::{
    self, Grant, GrantStore, MAX_FOLDERS, Wanted, overlapping,
};
use ferrosa_memory_core::folder_monitor::ledger::{self, FolderRow, FolderState};
use ferrosa_memory_core::folder_monitor::lookup::describe_folders;
use ferrosa_memory_core::folder_monitor::select::Selection;
use ferrosa_memory_core::folder_monitor::vectors::Embedder;
use ferrosa_memory_core::folder_monitor::worker::{self, Worker};
use ferrosa_memory_core::{auth, local_tenant};
use tokio::sync::watch;
use uuid::Uuid;

use crate::servers;

/// Between two looks at how far an import is. Only the display depends on it.
const LOOK: Duration = Duration::from_secs(1);

/// What follows `fmem monitor`.
#[derive(Debug, clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct Monitor {
    /// Folders to keep in memory, with everything in them.
    #[arg(value_name = "FOLDER", required = true)]
    pub folders: Vec<PathBuf>,
    /// Read only files that match, e.g. `--files '*.md'`. Repeatable.
    #[arg(long, value_name = "GLOB")]
    pub files: Vec<String>,
    /// The tenant to store them for, when the server has more than one.
    #[arg(long, value_name = "UUID")]
    pub tenant: Option<Uuid>,
    /// Do not ask.
    #[arg(long, short = 'y')]
    pub yes: bool,
    /// Accepted for habit's sake: folders are always read with everything in them.
    #[arg(long, short = 'r', hide = true)]
    pub recursive: bool,
    #[command(subcommand)]
    pub command: Option<Action>,
}

/// What can be done with folders that were added.
#[derive(Debug, Subcommand)]
pub enum Action {
    /// Show the folders, what is stored of them and what was skipped.
    #[command(alias = "ls")]
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop reading a folder. What is stored stays and is still found.
    Pause {
        /// Its number in `fmem monitor list`, its path, or its id.
        folder: String,
    },
    /// Read a paused folder again.
    Resume {
        /// Its number in `fmem monitor list`, its path, or its id.
        folder: String,
    },
    /// Stop reading a folder and delete what is stored of it. The files stay.
    #[command(alias = "rm")]
    Remove {
        /// Its number in `fmem monitor list`, its path, or its id.
        folder: String,
        /// Do not ask.
        #[arg(long, short = 'y')]
        yes: bool,
    },
}

/// Run `fmem monitor`.
///
/// # Errors
///
/// The folder or the memory cannot be used, the answer was not yes, or the
/// import failed.
pub async fn run(root: &Path, system: Option<u16>, args: &Monitor) -> Result<()> {
    choose_config(root, system)?;
    let memory = Memory::open().await?;
    match &args.command {
        None => add(&memory, root, args).await,
        Some(Action::List { json }) => list(&memory, *json).await,
        Some(Action::Pause { folder }) => {
            let grant = memory.set(folder, Wanted::Paused).await?;
            memory.settle(&grant).await?;
            println!(
                "Paused. What is stored of {} is still found; changes are not read.",
                show::name(&grant)
            );
            Ok(())
        }
        Some(Action::Resume { folder }) => {
            let grant = memory.set(folder, Wanted::Active).await?;
            memory.follow(&[grant]).await
        }
        Some(Action::Remove { folder, yes }) => remove(&memory, folder, *yes).await,
    }
}

/// Use the config of the memory system that is meant, for the whole process.
fn choose_config(root: &Path, system: Option<u16>) -> Result<()> {
    let path = if let Some(port) = system {
        let known = crate::system::discover(root)?;
        let system = known.into_iter().find(|system| system.port == port);
        let system = system.ok_or_else(|| {
            anyhow!("no memory system with MCP port {port} is configured on this computer")
        })?;
        system.config_path
    } else if std::env::var_os(crate::agents::CONFIG_VARIABLE).is_some() {
        return Ok(());
    } else {
        let registry = servers::load(root)?;
        let Some(default) = registry.default.clone() else {
            return Ok(());
        };
        let known = servers::inventory(root, &registry)?;
        let Some(server) = known.iter().find(|server| server.id == default.server) else {
            bail!(servers::unknown_default(&default, &known));
        };
        match &server.kind {
            servers::Kind::Local { system } => system.config_path.clone(),
            servers::Kind::Remote { .. } => bail!(
                "your default memory server is {}, on another computer, which cannot read folders \
                 on this one. Run this command there, or name a memory system on this computer \
                 with --system <port>",
                servers::describe(server)
            ),
        }
    };
    config::set_config_path_override(path)
}

/// The memory configured on this computer.
struct Memory {
    config: Config,
    config_path: PathBuf,
    grants: GrantStore,
    storage: Arc<CqlStorage>,
    tenants: Vec<Uuid>,
}

impl Memory {
    async fn open() -> Result<Self> {
        let config_path = config::locate_config_path()?;
        let config = config::load_config()?;
        let tenants = tenants(&config, &config_path)?;
        let storage = CqlStorage::connect(&config.ferrosa).await.with_context(|| {
            format!(
                "the memory database at {} cannot be used. Is it running, and has a memory server \
                 been started once? `fmem doctor` checks both",
                config.ferrosa.contact_points.join(", ")
            )
        })?;
        Ok(Self {
            grants: GrantStore::beside(&config_path),
            storage: Arc::new(storage),
            config,
            config_path,
            tenants,
        })
    }

    fn worker(&self) -> Worker<CqlStorage> {
        let client = Arc::new(EmbeddingClient::new(&self.config.embeddings));
        let recipe = EmbeddingRecipe::from_config(&self.config.embeddings);
        let tenants = self.tenants.clone();
        Worker {
            storage: self.storage.clone(),
            grants: self.grants.clone(),
            tenants: Box::new(move || tenants.clone()),
            embedder: Embedder::new(client, &recipe),
        }
    }

    /// Every folder: the grants of this computer, then folders that are only
    /// in the database.
    async fn folders(&self) -> Result<Vec<Folder>> {
        let (grants, problems) = self.grants.list()?;
        for problem in problems {
            eprintln!("fmem: {}", show::printable(&problem));
        }
        let mut rows = Vec::new();
        for tenant in &self.tenants {
            let of_tenant = ledger::list_folders(&*self.storage, &context(*tenant)).await?;
            rows.extend(of_tenant.into_iter().map(|row| (*tenant, row)));
        }
        let mut folders = Vec::new();
        for grant in grants {
            let at = rows.iter().position(|(_, row)| row.id == grant.id);
            let row = at.map(|at| rows.swap_remove(at).1);
            folders.push(Folder {
                grant,
                granted: true,
                row,
            });
        }
        folders.extend(rows.into_iter().map(|(tenant, row)| Folder {
            grant: Grant {
                id: row.id,
                tenant,
                path: None,
                label: row.label.clone(),
                files: Vec::new(),
                wanted: Wanted::Removed,
            },
            granted: false,
            row: Some(row),
        }));
        Ok(folders)
    }

    /// The folder a person means by a number of the list, a path or an id.
    async fn find(&self, wanted: &str) -> Result<Folder> {
        let mut folders = self.folders().await?;
        let at = position(&folders, wanted).ok_or_else(|| {
            anyhow!("no monitored folder is {wanted:?}. `fmem monitor list` shows them")
        })?;
        Ok(folders.swap_remove(at))
    }

    /// Change what is wanted for a folder this computer has a grant for.
    async fn set(&self, wanted: &str, to: Wanted) -> Result<Grant> {
        let folder = self.find(wanted).await?;
        ensure!(
            folder.granted,
            "{} was added on another computer; do this there",
            show::name(&folder.grant)
        );
        let grant = Grant {
            wanted: to,
            ..folder.grant
        };
        self.grants.save(&grant)?;
        self.grants.request_check(grant.id)?;
        Ok(grant)
    }

    async fn row(&self, grant: &Grant) -> Result<Option<FolderRow>> {
        ledger::get_folder(&*self.storage, &context(grant.tenant), grant.id).await
    }

    /// Run the worker, or wait for the server that does its work, until `done`.
    /// Returns false when the person pressed Ctrl-C first.
    async fn work_until(&self, mut done: impl AsyncFnMut() -> Result<bool>) -> Result<bool> {
        let (stop, stopping) = watch::channel(false);
        let worker = tokio::spawn(worker::run(self.worker(), stopping));
        let interrupted = tokio::signal::ctrl_c();
        tokio::pin!(interrupted);
        let outcome = loop {
            match done().await {
                Ok(false) => {}
                Ok(true) => break Ok(true),
                Err(error) => break Err(error),
            }
            if worker.is_finished() {
                break Err(anyhow!("folders cannot be read; the reason is above"));
            }
            tokio::select! {
                pressed = &mut interrupted => break pressed.map(|()| false).context("Ctrl-C"),
                () = tokio::time::sleep(LOOK) => {}
            }
        };
        stop.send_replace(true);
        worker.await?;
        outcome
    }

    /// Wait until a pause or a removal took effect.
    async fn settle(&self, grant: &Grant) -> Result<()> {
        let finished = self
            .work_until(async || {
                let row = self.row(grant).await?;
                Ok(row.is_none_or(|row| {
                    grant.wanted == Wanted::Paused && row.state == FolderState::Paused
                }))
            })
            .await?;
        ensure!(
            finished,
            "stopped waiting. A memory server finishes this when one runs"
        );
        Ok(())
    }

    /// Show the import of `grants` until their text is in memory.
    async fn follow(&self, grants: &[Grant]) -> Result<()> {
        let server_reads = self.grants.has_reader();
        let since = jiff::Timestamp::now();
        for grant in grants {
            self.grants.request_check(grant.id)?;
        }
        let mut progress = show::Progress::new();
        let mut rows = Vec::new();
        let finished = self
            .work_until(async || {
                rows.clear();
                for grant in grants {
                    rows.extend(self.row(grant).await?);
                }
                progress.show(&rows)?;
                // With no server to do it later, vectors are waited for too.
                Ok(rows.len() == grants.len()
                    && rows
                        .iter()
                        .all(|row| show::is_done(row, since, !server_reads)))
            })
            .await?;
        progress.end()?;
        for row in &rows {
            println!("{}", show::folder(row));
        }
        if !finished {
            println!(
                "Stopped waiting. The folder stays monitored: the import goes on whenever a \
                 memory server runs."
            );
        }
        self.say_who_reads(server_reads);
        Ok(())
    }

    fn say_who_reads(&self, server_reads: bool) {
        if !self.config.monitor.enabled {
            println!(
                "Memory servers do not read folders: `[monitor] enabled` is false in {}.",
                self.config_path.display()
            );
        } else if server_reads {
            println!("A memory server is running and keeps this up to date.");
        } else {
            println!(
                "No memory server is running right now. Changes are read whenever one is; an \
                 agent that uses memory starts one."
            );
        }
    }
}

/// The tenants the servers of this config answer for.
fn tenants(config: &Config, config_path: &Path) -> Result<Vec<Uuid>> {
    if config.server.transport != "http" {
        let saved = local_tenant::saved_path(config_path);
        let tenant = local_tenant::resolve(config.server.tenant_id.as_deref(), &saved)?;
        return Ok(vec![tenant.id]);
    }
    let file = config.server.auth_file.as_deref();
    let file = file.context("the config has the http transport and no server.auth_file")?;
    let tenants = auth::FileAuthValidator::from_path(file)?.tenants();
    ensure!(!tenants.is_empty(), "{file} names no tenant");
    Ok(tenants)
}

/// One folder of `fmem monitor list`.
struct Folder {
    grant: Grant,
    /// Whether this computer may read it. Without a grant `grant` only names it.
    granted: bool,
    row: Option<FolderRow>,
}

impl Folder {
    /// Whether a memory server on this computer reads it.
    fn is_read(&self) -> bool {
        self.granted && self.grant.wanted == Wanted::Active
    }
}

fn position(folders: &[Folder], wanted: &str) -> Option<usize> {
    if let Ok(number) = wanted.parse::<usize>() {
        return number.checked_sub(1).filter(|at| *at < folders.len());
    }
    let id = wanted.parse::<Uuid>().ok();
    let path = Path::new(wanted);
    // A folder that is gone cannot be resolved; its path is compared as typed.
    let resolved = path.canonicalize().or_else(|_| std::path::absolute(path));
    folders.iter().position(|folder| {
        id == Some(folder.grant.id)
            || folder.grant.path.is_some() && folder.grant.path == resolved.as_ref().ok().cloned()
    })
}

async fn add(memory: &Memory, root: &Path, args: &Monitor) -> Result<()> {
    Selection::new(&args.files)?;
    let grants = new_grants(memory, root, args)?;
    print!("{}", show::before(&grants, &memory.config));
    if !args.yes {
        confirm()?;
    }
    for grant in &grants {
        memory.grants.save(grant)?;
    }
    memory.follow(&grants).await
}

/// The grants to write for the folders of `args`.
fn new_grants(memory: &Memory, root: &Path, args: &Monitor) -> Result<Vec<Grant>> {
    let tenant = match (args.tenant, memory.tenants.as_slice()) {
        (Some(tenant), served) if served.contains(&tenant) => tenant,
        (Some(tenant), _) => bail!("this memory has no tenant {tenant}"),
        (None, [only]) => *only,
        (None, several) => {
            let ids: Vec<String> = several.iter().map(Uuid::to_string).collect();
            bail!("name the tenant with --tenant: {}", ids.join(", "))
        }
    };
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut private = vec![root.to_owned(), memory.grants.dir().to_owned()];
    if let Some(dir) = memory.config_path.parent() {
        // In an installation the logs and programs are beside `config/`.
        let installed = dir.ends_with("config").then(|| dir.parent()).flatten();
        private.push(installed.unwrap_or(dir).to_owned());
    }
    let (mut all, problems) = memory.grants.list()?;
    for problem in problems {
        eprintln!("fmem: {}", show::printable(&problem));
    }
    let mut added = Vec::new();
    for folder in &args.folders {
        let path = grants::check_root(folder, home.as_deref(), &private)
            .map_err(|e| anyhow!(show::printable(&e)))?;
        let id = memory.grants.folder_id(tenant, &path)?;
        let old = overlapping(&all, &path);
        if let Some(old) = old.filter(|old| old.id != id) {
            bail!(
                "{} overlaps {}, which is monitored already",
                show::printable(&path.display().to_string()),
                show::name(old)
            );
        }
        let grant = Grant {
            id,
            tenant,
            label: old.map_or_else(|| label(&path, &all), |old| old.label.clone()),
            path: Some(path),
            files: match old {
                Some(old) if args.files.is_empty() => old.files.clone(),
                _ => args.files.clone(),
            },
            wanted: Wanted::Active,
        };
        all.retain(|old| old.id != id);
        all.push(grant.clone());
        added.push(grant);
    }
    ensure!(
        all.len() <= MAX_FOLDERS,
        "at most {MAX_FOLDERS} folders can be monitored; add the folder that contains several of \
         them instead"
    );
    Ok(added)
}

/// The folder's own name, with as many folders around it as it takes to tell
/// it from the others.
fn label(path: &Path, others: &[Grant]) -> String {
    let names: Vec<_> = path.iter().map(|name| name.to_string_lossy()).collect();
    let mut label = String::new();
    for name in names.iter().rev() {
        label = if label.is_empty() {
            name.to_string()
        } else {
            format!("{name}/{label}")
        };
        if !others.iter().any(|other| other.label == label) {
            break;
        }
    }
    label
}

async fn list(memory: &Memory, json: bool) -> Result<()> {
    let folders = memory.folders().await?;
    if json {
        let mut described = Vec::new();
        for tenant in &memory.tenants {
            described.push(describe_folders(&*memory.storage, &context(*tenant)).await?);
        }
        let grants: Vec<&Grant> = folders
            .iter()
            .filter(|folder| folder.granted)
            .map(|folder| &folder.grant)
            .collect();
        let shown = serde_json::json!({
            "server_reads_changes": memory.grants.has_reader(),
            "granted_here": grants,
            "stored": described.iter().filter_map(|d| d.get("folders")?.as_array()).flatten()
                .collect::<Vec<_>>(),
        });
        println!("{}", show::json(&shown)?);
        return Ok(());
    }
    if folders.is_empty() {
        println!("No folder is monitored. Add one with `fmem monitor <folder>`.");
        return Ok(());
    }
    for (n, folder) in folders.iter().enumerate() {
        print!("{}", show::listed(n + 1, folder));
    }
    if folders.iter().any(Folder::is_read) {
        memory.say_who_reads(memory.grants.has_reader());
    } else {
        println!("None of them is read now.");
    }
    Ok(())
}

async fn remove(memory: &Memory, wanted: &str, yes: bool) -> Result<()> {
    let folder = memory.find(wanted).await?;
    let name = show::name(&folder.grant);
    if !folder.granted {
        println!(
            "{name} has no grant here. If another computer still monitors it, remove it there: it \
             would be stored again."
        );
    }
    if !yes {
        println!("Everything stored of {name} will be deleted from memory. The files stay.");
        confirm()?;
    }
    let grant = Grant {
        wanted: Wanted::Removed,
        ..folder.grant
    };
    memory.grants.save(&grant)?;
    memory.settle(&grant).await?;
    // The server deletes the grant right after the last row.
    memory.grants.delete(grant.id)?;
    println!("Removed. The files are untouched.");
    Ok(())
}

/// Ask, and refuse to read end-of-input as consent.
fn confirm() -> Result<()> {
    ensure!(
        std::io::stdin().is_terminal(),
        "nothing was changed: there is no terminal to ask on. Add --yes to go ahead"
    );
    eprint!("Go ahead? [y/N] ");
    std::io::stderr().flush().context("writing the question")?;
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .context("reading the answer")?;
    ensure!(
        matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
        "nothing was changed"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(n: u128, path: &str, label: &str) -> Folder {
        Folder {
            grant: Grant {
                id: Uuid::from_u128(n),
                tenant: Uuid::nil(),
                path: Some(path.into()),
                label: label.into(),
                files: Vec::new(),
                wanted: Wanted::Active,
            },
            granted: true,
            row: None,
        }
    }

    #[test]
    fn a_folder_is_found_by_number_path_and_id() {
        let folders = [folder(1, "/srv/a", "a"), folder(2, "/srv/b", "b")];
        assert_eq!(position(&folders, "2"), Some(1));
        assert_eq!(position(&folders, "/srv/b"), Some(1));
        assert_eq!(
            position(&folders, "00000000-0000-0000-0000-000000000001"),
            Some(0)
        );
        for unknown in ["0", "3", "/srv", "b"] {
            assert_eq!(position(&folders, unknown), None, "{unknown}");
        }
    }

    #[test]
    fn only_a_granted_folder_that_is_not_paused_is_read() {
        let read = |wanted, granted| {
            let mut folder = folder(1, "/srv/a", "a");
            (folder.grant.wanted, folder.granted) = (wanted, granted);
            folder.is_read()
        };
        assert!(read(Wanted::Active, true));
        assert!(!read(Wanted::Paused, true));
        assert!(!read(Wanted::Active, false));
    }

    #[test]
    fn folders_of_one_name_get_different_labels() {
        let others = [folder(1, "/srv/x/docs", "docs").grant];
        assert_eq!(label(Path::new("/srv/y/docs"), &others), "y/docs");
        assert_eq!(label(Path::new("/srv/y/notes"), &others), "notes");
    }
}
