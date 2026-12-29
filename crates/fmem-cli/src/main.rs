//! `fmem` — reach Ferrosa Memory from a shell, and connect agents to it.
//!
//! One host can run several memory systems, each named by its MCP port, and can
//! also know memory servers on other machines (`fmem remote add`). A command
//! talks to the server named on its command line, else to the default
//! (`fmem set default`); see [`fmem_cli::mcp::client_for_command`].
//!
//! Correctness: Correct when every command says which server it used, a remote
//! is stored without its credential, and an unknown default is refused rather
//! than replaced by another server.
//!
//! # Using the memory server from a shell
//!
//! `fmem search` isolates a retrieval leg so its contribution can be measured:
//!
//! ```text
//! fmem search "backpressure"                 # the server's own tuned default
//! fmem search "backpressure" --bm25          # lexical only
//! fmem search "backpressure" --fts           # entity full-text only
//! fmem search "backpressure" --vec           # vector/ANN only
//! fmem search "backpressure" --dl --fts      # graph expansion, seeded by full-text
//! fmem search "backpressure" --bm25 --vec    # two legs, compared at equal weight
//! fmem search "x" --weight document_bm25_weight=4.0
//! fmem search "x" --profile bm25-only --json
//! ```
//!
//! Selecting a leg EXCLUDES the others, which is what makes the measurement mean
//! something. Every run prints the per-source fanout, because the result list alone
//! cannot show that a leg was skipped.
//!
//! `fmem tools` lists every tool the server advertises, and `fmem call` runs one, so
//! the whole MCP surface is reachable without a subcommand per tool:
//!
//! ```text
//! fmem tools                                 # the catalog, with each tool's arguments
//! fmem tools --filter task                   # only the ones you want
//! fmem tools --json                          # the catalog as JSON
//! fmem call find --arg query=Ferrosa
//! fmem call search --arg query=backpressure --arg limit:=5
//! fmem call ingest --arg content=hello --arg entity_type=concept
//! fmem call find --arg query=X --arg strategy=both
//! ```
//!
//! Arguments are `name=value` for a string, `name:=<json>` for a number, boolean, list
//! or object, and a repeated name builds a list.

// Fail-loud: an unwrap in a CLI path is a panic in front of an operator.
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)
)]

use fmem_cli::hook;
use fmem_cli::monitor;
use fmem_cli::review;
use fmem_cli::{doctor, harness, helpers, mcp, remote, repair, search, servers, settings, system};

use std::ffi::OsString;
use std::path::Path;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

/// What the CLI is for, grouped by the job someone arrives with.
///
/// Kept as one string rather than composed at runtime so it either reads well or does
/// not compile -- and so a test can assert on the exact text an operator sees.
const BEFORE_HELP: &str = "\
SETUP
  Connect your agents to memory, and check that it works.

    fmem harness setup            connect Claude Code and Codex to memory
    fmem doctor                   check that memory answers, and say what is broken if not
    fmem status                   the memory systems configured on this host

SERVERS
  Every memory server this host knows: local systems and HTTP remotes.

    fmem list                     all of them, default first
    fmem set default <id|name>    choose the default
    fmem config get default       print the default
    fmem set name <id|name> \"Studio\"   give one a human-readable name
    fmem remote add <host>        add an HTTP remote, by hostname or URL
        fmem remote add gpu-memory.local --name gpu
        fmem remote add https://memory.example:43971/mcp
    fmem remote credential <n>    store the username and password a remote asks for
    fmem remote remove <n>        remove one

  Ids are stable: local:43971, remote:gpu-memory.local.
  Names are labels you choose; a name two servers share is refused, not guessed.

SEARCHING
  Query the server, and see which retrieval leg answered.

    fmem search \"backpressure\"              the server's own tuned default
    fmem search \"backpressure\" --bm25       lexical only
    fmem search \"backpressure\" --fts        entity full-text only
    fmem search \"backpressure\" --vec        vector (ANN) only
    fmem search \"backpressure\" --dl --fts   graph expansion, seeded by full-text
    fmem search x --weight document_bm25_weight=4.0
    fmem get <id>                 one result in full, by the id search printed
    fmem tools                    every tool the server offers, with its arguments
    fmem call find --arg query=Ferrosa
    fmem call search --arg query=x --arg limit:=5

MEMORY
  Read and write what the server stores.

    fmem call find --arg query=Ferrosa           find entities
    fmem call ingest --arg content=\"...\" --arg entity_type=concept
    fmem call forget --arg entity_name=X         candidate-confirmed forgetting
    fmem call stats                              what the store holds
    fmem call config                             read or set runtime defaults

FOLDERS
  Keep whole folders of notes, code and logs in memory.

    fmem monitor ~/notes          add a folder; it is kept up to date from then on
    fmem monitor list             what is monitored, how much is stored, what was skipped
    fmem monitor remove <n>       forget a folder; its files stay

Run `fmem <command> --help` for the options of any command, and
`fmem search --help-weights` for the fusion weight names.";

#[derive(Debug, Parser)]
#[command(
    name = "fmem",
    about = "Ferrosa Memory from a shell: connect an agent, reach a server, search it",
    version,
    // Before the command list, because which command to run is the question an operator
    // arrives with. The flat list underneath answers "what exists", not "what do I do".
    before_help = BEFORE_HELP,
    // `after_help` would land below a long option list; this belongs at the top.
    after_long_help = BEFORE_HELP
)]
struct Cli {
    /// Which local memory system, by its MCP port.
    ///
    /// Overrides the default server for one command.
    #[arg(long, global = true)]
    system: Option<u16>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Any other command runs the `fmem-<name>` helper beside this binary or
    /// on PATH, with the global options first. A helper is how a plugin adds
    /// a command at install time; none is compiled in.
    #[command(external_subcommand)]
    External(Vec<OsString>),
    /// Show the memory systems configured on this host.
    Status,
    /// Check that memory works, and name what is broken when it does not.
    ///
    /// For Claude Code and Codex it checks the memory entry, starts the server the
    /// entry names the way the agent would, and reads from it, so the database is
    /// checked too. It then looks at the optional hooks and skills. With neither
    /// agent installed it checks the server installed beside `fmem`.
    ///
    /// Exit code 0 means memory works, 1 means something is broken or could not be
    /// determined, 2 means the doctor itself could not run.
    Doctor {
        /// Only these agents: `claude-code` or `codex`. Repeatable.
        #[arg(long)]
        harness: Vec<String>,
        /// The home whose agents to inspect. Defaults to this account's.
        #[arg(long)]
        home: Option<std::path::PathBuf>,
        /// `text` (the default) or `json`.
        #[arg(long, default_value = "text", value_name = "FORMAT")]
        format: String,
    },
    /// Find and fix problems in this host's memory systems, by risk class.
    ///
    /// It looks at tables, privileges, ports and services. To check that memory
    /// reaches your agent, use `fmem doctor`.
    ///
    /// Dry run by default: it prints each finding, the command that fixes it, and
    /// the blast radius (`N additive, M interruptive, K destructive`) and changes
    /// nothing. `--yes` applies additive and interruptive actions. A destructive
    /// action -- disabling CQL auth, or overwriting a value someone chose by hand
    /// -- needs `--allow-destructive` as well, and prints what it costs before it
    /// runs.
    Repair {
        /// The home whose systems to repair. Defaults to this account's.
        #[arg(long)]
        home: Option<std::path::PathBuf>,
        /// A memory config to repair, ahead of discovery.
        #[arg(long)]
        config: Option<std::path::PathBuf>,
        /// Apply the additive and interruptive fixes.
        #[arg(long)]
        yes: bool,
        /// Apply destructive fixes too. Never implied by `--yes`.
        #[arg(long)]
        allow_destructive: bool,
        /// Print the plan and change nothing, even with `--yes`.
        #[arg(long)]
        dry_run: bool,
    },
    /// Connect this machine's coding agents to memory.
    ///
    /// Adds a `ferrosa-memory` MCP server to Claude Code and Codex that starts the
    /// server installed beside `fmem`. It shows what it will change, asks, keeps a
    /// copy of each file it changes, and leaves an agent that is already connected
    /// alone. Any other MCP client works too; add the same server to it by hand.
    #[command(after_help = "Examples:
  fmem harness setup                     the agents used here, after asking
  fmem harness setup --yes               without asking
  fmem harness setup --harness codex     one agent; repeat the flag for more
  fmem harness setup --home /home/vm     another account's home")]
    Harness {
        #[command(subcommand)]
        command: HarnessCommand,
    },
    /// Run one agent lifecycle event, with the harness's payload on standard input.
    ///
    /// This is the one binary entry point a harness's hook configuration calls, and it
    /// replaces the per-harness scripts: installed configuration becomes a fixed command
    /// line, so upgrading `fmem` upgrades capture. Every path exits 0 unless the harness
    /// must see the failure, because a hook that breaks the harness is worse than one
    /// that captured nothing.
    ///
    ///   fmem hook session-start --harness alter-zero
    ///   fmem hook prompt-submit --harness claude-code
    ///   fmem hook turn-end      --harness codex
    ///   fmem hook pre-compact   --harness alter-zero --preview
    ///
    /// The event is one of exactly four (session-start, prompt-submit, turn-end,
    /// pre-compact). A harness event with no counterpart is not wired rather than
    /// approximated: `doctor` reports it `not-applicable`, never `missing`.
    #[command(group(
        clap::ArgGroup::new("hook_source").required(true).args(["event", "doctor"])
    ))]
    Hook {
        /// The lifecycle event, as the harness called it.
        #[arg(value_name = "EVENT")]
        event: Option<String>,
        /// Read the harness configuration back and report what is wired.
        #[arg(long)]
        doctor: bool,
        /// The harness that called this hook. Required, never inferred: a hook invoked
        /// with no harness is refused with `unknown_harness`, because `unknown` is a
        /// legacy value this build must not produce.
        #[arg(long, value_name = "NAME")]
        harness: Option<String>,
        /// Compose the notification preview and write nothing.
        #[arg(long)]
        preview: bool,
        /// Say why a run wrote nothing.
        #[arg(long)]
        verbose: bool,
        /// The hook state directory holding the read cursors. Defaults to
        /// `$FERROSA_HOOK_STATE_DIR`, else `~/.config/ferrosa-memory/hooks`.
        #[arg(long, value_name = "DIR")]
        state_dir: Option<std::path::PathBuf>,
    },
    /// List every memory server this host knows, default first.
    ///
    /// Local systems (by MCP port) and HTTP remotes.
    List,
    /// Set a property of a memory server: the default, or a name.
    Set {
        #[command(subcommand)]
        command: SetCommand,
    },
    /// Fetch one item from the memory server by the id `fmem search` printed.
    ///
    /// Entities, document chunks and conversation segments all resolve by id
    /// alone; the server finds where the item is stored.
    #[command(after_help = "Examples:
  fmem search \"allocators\"                      ranked results, each with its id
  fmem get 9da2e2bd-cb01-51a3-96f3-32a06f03f048  that item, in full
  fmem get 9da2e2bd-cb01-51a3-96f3-32a06f03f048 --json

The default memory server is now read with `fmem config get default`.")]
    Get {
        /// The item id, as `fmem search` prints it (a UUID, or `t_…` for a task).
        #[arg(value_parser = fmem_cli::get_item::parse_item_id)]
        id: String,
        /// The MCP endpoint. Defaults to the configured server.
        #[arg(long)]
        endpoint: Option<String>,
        /// Print the server's raw JSON.
        #[arg(long)]
        json: bool,
    },
    /// Read this CLI's own configuration: the default memory server.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Manage remote memory servers.
    Remote {
        #[command(subcommand)]
        command: RemoteCommand,
    },
    /// List every tool the memory server advertises, with its arguments.
    ///
    /// The server's catalog, not a hand-written list, so a tool added server-side
    /// shows up here without a change to this CLI.
    Tools {
        /// Only tools whose name contains this.
        #[arg(long)]
        filter: Option<String>,
        /// Print the catalog as JSON.
        #[arg(long)]
        json: bool,
        /// The MCP endpoint. Defaults to the configured server.
        #[arg(long)]
        endpoint: Option<String>,
    },
    /// Call any memory tool by name with JSON arguments.
    ///
    /// Arguments are `name=value` for a string, `name:=<json>` for a number, boolean,
    /// list or object, and a repeated name builds a list. Run `fmem tools` to see each
    /// tool's arguments.
    #[command(after_help = "Examples:
  fmem call find --arg query=Ferrosa
  fmem call find --arg query=Ferrosa --arg strategy=both
  fmem call search --arg query=backpressure --arg limit:=5
  fmem call ingest --arg content=\"hello\" --arg entity_type=concept
  fmem call task_list --arg status=active
  fmem call search --arg query=x --arg memory_kinds:=[\"entity\",\"fold\"]

Arguments:
  name=value        a string
  name:=<json>      a number, boolean, list or object, e.g. limit:=5, rerank:=false
  name=a name=b     repeat a name to build a list

Find out what a tool takes with `fmem tools --filter <name>`.")]
    Call {
        /// The tool name, as `fmem tools` shows it.
        tool: String,
        /// An argument: `name=value`, or `name:=<json>` for a non-string value.
        #[arg(long = "arg", value_name = "NAME=VALUE")]
        args: Vec<String>,
        /// The MCP endpoint. Defaults to the configured server.
        #[arg(long)]
        endpoint: Option<String>,
        /// Print the server's raw JSON instead of a summary.
        #[arg(long)]
        json: bool,
    },
    /// Inspect or persist search settings for every agent attached to this server.
    Tune {
        #[command(subcommand)]
        command: TuneCommand,
        #[arg(long, global = true)]
        endpoint: Option<String>,
    },

    /// Keep whole folders in memory: text files are read now and when they change.
    ///
    /// Files that are edited, renamed or deleted are followed. Hidden and ignored
    /// files, build output and files that hold secrets are skipped. Before anything is
    /// read, the command shows where the text will be sent and asks.
    #[command(after_help = "Examples:
  fmem monitor ~/notes                     everything readable in the folder
  fmem monitor ~/src/app --files '*.md'    only Markdown files
  fmem monitor list                        state, counts, and what was skipped
  fmem monitor pause 1                     keep what is stored, read no changes
  fmem monitor remove 1                    delete what is stored; the files stay")]
    Monitor(monitor::Monitor),
    /// Run a memory search and show what each retrieval leg contributed.
    ///
    /// Selecting a leg EXCLUDES the others, so `--bm25` runs bm25 alone. That is what
    /// makes a leg's contribution measurable instead of blended. With no leg named,
    /// the server's own configured default applies.
    #[command(after_help = "Examples:
  fmem search \"backpressure\"                  the server's own tuned default
  fmem search \"backpressure\" --bm25           lexical only
  fmem search \"backpressure\" --fts            entity full-text only
  fmem search \"backpressure\" --vec            vector (ANN) only
  fmem search \"backpressure\" --dl --fts       graph expansion, seeded by full-text
  fmem search \"backpressure\" --bm25 --vec     two legs, compared at equal weight
  fmem search \"backpressure\" --phonetic --fold

  # any single weight, when a leg's default is not what you want to test
  fmem search \"backpressure\" --weight document_bm25_weight=4.0

  # a named server-side profile, or the raw payload
  fmem search \"backpressure\" --profile bm25-only
  fmem search \"backpressure\" --fts --limit 3 --json

Legs: --bm25 --fts --vec --phonetic --fold, and --dl which needs one of the others.
Weights: run `fmem search --help-weights` for the names the server accepts.")]
    Search {
        /// The query.
        query: String,
        /// Lexical BM25 only.
        #[arg(long)]
        bm25: bool,
        /// The entity full-text index only.
        #[arg(long)]
        fts: bool,
        /// The vector (ANN) legs only.
        #[arg(long)]
        vec: bool,
        /// Expand the graph from another leg's entity results. Not a source on its
        /// own: the frontier seeds from what another leg found, so it needs one of
        /// --bm25, --fts, --vec or --phonetic.
        #[arg(long)]
        dl: bool,
        /// The phonetic legs only.
        #[arg(long)]
        phonetic: bool,
        /// The fold (summary) leg only.
        #[arg(long)]
        fold: bool,
        /// Set any fusion weight directly, e.g. document_bm25_weight=2.0. Repeatable.
        #[arg(long = "weight", value_name = "NAME=VALUE")]
        weights: Vec<String>,
        /// A named server-side profile, e.g. bm25-only.
        #[arg(long)]
        profile: Option<String>,
        /// How many results to ask for.
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Interactively rate results, inspect details, tune and rerun.
        #[arg(long, conflicts_with = "json")]
        review: bool,
        /// Override skill relevance for this search (0.6 or 60%). Server default 60%.
        #[arg(long, value_parser = review::parse_relevance)]
        skill_min_relevance: Option<f64>,
        /// Override reserved skills (0 disables; server default 1).
        #[arg(long, value_parser = clap::value_parser!(u8).range(0..=20))]
        skill_limit: Option<u8>,
        /// The MCP endpoint. Defaults to the configured server.
        #[arg(long)]
        endpoint: Option<String>,
        /// Print the server's raw JSON instead of a summary.
        #[arg(long)]
        json: bool,
        /// Print the fusion weight names the server accepts, then exit.
        #[arg(long = "help-weights")]
        help_weights: bool,
    },
}

#[derive(Debug, Subcommand)]
enum TuneCommand {
    /// Show effective server-wide search settings.
    Show,
    /// Persist settings, e.g. skill_min_relevance=60% skill_limit=2.
    Set {
        #[arg(required = true)]
        values: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum RemoteCommand {
    /// Add a remote memory server by host or URL.
    Add {
        /// Hostname or http(s) URL. Hostnames default to https://.
        host: String,
        /// Optional display name. Defaults to the URL host.
        #[arg(long)]
        name: Option<String>,
    },
    /// Set a remote server property.
    Set {
        /// Remote name or host.
        server: String,
        /// Property to set.
        property: RemoteProperty,
    },
    /// Remove a configured remote server.
    #[command(alias = "rm")]
    Remove {
        /// Remote name or host.
        server: String,
    },
    /// Store the HTTP Basic credential fmem sends to a remote.
    ///
    /// Reads the username (first line) and password (second line) from stdin,
    /// never from arguments or the environment, checks it with one request to
    /// the remote, and writes `$FERROSA_HOME/config/remote-credentials/ID.toml`
    /// atomically, mode 0600 in a 0700 directory. Nothing is written when the
    /// remote refuses it or cannot be reached (unless --no-verify). The password
    /// is never printed.
    ///
    ///   fmem remote credential vm < ~/.secrets/vm-memory
    Credential {
        /// Remote id or name.
        server: String,
        /// Store it without asking the remote first (it is down, or not up yet).
        #[arg(long, conflicts_with = "check_upstream")]
        no_verify: bool,
        /// Write nothing: check that this remote is registered, is the default,
        /// and has a credential file fmem will accept. Exits 1 naming what is
        /// missing.
        #[arg(long)]
        check_upstream: bool,
    },
}

/// `fmem harness`.
#[derive(Debug, Subcommand)]
enum HarnessCommand {
    /// Show what would change, ask, write it, and read it back.
    Setup {
        /// `claude-code` or `codex`. Repeatable. With none, every one used here.
        #[arg(long = "harness", value_name = "NAME")]
        harnesses: Vec<String>,
        /// The home to configure. Defaults to this account's own.
        #[arg(long, value_name = "DIR")]
        home: Option<std::path::PathBuf>,
        /// Apply without asking. Required when stdin is not a terminal.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SetCommand {
    /// Make a memory server the default, by id or name.
    Default {
        /// Server id (see `fmem list`) or its name.
        server: String,
    },
    /// Give a memory server a human-readable name. An empty name clears it.
    Name {
        /// Server id or current name.
        server: String,
        /// The new name.
        name: String,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCommand {
    /// Read a property.
    Get {
        #[command(subcommand)]
        command: GetCommand,
    },
}

#[derive(Debug, Subcommand)]
enum GetCommand {
    /// Print the default memory server: id, name and kind.
    Default,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum RemoteProperty {
    Default,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = settings::root();

    match &cli.command {
        Command::External(args) => run_helper(&cli, args),
        Command::Status => status(&cli, &root),
        Command::Doctor {
            harness,
            home,
            format,
        } => {
            // A flag the doctor cannot act on is "could not run": exit 2, never
            // a report that might read as a diagnosis.
            let json = match format.as_str() {
                "text" => false,
                "json" => true,
                other => {
                    eprintln!("fmem doctor: --format takes `text` or `json`, not {other:?}");
                    std::process::exit(2);
                }
            };
            let code = doctor::run(&doctor::Options {
                home: home.clone(),
                harnesses: harness.clone(),
                json,
            })
            .await?;
            // The report is already flushed; `process::exit` here would lose it
            // otherwise, and the exit code IS the answer for a caller.
            std::process::exit(code);
        }
        Command::Repair {
            home,
            config,
            yes,
            allow_destructive,
            dry_run,
        } => {
            // `repair::run` builds its own runtime to talk CQL. Calling it from
            // inside this async main is "Cannot start a runtime from within a
            // runtime", so it runs on a plain thread and its exit code comes
            // back through the join.
            let options = repair::Options {
                home: home.clone(),
                config: config.clone(),
                yes: *yes,
                allow_destructive: *allow_destructive,
                dry_run: *dry_run,
            };
            let code = std::thread::spawn(move || repair::run(&options))
                .join()
                .map_err(|_| anyhow::anyhow!("repair thread panicked"))??;
            // The report is already flushed; the exit code IS the answer.
            std::process::exit(code);
        }
        Command::Harness { command } => harness_setup(command),
        Command::Hook {
            event,
            doctor,
            harness,
            preview,
            verbose,
            state_dir,
        } => {
            hook_command(
                &cli,
                hook::HookArgs {
                    event: event.clone(),
                    doctor: *doctor,
                    harness: harness.clone(),
                    preview: *preview,
                    verbose: *verbose,
                    state_dir: state_dir.clone(),
                },
            )
            .await
        }
        Command::Monitor(args) => {
            // The worker reports what it cannot do through the log.
            tracing_subscriber::fmt()
                .with_env_filter("ferrosa_memory_core::folder_monitor=warn")
                .with_writer(std::io::stderr)
                .without_time()
                .init();
            monitor::run(&root, cli.system, args).await
        }
        Command::List => list(&root),
        Command::Set { command } => set_command(&root, command),
        Command::Config {
            command:
                ConfigCommand::Get {
                    command: GetCommand::Default,
                },
        } => servers::get_default(&root),
        Command::Get { .. } => get_command(&cli).await,
        Command::Tools { .. } => tools_command(&cli).await,
        Command::Call { .. } => call_command(&cli).await,
        Command::Search { .. } => search_command(&cli).await,
        Command::Tune { .. } => tune_command(&cli).await,
        Command::Remote { command } => remote_command(&root, command).await,
    }
}

/// Run the `fmem-<name>` helper for a command `fmem` does not define, and exit
/// with its status.
///
/// The helper is looked for beside this executable first, so an install's own
/// helpers win over whatever is on PATH, then on PATH. None found is an error
/// naming both places; it is never treated as an unknown-but-harmless command.
fn run_helper(cli: &Cli, args: &[OsString]) -> Result<()> {
    let Some((name, rest)) = args.split_first() else {
        anyhow::bail!("no command given");
    };
    let name = name.to_string_lossy();
    let helper = helpers::locate(&name)?;
    let mut command = std::process::Command::new(&helper);
    command.args(helpers::global_options(cli.system)).args(rest);
    let status = command
        .status()
        .with_context(|| format!("running {}", helper.display()))?;
    match status.code() {
        Some(0) => Ok(()),
        Some(code) => std::process::exit(code),
        None => anyhow::bail!("{} was ended by a signal ({status})", helper.display()),
    }
}

/// Run `fmem harness`.
fn harness_setup(command: &HarnessCommand) -> Result<()> {
    match command {
        HarnessCommand::Setup {
            harnesses,
            home,
            yes,
        } => harness::setup(&harness::Setup {
            harnesses: harnesses.clone(),
            home: home.clone(),
            assume_yes: *yes,
        }),
    }
}

/// Run `fmem hook`.
///
/// The usage errors are settled here, before stdin is read, because a mistyped event or
/// a missing harness is a configuration error a person must fix: exiting 0 would leave
/// capture silently off with nothing to notice.
async fn hook_command(cli: &Cli, args: hook::HookArgs) -> Result<()> {
    if args.doctor {
        for line in hook::doctor_anyhow(&settings::root(), cli.system)? {
            println!("{line}");
        }
        return Ok(());
    }

    let event_id = args
        .event
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("an event is required (or --doctor)"))?;
    let event = hook::HookEvent::from_id(event_id).ok_or_else(|| {
        anyhow::anyhow!(
            "{event_id:?} is not a hook event; expected one of {}",
            hook::HookEvent::ALL
                .iter()
                .map(|e| e.id())
                .collect::<Vec<_>>()
                .join(", ")
        )
    })?;
    let harness_id = args
        .harness
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("--harness is required"))?;
    let harness = hook::Harness::from_id(harness_id)
        .filter(|h| hook::Harness::HOOKABLE.contains(h))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{harness_id:?} is not a hookable harness; expected one of {}",
                hook::Harness::HOOKABLE
                    .iter()
                    .map(|h| h.id())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })?;

    let hook_dir = hook::consent::hook_dir();
    let options = hook::Options {
        event,
        harness,
        analyze: false,
        preview: args.preview,
        verbose: args.verbose,
        state_dir: hook::state_dir(args.state_dir.as_deref()),
        capture: hook::consent::capture_state(
            std::env::var("FERROSA_MEMORY_CAPTURE").ok().as_deref(),
            &hook_dir,
        ),
        notice: hook::consent::notice_wanted(
            std::env::var("FERROSA_MEMORY_NOTICE").ok().as_deref(),
        ),
        hook_dir,
    };
    let mut settings_warnings = Vec::new();
    let recall = hook::recall::RecallSettings::from_env(&mut settings_warnings);
    for warning in &settings_warnings {
        eprintln!("fmem hook: {warning}");
    }
    let tenant = match hook::tenant_from(std::env::var("FERROSA_MEMORY_TENANT_ID").ok().as_deref())
    {
        Ok(tenant) => tenant,
        Err(error) => {
            // A tenant the server would refuse is a configuration error, but a hook
            // must not fail its harness: say why nothing happened, touch nothing.
            eprintln!("fmem hook: nothing recorded or recalled: {error}");
            return Ok(());
        }
    };

    // An unreadable stdin is reported and run as an empty payload, which the runner
    // refuses with its own line; the harness is never failed for it.
    let stdin = hook::read_stdin().unwrap_or_else(|error| {
        eprintln!("fmem hook: {error}");
        String::new()
    });
    let client = if args.preview {
        Err("--preview".to_owned())
    } else {
        hook::client(&settings::root(), cli.system)
    };
    let mut sink = match hook::sink_for(args.preview, client, tenant, recall) {
        Ok(sink) => sink,
        Err(error) => {
            // Exit 0: a hook must not fail its harness. The cursor is untouched, so
            // the turn is read again once a server is configured.
            eprintln!("fmem hook: {error}");
            return Ok(());
        }
    };

    // `run` is blocking by design (it owns a thread of its own in the harness), and the
    // CLI is already inside a runtime, so it is driven on a blocking thread.
    let report = tokio::task::spawn_blocking(move || hook::run(&options, &stdin, sink.as_mut()))
        .await
        .map_err(|error| anyhow::anyhow!("hook thread panicked: {error}"))??;

    for warning in &report.warnings {
        eprintln!("fmem hook: {warning}");
    }
    if !report.stdout.is_empty() {
        print!("{}", report.stdout);
    }
    Ok(())
}

/// Run `fmem set`.
fn set_command(root: &Path, command: &SetCommand) -> Result<()> {
    match command {
        SetCommand::Default { server } => servers::set_default(root, server),
        SetCommand::Name { server, name } => servers::set_name(root, server, name),
    }
}

/// List every known memory server, default first.
fn list(root: &Path) -> Result<()> {
    let registry = servers::load(root)?;
    let known = servers::inventory(root, &registry)?;
    print!("{}", servers::render(&known, &registry));
    warn_unused_files(root)
}

/// Show the memory systems configured on this host, or the one `--system` names.
fn status(cli: &Cli, root: &Path) -> Result<()> {
    let mut systems = system::discover(root)?;
    if let Some(port) = cli.system {
        systems.retain(|system| system.port == port);
    }
    if systems.is_empty() {
        let wanted = cli
            .system
            .map(|port| format!(" with MCP port {port}"))
            .unwrap_or_default();
        println!(
            "No memory system{wanted} is configured under {}.",
            root.display()
        );
    }
    for system in systems {
        println!("MCP port {}  ({})", system.port, system.server_id());
        println!("  config    {}", system.config_path.display());
    }
    warn_unused_files(root)
}

/// Say which files under `config/` an older fmem left that this one ignores, so
/// an upgrade never drops a setting without a word.
fn warn_unused_files(root: &Path) -> Result<()> {
    for path in settings::unused_files(root)? {
        eprintln!(
            "fmem: ignoring {}: this version of fmem does not use it.",
            path.display()
        );
    }
    Ok(())
}

/// Run `fmem remote`.
async fn remote_command(root: &Path, command: &RemoteCommand) -> Result<()> {
    match command {
        RemoteCommand::Add { host, name } => remote::add(root, host, name.as_deref()).map(|_| ()),
        RemoteCommand::Set {
            server,
            property: RemoteProperty::Default,
        } => remote::set_default(root, server),
        RemoteCommand::Remove { server } => remote::remove(root, server),
        RemoteCommand::Credential {
            server,
            no_verify,
            check_upstream,
        } => remote_credential_command(root, server, *no_verify, *check_upstream).await,
    }
}

/// Run `fmem remote credential`.
async fn remote_credential_command(
    root: &Path,
    selector: &str,
    no_verify: bool,
    check_upstream: bool,
) -> Result<()> {
    use fmem_cli::remote_credential;
    use std::io::{IsTerminal as _, Read as _};

    let registry = servers::load(root)?;
    let inventory = servers::inventory(root, &registry)?;
    let chosen = servers::select(&inventory, selector)?;
    let servers::Kind::Remote { url, .. } = &chosen.kind else {
        anyhow::bail!(
            "{} is a {} server, not a remote; only a remote takes a Basic credential",
            chosen.id,
            chosen.kind_name()
        );
    };
    let (id, url) = (chosen.id.clone(), url.clone());

    if check_upstream {
        let ready = remote_credential::check_upstream(root, &id).map_err(anyhow::Error::msg)?;
        println!("{ready}");
        return Ok(());
    }

    if let Some(warning) = remote_credential::cleartext_warning(&url) {
        eprintln!("warning: {warning}");
    }
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        // Typed at a terminal the password would echo; from a file it does not.
        anyhow::bail!(
            "pipe the credential on stdin: the username on the first line, the password on \
             the second (fmem remote credential {selector} < <file>)"
        );
    }
    let mut text = String::new();
    stdin
        .lock()
        .take(remote_credential::MAX_STDIN_BYTES)
        .read_to_string(&mut text)
        .context("reading the credential from stdin")?;
    let credential = remote_credential::parse_stdin(&text).map_err(anyhow::Error::msg)?;
    drop(text);

    if no_verify {
        eprintln!("not asking {url} first (--no-verify)");
    } else {
        remote_credential::verify(&url, &credential)
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "{error}; nothing was written. Fix it, or store it anyway with --no-verify"
                )
            })?;
    }
    let path = remote_credential::write(root, &id, &credential).map_err(anyhow::Error::msg)?;
    println!(
        "Saved the credential for {id} (user `{}`) to {} (0600){}.",
        credential.username,
        path.display(),
        if no_verify {
            ", not verified"
        } else {
            "; the remote accepted it"
        }
    );
    Ok(())
}

/// Run `fmem get <id>`.
async fn get_command(cli: &Cli) -> Result<()> {
    let Command::Get { id, endpoint, json } = &cli.command else {
        anyhow::bail!("get_command called for a different command");
    };
    let client = mcp::client_for_command(&settings::root(), endpoint.as_deref(), cli.system)?;
    let payload = fmem_cli::get_item::run_get(&client, id)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    if *json {
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }
    let text = fmem_cli::get_item::render_text(&payload).map_err(|error| anyhow::anyhow!(error))?;
    print!("{text}");
    Ok(())
}

/// Run `fmem search`.
async fn search_command(cli: &Cli) -> Result<()> {
    let Command::Search {
        query,
        bm25,
        fts,
        vec,
        dl,
        phonetic,
        fold,
        weights,
        profile,
        limit,
        endpoint,
        json,
        review,
        skill_min_relevance,
        skill_limit,
        help_weights,
    } = &cli.command
    else {
        anyhow::bail!("search_command called for a different command");
    };

    if *help_weights {
        println!("Fusion weight names (any value from 0 to 10):");
        for key in search::WEIGHT_KEYS {
            println!("  {key}");
        }
        println!();
        println!("Set one with --weight <name>=<value>, e.g. --weight document_bm25_weight=4.0");
        println!("A leg flag sets its own weights; these name the pieces directly.");
        return Ok(());
    }

    let mut legs: Vec<&str> = Vec::new();
    for (on, flag) in [
        (bm25, "bm25"),
        (fts, "fts"),
        (vec, "vec"),
        (dl, "dl"),
        (phonetic, "phonetic"),
        (fold, "fold"),
    ] {
        if *on {
            legs.push(flag);
        }
    }

    let overrides: Vec<(String, f64)> = weights
        .iter()
        .map(|raw| search::parse_weight_override(raw))
        .collect::<Result<_, _>>()
        .map_err(|error| anyhow::anyhow!("{error}"))?;

    let selection = search::build_fusion_selection(&legs, &overrides, profile.as_deref())
        .map_err(|error| anyhow::anyhow!("{error}"))?;

    let client = mcp::client_for_command(&settings::root(), endpoint.as_deref(), cli.system)?;
    let request = review::ReviewSearch {
        query: query.clone(),
        limit: *limit,
        selection,
        skill_min_relevance: *skill_min_relevance,
        skill_limit: skill_limit.map(usize::from),
        cwd: std::env::current_dir()?.to_string_lossy().into_owned(),
    };
    if *review {
        return review::run(
            &client,
            &request,
            &mut std::io::stdin().lock(),
            &mut std::io::stdout().lock(),
        )
        .await;
    }
    let response = request.fetch(&client).await?;

    if *json {
        println!(
            "{}",
            serde_json::to_string_pretty(&response.raw).unwrap_or_else(|_| "{}".to_owned())
        );
    } else {
        print!("{}", search::render_text(&response));
    }
    Ok(())
}

/// Tune the running server, with changes surviving its next restart.
async fn tune_command(cli: &Cli) -> Result<()> {
    let Command::Tune { command, endpoint } = &cli.command else {
        unreachable!()
    };
    let client = mcp::client_for_command(&settings::root(), endpoint.as_deref(), cli.system)?;
    let result = match command {
        TuneCommand::Show => client.call_tool("config", serde_json::json!({})).await?,
        TuneCommand::Set { values } => review::tune(&client, values).await?,
    };
    anyhow::ensure!(
        result
            .get("search")
            .is_some_and(serde_json::Value::is_object),
        "server does not expose search tuning; update the local MCP server"
    );
    println!(
        "{}",
        serde_json::to_string_pretty(
            result
                .get("search")
                .context("server returned no search settings")?
        )?
    );
    if matches!(command, TuneCommand::Set { .. }) {
        println!("Saved on the server; applies to all attached agents and survives restarts.");
    }
    Ok(())
}

/// Run `fmem tools`.
async fn tools_command(cli: &Cli) -> Result<()> {
    let Command::Tools {
        filter,
        json,
        endpoint,
    } = &cli.command
    else {
        anyhow::bail!("tools_command called for a different command");
    };

    let client = mcp::client_for_command(&settings::root(), endpoint.as_deref(), cli.system)?;
    let mut tools = client
        .list_tools()
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;

    if let Some(filter) = filter {
        let needle = filter.to_lowercase();
        tools.retain(|tool| tool.name.to_lowercase().contains(&needle));
    }
    tools.sort_by(|a, b| a.name.cmp(&b.name));

    if *json {
        let payload = serde_json::Value::Array(
            tools
                .iter()
                .map(|tool| {
                    serde_json::json!({
                        "name": tool.name,
                        "description": tool.description,
                        "arguments": tool.argument_names(),
                    })
                })
                .collect(),
        );
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "[]".to_owned())
        );
    } else {
        println!("{} tool(s) at {}", tools.len(), client.endpoint());
        for tool in &tools {
            println!("  {}", tool.name);
            let arguments = tool.argument_names();
            if !arguments.is_empty() {
                println!("      args: {}", arguments.join(", "));
            }
            // The first sentence of the description: enough to choose a tool without
            // printing a paragraph per entry.
            let summary = tool
                .description
                .split_once(". ")
                .map(|(first, _)| first)
                .unwrap_or(&tool.description)
                .trim();
            if !summary.is_empty() {
                println!("      {}", summary);
            }
        }
        println!();
        println!("Call one with: fmem call <tool> --arg name=value");
    }
    Ok(())
}

/// Run `fmem call`.
async fn call_command(cli: &Cli) -> Result<()> {
    let Command::Call {
        tool,
        args,
        endpoint,
        json,
    } = &cli.command
    else {
        anyhow::bail!("call_command called for a different command");
    };

    let arguments = mcp::parse_arguments(args).map_err(|error| anyhow::anyhow!("{error}"))?;

    let client = mcp::client_for_command(&settings::root(), endpoint.as_deref(), cli.system)?;
    let payload = client
        .call_tool(tool, arguments)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;

    if *json {
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned())
        );
    } else {
        // A tool that returns a JSON object is still worth printing as JSON: guessing at
        // a pretty form for every shape would hide fields the operator asked to see.
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `fmem` must parse the shapes the docs promise.
    #[test]
    fn the_documented_invocations_parse() {
        use clap::Parser;

        let cli = Cli::try_parse_from(["fmem", "status", "--system", "43971"]).expect("status");
        assert_eq!(cli.system, Some(43971));
        assert!(matches!(cli.command, Command::Status));
        assert!(Cli::try_parse_from(["fmem", "harness", "setup"]).is_ok());
        let cli = Cli::try_parse_from([
            "fmem",
            "harness",
            "setup",
            "--yes",
            "--harness",
            "codex",
            "--harness",
            "claude-code",
            "--home",
            "/home/vm",
        ])
        .expect("harness setup flags");
        match cli.command {
            Command::Harness {
                command:
                    HarnessCommand::Setup {
                        harnesses,
                        home,
                        yes,
                        ..
                    },
            } => {
                // Repeatable, in the order given and spelled as given.
                assert_eq!(harnesses, ["codex", "claude-code"]);
                assert_eq!(home.as_deref(), Some(Path::new("/home/vm")));
                assert!(yes);
            }
            other => panic!("parsed as {other:?}"),
        }
        assert!(Cli::try_parse_from(["fmem", "list"]).is_ok());
        assert!(Cli::try_parse_from(["fmem", "remote", "add", "mac-memory.local"]).is_ok());
        assert!(
            Cli::try_parse_from([
                "fmem",
                "remote",
                "add",
                "https://gpu.example",
                "--name",
                "gpu",
            ])
            .is_ok()
        );
        assert!(Cli::try_parse_from(["fmem", "remote", "set", "gpu", "default"]).is_ok());
        assert!(Cli::try_parse_from(["fmem", "set", "default", "local:43971"]).is_ok());
        assert!(Cli::try_parse_from(["fmem", "set", "name", "local:43971", "Studio"]).is_ok());
        assert!(Cli::try_parse_from(["fmem", "config", "get", "default"]).is_ok());
        assert!(
            Cli::try_parse_from(["fmem", "get", "9da2e2bd-cb01-51a3-96f3-32a06f03f048"]).is_ok()
        );
        let moved = Cli::try_parse_from(["fmem", "get", "default"])
            .expect_err("`fmem get default` moved to `fmem config get default`")
            .to_string();
        assert!(moved.contains("fmem config get default"), "{moved}");
    }

    /// A non-numeric port is refused by the parser rather than reaching
    /// resolution, so the error names the flag.
    #[test]
    fn a_bad_system_port_is_refused_at_parse_time() {
        use clap::Parser;
        assert!(Cli::try_parse_from(["fmem", "status", "--system", "not-a-port"]).is_err());
        assert!(Cli::try_parse_from(["fmem", "status", "--system", "99999"]).is_err());
    }
}
